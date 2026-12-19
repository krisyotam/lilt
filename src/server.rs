//! Loopback MCP reader and private, same-user desktop command channel.
use crate::{
    runtime::{Action, Backend},
    store::Store,
};
use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::{
    fs::{FileTypeExt, MetadataExt, PermissionsExt},
    net::{UnixListener, UnixStream},
};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use tiny_http::{Header, Method, Response, Server, StatusCode};

const LIMIT: u64 = 1 << 20;
const TICK: Duration = Duration::from_millis(100);

pub struct ServerGuard {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    #[cfg(unix)]
    socket: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}
impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        #[cfg(unix)]
        if fs::symlink_metadata(&self.socket).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            let _ = fs::remove_file(&self.socket);
        }
    }
}
fn data_dir() -> Result<PathBuf> {
    Ok(std::env::var_os("LILT_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or(
            dirs::home_dir()
                .context("cannot locate home directory")?
                .join(".local/share/lilt"),
        ))
}

pub fn start(backend: Backend) -> Result<ServerGuard> {
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    let (listener, socket, identity) = {
        let directory = data_dir()?;
        fs::create_dir_all(&directory)?;
        let socket = directory.join("lilt.sock");
        if fs::symlink_metadata(&socket).is_ok() {
            let old = owned_socket(&socket)?;
            match UnixStream::connect(&socket) {
                Ok(_) => bail!("Lilt is already running"),
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                    let current = owned_socket(&socket)?;
                    if (old.dev(), old.ino()) != (current.dev(), current.ino()) {
                        bail!("Lilt socket changed during startup");
                    }
                    fs::remove_file(&socket).context("remove stale Lilt socket")?;
                }
                Err(e) => return Err(e).context("check existing Lilt socket"),
            }
        }
        let listener = UnixListener::bind(&socket).context("bind Lilt command socket")?;
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let metadata = owned_socket(&socket)?;
        (listener, socket, (metadata.dev(), metadata.ino()))
    };
    let mut guard = ServerGuard {
        stop: stop.clone(),
        threads: vec![],
        #[cfg(unix)]
        socket,
        #[cfg(unix)]
        identity,
    };
    #[cfg(unix)]
    {
        let backend = backend.clone();
        let stop = stop.clone();
        guard.threads.push(
            thread::Builder::new()
                .name("lilt-ipc".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                let _ = receive_command(&mut stream, &backend);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(TICK)
                            }
                            Err(_) => break,
                        }
                    }
                })?,
        );
    }
    // MCP is optional: a port conflict must not disable private desktop IPC.
    match Server::http("127.0.0.1:7865") {
        Ok(server) => {
            let active = Arc::new(AtomicUsize::new(0));
            guard
                .threads
                .push(
                    thread::Builder::new()
                        .name("lilt-mcp".into())
                        .spawn(move || {
                            while !stop.load(Ordering::Acquire) {
                                if let Ok(Some(request)) = server.recv_timeout(TICK) {
                                    if active.load(Ordering::Acquire) >= 8 {
                                        let _ = request.respond(Response::empty(StatusCode(503)));
                                        continue;
                                    }
                                    let active = active.clone();
                                    let backend = backend.clone();
                                    active.fetch_add(1, Ordering::AcqRel);
                                    // A malformed client's stalled body cannot block shutdown.
                                    thread::spawn(move || {
                                        serve_http(request, &backend);
                                        active.fetch_sub(1, Ordering::AcqRel);
                                    });
                                }
                            }
                        })?,
                );
        }
        Err(error) => eprintln!("lilt MCP: {error}"),
    }
    Ok(guard)
}

#[cfg(unix)]
fn owned_socket(path: &Path) -> Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != unsafe { libc::geteuid() } {
        bail!("refusing foreign or non-socket Lilt command path");
    }
    Ok(metadata)
}
#[cfg(target_os = "linux")]
fn same_user(stream: &UnixStream) -> Result<()> {
    use std::os::fd::AsRawFd;
    let mut credential: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credential as *mut _ as *mut _,
            &mut length,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error()).context("read command peer identity");
    }
    if credential.uid != unsafe { libc::geteuid() } {
        bail!("command peer belongs to another user");
    }
    Ok(())
}
#[cfg(all(unix, not(target_os = "linux")))]
fn same_user(_stream: &UnixStream) -> Result<()> {
    Ok(())
}
#[cfg(unix)]
fn receive_command(stream: &mut UnixStream, backend: &Backend) -> Result<()> {
    same_user(stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut bytes = vec![];
    (&mut *stream).take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        bail!("command exceeds 1 MiB");
    }
    let value: Value = serde_json::from_slice(&bytes)?;
    let action = match value["method"].as_str() {
        Some("ask") => Action::Assistant(
            value["text"]
                .as_str()
                .context("command text must be a string")?
                .to_owned(),
        ),
        Some("show") => Action::ShowHub,
        _ => bail!("unknown desktop command"),
    };
    backend
        .tx
        .send(action)
        .map_err(|_| anyhow!("Lilt controller stopped"))?;
    stream.write_all(b"ok\n")?;
    Ok(())
}
#[cfg(unix)]
fn send_ipc(socket: &Path, value: Value) -> Result<()> {
    owned_socket(socket)?;
    let mut stream =
        UnixStream::connect(socket).context("Lilt is not running; start the desktop app first")?;
    same_user(&stream)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.set_write_timeout(Some(Duration::from_secs(2)))?;
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() as u64 > LIMIT {
        bail!("command exceeds 1 MiB");
    }
    stream.write_all(&bytes)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut response = String::new();
    stream.take(128).read_to_string(&mut response)?;
    if response != "ok\n" {
        bail!("Lilt did not acknowledge the command");
    }
    Ok(())
}
pub fn send_command(text: &str) -> Result<()> {
    #[cfg(unix)]
    {
        return send_ipc(
            &Store::load()?.data_dir.join("lilt.sock"),
            json!({"method":"ask","text":text}),
        );
    }
    #[cfg(not(unix))]
    bail!("desktop commands require a Unix socket")
}
pub fn show_running() -> Result<bool> {
    #[cfg(unix)]
    {
        let socket = data_dir()?.join("lilt.sock");
        if !socket.try_exists()? {
            return Ok(false);
        }
        owned_socket(&socket)?;
        match UnixStream::connect(&socket) {
            Ok(_) => {
                send_ipc(&socket, json!({"method":"show"}))?;
                return Ok(true);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error).context("contact running Lilt"),
        }
    }
    #[cfg(not(unix))]
    Ok(false)
}

fn serve_http(mut request: tiny_http::Request, backend: &Backend) {
    let header = |name: &'static str| {
        request
            .headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map(|h| h.value.as_str().to_owned())
    };
    let status = if request.url().split('?').next() != Some("/mcp") {
        Some(404)
    } else if request.method() != &Method::Post {
        Some(405)
    } else if header("Origin").is_some() {
        Some(403)
    }
    // No browser clients; avoids cross-origin local data access.
    else if header("Host").is_some_and(|h| {
        !matches!(
            h.as_str(),
            "127.0.0.1:7865" | "localhost:7865" | "127.0.0.1" | "localhost"
        )
    }) {
        Some(403)
    } else if !header("Content-Type").is_some_and(|h| {
        h.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
    }) {
        Some(415)
    } else if request.body_length().is_some_and(|n| n as u64 > LIMIT) {
        Some(413)
    } else {
        None
    };
    if let Some(status) = status {
        let mut response = Response::empty(StatusCode(status));
        if status == 405 {
            response.add_header(Header::from_bytes("Allow", "POST").unwrap());
        }
        let _ = request.respond(response);
        return;
    }
    let mut bytes = vec![];
    if request
        .as_reader()
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        let _ = request.respond(Response::empty(StatusCode(400)));
        return;
    }
    if bytes.len() as u64 > LIMIT {
        let _ = request.respond(Response::empty(StatusCode(413)));
        return;
    }
    let output = match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => rpc(value, &backend.snapshot()),
        Err(_) => Some(error(Value::Null, -32700, "parse error")),
    };
    match output {
        Some(output) => {
            let response = Response::from_string(output.to_string())
                .with_header(Header::from_bytes("Content-Type", "application/json").unwrap());
            let _ = request.respond(response);
        }
        None => {
            let _ = request.respond(Response::empty(StatusCode(202)));
        }
    }
}
fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
fn rpc(value: Value, db: &Value) -> Option<Value> {
    if let Some(batch) = value.as_array() {
        if batch.is_empty() {
            return Some(error(Value::Null, -32600, "invalid request"));
        }
        let results: Vec<_> = batch
            .iter()
            .cloned()
            .filter_map(|v| rpc_one(v, db))
            .collect();
        return (!results.is_empty()).then(|| json!(results));
    }
    rpc_one(value, db)
}
fn rpc_one(value: Value, db: &Value) -> Option<Value> {
    let id = value.get("id").cloned().unwrap_or(Value::Null);
    if !value.is_object()
        || value["jsonrpc"] != "2.0"
        || !value["method"].is_string()
        || !(id.is_null() || id.is_string() || id.is_number())
    {
        return Some(error(Value::Null, -32600, "invalid request"));
    }
    if value.get("id").is_none() {
        return None;
    }
    let params = value.get("params").cloned().unwrap_or(json!({}));
    if !params.is_object() {
        return Some(error(id, -32602, "params must be an object"));
    }
    let result = match value["method"].as_str().unwrap() {
        "initialize" => {
            json!({"protocolVersion":params["protocolVersion"].as_str().unwrap_or("2025-06-18"),"capabilities":{"tools":{}},"serverInfo":{"name":"lilt","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":[
            {"name":"list_meetings","description":"List Notetaker meetings (id, title, date, duration).","inputSchema":{"type":"object","properties":{}}},
            {"name":"get_meeting","description":"Get one meeting's notes and full transcript.","inputSchema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}},
            {"name":"search_notes","description":"Search meeting transcripts, meeting notes and Scratchpad notes.","inputSchema":{"type":"object","properties":{"query":{"type":"string"}},"required":["query"]}}
        ]}),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return Some(error(id, -32602, "tool name is required"));
            };
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            if !arguments.is_object() {
                return Some(error(id, -32602, "arguments must be an object"));
            }
            match call_tool(name, &arguments, db) {
                Ok(output) => {
                    json!({"content":[{"type":"text","text":serde_json::to_string_pretty(&output).unwrap_or_default()}]})
                }
                Err(message) => {
                    json!({"content":[{"type":"text","text":message.to_string()}],"isError":true})
                }
            }
        }
        _ => return Some(error(id, -32601, "method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}
fn date(value: &Value) -> Value {
    value
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| json!(d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)))
        .unwrap_or(Value::Null)
}
fn call_tool(name: &str, args: &Value, db: &Value) -> Result<Value> {
    let empty = vec![];
    let meetings = db["meetings"].as_array().unwrap_or(&empty);
    match name {
        "list_meetings" => Ok(json!(meetings.iter().map(|m| json!({"id":m["id"],"title":m["title"],"date":date(&m["ts"]),"minutes":(m["ms"].as_f64().unwrap_or(0.0)/60000.0).round() as i64})).collect::<Vec<_>>())),
        "get_meeting" => {
            let id = args["id"].as_str().context("id must be a string")?;
            let mut meeting = meetings.iter().find(|m| m["id"].as_str() == Some(id)).cloned().with_context(|| format!("no meeting {id}"))?;
            meeting["date"] = date(&meeting["ts"]);
            Ok(meeting)
        }
        "search_notes" => {
            let query = args["query"].as_str().context("query must be a string")?.to_lowercase();
            let notes = db["notes"].as_array().unwrap_or(&empty);
            let mut output = vec![];
            for (kind, records) in [("meeting", meetings), ("note", notes)] {
                for record in records {
                    let title = record["title"].as_str().unwrap_or("");
                    let text = if kind == "meeting" { format!("{}\n{}", record["summary"].as_str().unwrap_or(""), record["transcript"].as_str().unwrap_or("")) } else { record["body"].as_str().unwrap_or("").to_owned() };
                    if format!("{title}\n{text}").to_lowercase().contains(&query) {
                        output.push(json!({"kind":kind,"id":record["id"],"title":title,"text":text.chars().take(2000).collect::<String>()}));
                    }
                }
            }
            Ok(json!(output))
        }
        _ => bail!("unknown tool {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn database() -> Value {
        json!({"meetings":[{"id":"m","title":"Planning","ts":0,"ms":90000,"summary":"Ship","transcript":"Ready"}],"notes":[{"id":"n","title":"Scratch","body":"SHIP tomorrow"}]})
    }
    #[test]
    fn tools_preserve_meeting_and_note_contract() {
        let db = database();
        assert_eq!(
            call_tool("list_meetings", &json!({}), &db).unwrap()[0]["minutes"],
            2
        );
        assert_eq!(
            call_tool("get_meeting", &json!({"id":"m"}), &db).unwrap()["date"],
            "1970-01-01T00:00:00.000Z"
        );
        assert_eq!(
            call_tool("search_notes", &json!({"query":"ship"}), &db)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(call_tool("get_meeting", &json!({"id":"missing"}), &db).is_err());
    }
    #[test]
    fn batches_notifications_and_protocol_errors() {
        let db = database();
        assert_eq!(rpc(json!([]), &db).unwrap()["error"]["code"], -32600);
        assert_eq!(
            rpc(json!({"jsonrpc":"2.0","id":1,"method":"unknown"}), &db).unwrap()["error"]["code"],
            -32601
        );
        assert_eq!(rpc(json!([{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"ping"}]), &db).unwrap().as_array().unwrap().len(), 1);
        assert!(rpc(json!({"jsonrpc":"2.0","method":"ping"}), &db).is_none());
    }
    #[cfg(unix)]
    #[test]
    fn ipc_delivers_full_text_without_invoking_assistant() {
        use std::sync::{Mutex, mpsc};
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        let (tx, rx) = mpsc::channel();
        let backend = Backend::for_test(Arc::new(Mutex::new(json!({}))), tx);
        let worker = thread::spawn(move || receive_command(&mut receiver, &backend).unwrap());
        sender
            .write_all(
                &serde_json::to_vec(&json!({"method":"ask","text":"  exact  words\nand lines  "}))
                    .unwrap(),
            )
            .unwrap();
        sender.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        sender.read_to_string(&mut reply).unwrap();
        worker.join().unwrap();
        assert_eq!(reply, "ok\n");
        match rx.recv().unwrap() {
            Action::Assistant(text) => assert_eq!(text, "  exact  words\nand lines  "),
            _ => panic!("wrong action"),
        }
    }
}
