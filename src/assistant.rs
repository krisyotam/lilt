//! Headless assistant CLIs, with cancellable, isolated process groups.

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const FOLLOW_UP: Duration = Duration::from_secs(300);
const TIMEOUT: Duration = Duration::from_secs(300);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct Model {
    id: &'static str,
    name: &'static str,
    cli: &'static str,
    model: &'static str,
    desc: &'static str,
}

const MODELS: &[Model] = &[
    Model {
        id: "claude-sonnet",
        name: "Claude Sonnet 5.5",
        cli: "claude",
        model: "claude-sonnet-5-5",
        desc: "Claude Code CLI · good default",
    },
    Model {
        id: "claude-haiku",
        name: "Claude Haiku 5.5",
        cli: "claude",
        model: "claude-haiku-5-5",
        desc: "Claude Code CLI · fastest Claude",
    },
    Model {
        id: "claude-opus",
        name: "Claude Opus 5.5",
        cli: "claude",
        model: "claude-opus-5-5",
        desc: "Claude Code CLI · slow, for hard tasks",
    },
    Model {
        id: "codex-terra",
        name: "GPT-5.6 Terra",
        cli: "codex",
        model: "gpt-5.6-terra",
        desc: "Codex CLI · uses your ChatGPT sign-in",
    },
    Model {
        id: "codex-luna",
        name: "GPT-5.6 Luna",
        cli: "codex",
        model: "gpt-5.6-luna",
        desc: "Codex CLI · fast tier",
    },
    Model {
        id: "grok",
        name: "Grok 4.7 Build Fast",
        cli: "grok",
        model: "grok-4.7-build-fast",
        desc: "Grok CLI",
    },
];

fn cli_env() -> HashMap<OsString, OsString> {
    let mut env: HashMap<_, _> = std::env::vars_os().collect();
    for key in [
        "ELECTRON_RUN_AS_NODE",
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
    ] {
        env.remove(OsStr::new(key));
    }
    if let Some(home) = env.get(OsStr::new("HOME")).map(PathBuf::from) {
        let codex_home = home.join(".config/codex");
        if env
            .get(OsStr::new("CODEX_HOME"))
            .is_none_or(|value| value.is_empty())
            && codex_home.exists()
        {
            env.insert("CODEX_HOME".into(), codex_home.into_os_string());
        }
        let mut paths = vec![home.join(".local/bin"), home.join(".npm-global/bin")];
        if let Some(path) = env.get(OsStr::new("PATH")) {
            paths.extend(std::env::split_paths(path));
        }
        if let Ok(path) = std::env::join_paths(paths) {
            env.insert("PATH".into(), path);
        }
    }
    env
}

fn executable(cli: &str, env: &HashMap<OsString, OsString>) -> Option<PathBuf> {
    std::env::split_paths(env.get(OsStr::new("PATH"))?).find_map(|directory| {
        let path = directory.join(cli);
        let metadata = fs::metadata(&path).ok()?;
        (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(path)
    })
}

pub fn models() -> Value {
    let env = cli_env();
    Value::Array(
        MODELS
            .iter()
            .map(|model| {
                json!({
                    "id": model.id, "name": model.name, "cli": model.cli,
                    "model": model.model, "desc": model.desc,
                    "available": executable(model.cli, &env).is_some(),
                })
            })
            .collect(),
    )
}

fn arguments(model: &Model, prompt: &str, follow_up: bool, last: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = match model.cli {
        "claude" => [
            "-p",
            prompt,
            "--model",
            model.model,
            "--permission-mode",
            "bypassPermissions",
            "--output-format",
            "text",
        ]
        .into_iter()
        .map(Into::into)
        .collect(),
        "codex" => {
            let mut args: Vec<OsString> = vec!["exec".into()];
            if follow_up {
                args.extend(["resume".into(), "--last".into()]);
            }
            args.extend(
                [
                    "-m",
                    model.model,
                    "--dangerously-bypass-approvals-and-sandbox",
                    "--skip-git-repo-check",
                    "-o",
                ]
                .into_iter()
                .map(OsString::from),
            );
            args.push(last.as_os_str().to_owned());
            args.push(prompt.into());
            args
        }
        _ => {
            let mut args: Vec<OsString> = Vec::new();
            if follow_up {
                args.push("-c".into());
            }
            args.extend(
                [
                    "-p",
                    prompt,
                    "-m",
                    model.model,
                    "--always-approve",
                    "--output-format",
                    "streaming-messages-json",
                ]
                .into_iter()
                .map(OsString::from),
            );
            args
        }
    };
    if model.cli == "claude" && follow_up {
        args.push("-c".into());
    }
    args
}

#[derive(Default)]
struct Cancellation {
    requested: AtomicBool,
    pid: AtomicI32,
}

impl Cancellation {
    fn cancel(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.signal(libc::SIGTERM);
    }

    fn signal(&self, signal: i32) {
        let pid = self.pid.load(Ordering::SeqCst);
        if pid > 0 {
            // Each child creates its own group before exec. Negative PID targets
            // that group, including tools launched by the assistant.
            unsafe {
                libc::kill(-pid, signal);
            }
        }
    }
}

#[derive(Default)]
struct State {
    shutdown: bool,
    generation: u64,
    active: Option<Arc<Cancellation>>,
    last_success: Option<(Instant, String)>,
}

struct Inner {
    data_dir: PathBuf,
    state: Mutex<State>,
    log: Mutex<()>,
}

#[derive(Clone)]
pub struct Assistant {
    inner: Arc<Inner>,
}

impl Assistant {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                data_dir,
                state: Mutex::new(State::default()),
                log: Mutex::new(()),
            }),
        }
    }

    /// Request cancellation without waiting for the CLI or holding its wait lock.
    pub fn stop(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = &state.active {
            active.cancel();
        }
        state.last_success = None;
    }

    /// Permanently stop this instance; delayed worker requests cannot launch.
    pub fn shutdown(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.shutdown = true;
        if let Some(active) = &state.active {
            active.cancel();
            active.signal(libc::SIGKILL);
        }
        state.last_success = None;
    }

    /// Run one command, always returning and journaling a compatible record.
    /// A newer call replaces any running command; old completions cannot clear it.
    pub fn run(&self, text: &str, settings: &Value, cls: &str, title: &str) -> Value {
        let started = Instant::now();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let id = format!(
            "{:x}-{:x}-{:x}",
            ts,
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        );
        let config = settings.get("assistant").unwrap_or(settings);
        let model_id = config
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("claude-sonnet");
        let model = MODELS
            .iter()
            .find(|model| model.id == model_id)
            .unwrap_or(&MODELS[0]);
        let system = config
            .get("systemPrompt")
            .and_then(Value::as_str)
            .unwrap_or("");
        let prompt = crate::text::assistant_prompt(text, cls, title, system);
        let cancellation = Arc::new(Cancellation::default());
        let (generation, follow_up) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.shutdown {
                cancellation.cancel();
            }
            if let Some(previous) = &state.active {
                previous.cancel();
                state.last_success = None;
            }
            let follow_up = state
                .last_success
                .as_ref()
                .is_some_and(|(ended, last_model)| {
                    ended.elapsed() < FOLLOW_UP && last_model == model.id
                });
            state.generation = state.generation.wrapping_add(1);
            state.active = Some(cancellation.clone());
            (state.generation, follow_up)
        };
        let (mut ok, mut reply) = self.execute(model, &prompt, follow_up, &id, &cancellation);
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            // A stop that arrived just as the process exited still invalidates
            // that session, and a replaced generation can never claim success.
            if cancellation.requested.load(Ordering::SeqCst) {
                ok = false;
                if !reply.starts_with("Timed out") {
                    reply = "Stopped.".into();
                }
            }
            if state.generation == generation {
                state.active = None;
                state.last_success = ok.then(|| (Instant::now(), model.id.to_owned()));
            }
        }
        let reply = reply.trim();
        let record = json!({
            "id": id, "ts": ts, "text": text, "prompt": prompt,
            "reply": if reply.is_empty() { if ok { "Done." } else { "Failed." } } else { reply },
            "model": model.id, "ms": started.elapsed().as_millis() as u64,
            "ok": ok, "app": cls, "title": title, "followUp": follow_up,
        });
        let _guard = self.inner.log.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = self.append_record(&record) {
            eprintln!("lilt: assistant log: {error}");
        }
        record
    }

    fn append_record(&self, record: &Value) -> std::io::Result<()> {
        fs::create_dir_all(&self.inner.data_dir)?;
        let mut bytes = serde_json::to_vec(record)?;
        bytes.push(b'\n');
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.inner.data_dir.join("commands.jsonl"))?
            .write_all(&bytes)
    }

    fn execute(
        &self,
        model: &Model,
        prompt: &str,
        follow_up: bool,
        id: &str,
        cancellation: &Cancellation,
    ) -> (bool, String) {
        let directory = self.inner.data_dir.join("cli/assistant").join(model.id);
        let out_path = directory.join(format!("{id}.out"));
        let err_path = directory.join(format!("{id}.err"));
        let last_path = directory.join(format!("{id}.last"));
        let result = (|| -> anyhow::Result<(bool, String)> {
            if cancellation.requested.load(Ordering::SeqCst) {
                return Ok((false, "Stopped.".into()));
            }
            let env = cli_env();
            let Some(executable) = executable(model.cli, &env) else {
                return Ok((false, format!("{} is not installed", model.cli)));
            };
            fs::create_dir_all(&directory)?;
            let mut command = Command::new(executable);
            command
                .args(arguments(model, prompt, follow_up, &last_path))
                .current_dir(&directory)
                .env_clear()
                .envs(env)
                .stdin(Stdio::null())
                .stdout(Stdio::from(File::create(&out_path)?))
                .stderr(Stdio::from(File::create(&err_path)?));
            unsafe {
                command.pre_exec(|| {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            // A replacement may happen during setup or spawn. Publishing the PID
            // and immediately checking the flag closes that cancellation race.
            let mut child = command.spawn()?;
            cancellation.pid.store(child.id() as i32, Ordering::SeqCst);
            let outcome = wait_child(&mut child, cancellation, TIMEOUT);
            cancellation.pid.store(0, Ordering::SeqCst);
            match outcome? {
                Outcome::Stopped => Ok((false, "Stopped.".into())),
                Outcome::TimedOut => Ok((false, "Timed out after 5 minutes.".into())),
                Outcome::Exited(status) => {
                    let stdout = read_output(&out_path);
                    let stderr = read_output(&err_path);
                    let last = read_output(&last_path);
                    if status.success() {
                        Ok((
                            true,
                            if last.trim().is_empty() {
                                crate::text::cli_result(&stdout)
                            } else {
                                last
                            },
                        ))
                    } else {
                        let detail = if stderr.trim().is_empty() {
                            stdout
                        } else {
                            stderr
                        };
                        let tail: String = detail
                            .trim()
                            .chars()
                            .rev()
                            .take(300)
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        Ok((
                            false,
                            format!(
                                "{} failed ({}): {}",
                                model.name,
                                status
                                    .code()
                                    .map(|code| code.to_string())
                                    .unwrap_or_else(|| "signal".into()),
                                tail
                            ),
                        ))
                    }
                }
            }
        })();
        for file in [&out_path, &err_path, &last_path] {
            let _ = fs::remove_file(file);
        }
        result.unwrap_or_else(|error| (false, error.to_string()))
    }
}

fn read_output(path: &Path) -> String {
    fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

enum Outcome {
    Exited(ExitStatus),
    Stopped,
    TimedOut,
}

fn wait_child(
    child: &mut Child,
    cancellation: &Cancellation,
    timeout: Duration,
) -> std::io::Result<Outcome> {
    let started = Instant::now();
    loop {
        let stopped = cancellation.requested.load(Ordering::SeqCst);
        let timed_out = started.elapsed() >= timeout;
        if stopped || timed_out {
            cancellation.signal(libc::SIGTERM);
            // Give tools a brief chance to exit, then kill the entire group even
            // if the immediate CLI exited first, and always reap our child.
            thread::sleep(Duration::from_millis(150));
            cancellation.signal(libc::SIGKILL);
            let _ = child.kill();
            child.wait()?;
            return Ok(if timed_out && !stopped {
                Outcome::TimedOut
            } else {
                Outcome::Stopped
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Outcome::Exited(status)),
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                cancellation.signal(libc::SIGKILL);
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_command_builders_preserve_prompt_and_resume_flags() {
        let prompt = "hello; $(must stay literal)\nnext line";
        for model in MODELS {
            let args = arguments(model, prompt, true, Path::new("/scratch/last"));
            assert!(args.contains(&OsString::from(prompt)));
            assert!(args.contains(&OsString::from(model.model)));
            if model.cli == "codex" {
                assert_eq!(
                    &args[..3],
                    &[OsString::from("exec"), "resume".into(), "--last".into()]
                );
                assert!(args.contains(&OsString::from("/scratch/last")));
            } else {
                assert!(args.contains(&OsString::from("-c")));
            }
            let fresh = arguments(model, prompt, false, Path::new("/scratch/last"));
            assert!(!fresh.contains(&OsString::from("resume")));
            assert!(!fresh.contains(&OsString::from("-c")));
        }
    }

    // Ordinary system process only: tests never invoke an assistant CLI.
    fn sleeping_child() -> Child {
        let mut command = Command::new("/bin/sleep");
        command
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        command.spawn().unwrap()
    }

    #[test]
    fn cancellation_is_responsive_and_reaps_child() {
        let mut child = sleeping_child();
        let cancellation = Cancellation::default();
        cancellation.pid.store(child.id() as i32, Ordering::SeqCst);
        let before = Instant::now();
        cancellation.cancel();
        assert!(before.elapsed() < Duration::from_millis(100));
        assert!(matches!(
            wait_child(&mut child, &cancellation, TIMEOUT).unwrap(),
            Outcome::Stopped
        ));
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn timeout_reaps_child() {
        let mut child = sleeping_child();
        let cancellation = Cancellation::default();
        cancellation.pid.store(child.id() as i32, Ordering::SeqCst);
        assert!(matches!(
            wait_child(&mut child, &cancellation, Duration::ZERO).unwrap(),
            Outcome::TimedOut
        ));
        assert!(child.try_wait().unwrap().is_some());
    }
}
