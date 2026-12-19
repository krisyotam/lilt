//! Background application controller. GPUI only sends actions and reads snapshots.
use crate::{
    assistant::Assistant,
    engines::{EngineShutdown, Engines},
    platform::{
        self, ActiveWindow, DesktopEvent, HotkeyConfig, HotkeyWatcher, MuteGuard, Recorder,
    },
    store::{Store, new_id, now_ms},
    text,
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub type Snapshot = Arc<Mutex<Value>>;
#[derive(Clone, Debug)]
pub enum Action {
    Set(String, Value),
    Upsert(String, Value),
    Remove(String, String),
    History(String, String),
    ToggleRecording,
    CancelRecording,
    ToggleNotetaker,
    Assistant(String),
    StopAssistant,
    Download(String),
    Transform(String, String),
    TransformSelection(String),
    CaptureHotkey(String),
    Copy(String),
    Play(String),
    Export,
    DeleteData,
    OpenData,
    ShowHub,
    Quit,
}
#[derive(Clone)]
pub struct Backend {
    pub state: Snapshot,
    pub tx: mpsc::Sender<Action>,
    shutdown: Arc<Shutdown>,
}
#[derive(Default)]
struct Shutdown {
    requested: AtomicBool,
    resources: Mutex<Option<(EngineShutdown, Assistant)>>,
    stopped: (Mutex<bool>, Condvar),
}
impl Shutdown {
    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        if let Some((engines, assistant)) =
            &*self.resources.lock().unwrap_or_else(|e| e.into_inner())
        {
            assistant.shutdown();
            engines.shutdown();
        }
        platform::stop_microphone();
    }
}
impl Backend {
    #[cfg(test)]
    pub(crate) fn for_test(state: Snapshot, tx: mpsc::Sender<Action>) -> Self {
        Self {
            state,
            tx,
            shutdown: Arc::new(Shutdown::default()),
        }
    }
    pub fn start() -> Result<Self> {
        let store = Store::load()?;
        let mut initial = store.data.clone();
        initial["runtime"] = json!({"engine":"loading","llm":"loading","recording":false,"processing":false,"revision":0});
        let state = Arc::new(Mutex::new(initial));
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(Shutdown::default());
        let backend = Self {
            state: state.clone(),
            tx,
            shutdown: shutdown.clone(),
        };
        thread::Builder::new()
            .name("lilt-controller".into())
            .spawn(move || {
                match Controller::new(store, state, shutdown.clone()) {
                    Ok(mut app) => app.run(rx),
                    Err(e) => eprintln!("lilt: {e:#}"),
                }
                *shutdown.stopped.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                shutdown.stopped.1.notify_all();
            })?;
        Ok(backend)
    }
    /// Stop child processes immediately and give the controller a bounded window
    /// to release microphone, mute guard and hotkeys. Does not take Engines' lock.
    pub fn shutdown(&self) {
        self.shutdown.request();
        let stopped = self
            .shutdown
            .stopped
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _ =
            self.shutdown
                .stopped
                .1
                .wait_timeout_while(stopped, Duration::from_secs(3), |done| !*done);
    }
    pub fn dispatch(&self, action: Action) {
        if !self.shutdown.requested.load(Ordering::SeqCst) {
            let _ = self.tx.send(action);
        }
    }
    pub fn snapshot(&self) -> Value {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn snapshot_if_changed(&self, revision: u64) -> Option<Value> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state["runtime"]["revision"].as_u64() == Some(revision) {
            None
        } else {
            Some(state.clone())
        }
    }
}
struct Capture {
    recorder: Recorder,
    id: String,
    started: u64,
    win: ActiveWindow,
    kind: String,
    _mute: Option<MuteGuard>,
}
struct Controller {
    store: Store,
    state: Snapshot,
    rt: Value,
    engines: Arc<Mutex<Engines>>,
    download_progress: Arc<Mutex<HashMap<String, f64>>>,
    published_download_progress: HashMap<String, f64>,
    assistant: Assistant,
    recording: Option<Capture>,
    meeting: Option<Capture>,
    hotkeys: Option<HotkeyWatcher>,
    hot_rx: mpsc::Receiver<DesktopEvent>,
    done_tx: CompletionSender,
    done_rx: mpsc::Receiver<Finished>,
    shutdown: Arc<Shutdown>,
    pending: usize,
    capture_target: Option<String>,
    generation: u64,
}
struct Finished {
    epoch: u64,
    completion: Completion,
}
#[derive(Clone)]
struct CompletionSender {
    tx: mpsc::Sender<Finished>,
    epoch: u64,
}
impl CompletionSender {
    fn send(&self, completion: Completion) -> Result<(), mpsc::SendError<Finished>> {
        self.tx.send(Finished {
            epoch: self.epoch,
            completion,
        })
    }
}
enum Completion {
    Dictation {
        id: String,
        started: u64,
        win: ActiveWindow,
        kind: String,
        path: PathBuf,
        ms: u64,
        result: Result<(String, String)>,
        dry: bool,
    },
    Retry {
        id: String,
        result: Result<(String, String)>,
    },
    Meeting {
        record: Value,
        path: PathBuf,
        store_audio: bool,
    },
    Download(Result<()>),
    Transform {
        text: Result<String>,
        win: Option<ActiveWindow>,
    },
    Assistant(Value, u64),
    Ready {
        result: Result<()>,
        speech: bool,
        llm: bool,
        error: String,
    },
}
impl Controller {
    fn new(store: Store, state: Snapshot, shutdown: Arc<Shutdown>) -> Result<Self> {
        let (hot_tx, hot_rx) = mpsc::channel();
        let hotkeys = if std::env::var_os("LILT_NO_HOTKEYS").is_some() {
            None
        } else {
            match HotkeyWatcher::start(
                HotkeyConfig::from_settings(&store.data["settings"], &store.data["transforms"]),
                hot_tx,
            ) {
                Ok(h) => Some(h),
                Err(e) => {
                    eprintln!("hotkeys: {e}");
                    None
                }
            }
        };
        let (done_tx, done_rx) = mpsc::channel();
        let engines = Engines::new(store.data_dir.clone())?;
        let download_progress = engines.download_progress_handle();
        let engines = Arc::new(Mutex::new(engines));
        let assistant = Assistant::new(store.data_dir.clone());
        {
            let mut resources = shutdown.resources.lock().unwrap_or_else(|e| e.into_inner());
            *resources = Some((engines.lock().unwrap().shutdown_handle(), assistant.clone()));
        }
        if shutdown.requested.load(Ordering::SeqCst) {
            shutdown.request();
        }
        let mut app = Self {
            store,
            state,
            rt: json!({"version":env!("CARGO_PKG_VERSION"),"engine":"loading","engineError":"","llm":"loading","recording":false,"recordingKind":"dictate","processing":false,"notetaker":false,"assistant":false,"revision":0,"navigation":"home"}),
            engines,
            download_progress,
            published_download_progress: HashMap::new(),
            assistant,
            recording: None,
            meeting: None,
            hotkeys,
            hot_rx,
            done_tx: CompletionSender {
                tx: done_tx,
                epoch: 0,
            },
            done_rx,
            shutdown,
            pending: 0,
            capture_target: None,
            generation: 0,
        };
        app.rt["microphones"] = json!(
            platform::microphones()
                .unwrap_or_default()
                .iter()
                .map(|m| json!({"id":m.id,"label":m.label}))
                .collect::<Vec<_>>()
        );
        app.warm_microphone();
        app.publish();
        let engine = app.engines.clone();
        let db = app.store.data.clone();
        let done = app.done_tx.clone();
        thread::spawn(move || {
            let mut engine = engine.lock().unwrap();
            let r = if std::env::var_os("LILT_NO_ENGINES").is_some() {
                Ok(())
            } else {
                engine.prepare(&db)
            };
            let _ = done.send(Completion::Ready {
                result: r,
                speech: engine.speech_ready,
                llm: engine.llm_ready,
                error: engine.engine_error.clone(),
            });
        });
        Ok(app)
    }
    fn warm_microphone(&mut self) {
        if std::env::var_os("LILT_NO_HOTKEYS").is_some()
            || std::env::var_os("LILT_NO_ENGINES").is_some()
        {
            return;
        }
        let shutdown = self.shutdown.clone();
        let _resources = shutdown.resources.lock().unwrap_or_else(|e| e.into_inner());
        if !shutdown.requested.load(Ordering::SeqCst) {
            if let Err(error) = platform::warm_microphone(
                self.store.data["settings"]["micId"]
                    .as_str()
                    .filter(|s| !s.is_empty()),
            ) {
                self.error(error);
            }
        }
    }
    fn publish(&mut self) {
        if let Some(h) = &self.hotkeys {
            h.set_busy(self.rt["processing"] == true);
            h.set_recording(self.recording.as_ref().map(|c| {
                (
                    if c.kind == "assistant" {
                        platform::RecordingKind::Assistant
                    } else {
                        platform::RecordingKind::Dictate
                    },
                    if self.rt["recording"] == "handsfree" {
                        platform::RecordingMode::HandsFree
                    } else {
                        platform::RecordingMode::Hold
                    },
                )
            }));
        }
        self.rt["revision"] = json!(self.rt["revision"].as_u64().unwrap_or(0) + 1);
        self.rt["dataDir"] = json!(self.store.data_dir);
        self.rt["mcpUrl"] = json!("http://127.0.0.1:7865/mcp");
        self.rt["hotkeyLabel"] = self.store.data["settings"]["hotkey"]["label"].clone();
        self.rt["models"] = crate::store::catalog();
        self.published_download_progress = self
            .download_progress
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(models) = self.rt["models"].as_array_mut() {
            for m in models {
                m["progress"] = self
                    .published_download_progress
                    .get(m["id"].as_str().unwrap_or_default())
                    .map(|progress| json!(progress))
                    .unwrap_or(Value::Null);
                m["installed"] = json!(
                    self.store
                        .data_dir
                        .join("models")
                        .join(m["file"].as_str().unwrap_or(""))
                        .is_file()
                );
            }
        }
        self.rt["assistantModels"] = crate::assistant::models();
        self.rt["assistantDir"] =
            json!(dirs::home_dir().unwrap_or_default().join(".config/agents"));
        let mut snapshot = self.store.data.clone();
        snapshot["runtime"] = self.rt.clone();
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }
    fn error(&mut self, e: impl std::fmt::Display) {
        let message = e.to_string();
        self.rt["engineError"] = json!(message);
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.store.data_dir.join("lilt.log"))
        {
            let _ = writeln!(f, "{} {}", chrono::Utc::now().to_rfc3339(), message);
        }
    }
    fn run(&mut self, rx: mpsc::Receiver<Action>) {
        while !self.shutdown.requested.load(Ordering::SeqCst) {
            while let Ok(event) = self.hot_rx.try_recv() {
                self.desktop(event);
            }
            while let Ok(done) = self.done_rx.try_recv() {
                self.finish(done);
                self.publish();
            }
            if self.rt["download"].is_string() {
                let changed = *self
                    .download_progress
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    != self.published_download_progress;
                if changed {
                    self.publish();
                }
            }
            if let Some(m) = &self.meeting {
                let limit = self.store.data["settings"]["notetaker"]["maxMinutes"]
                    .as_u64()
                    .unwrap_or(120);
                if now_ms().saturating_sub(m.started) > limit * 60000 {
                    let _ = self.notetaker();
                }
            }
            match rx.recv_timeout(Duration::from_millis(30)) {
                Ok(action) => {
                    if let Err(e) = self.action(action) {
                        self.error(e);
                    }
                    self.publish();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
        }
        self.shutdown.request();
        self.cancel();
        if let Some(c) = self.meeting.take() {
            c.recorder.cancel();
        }
        self.hotkeys.take();
        platform::stop_microphone();
        self.rt["notetaker"] = json!(false);
        self.rt["processing"] = json!(false);
        self.rt["assistant"] = json!(false);
        self.publish();
    }
    fn desktop(&mut self, event: DesktopEvent) {
        if self.shutdown.requested.load(Ordering::SeqCst) {
            return;
        }
        let result = match event {
            DesktopEvent::StartRecording { kind, mode } => self.start(&kind, &mode),
            DesktopEvent::StopRecording => self.stop(),
            DesktopEvent::CancelRecording => {
                self.cancel();
                Ok(())
            }
            DesktopEvent::HandsFree => {
                self.rt["recording"] = json!("handsfree");
                Ok(())
            }
            DesktopEvent::ToggleNotetaker => self.notetaker(),
            DesktopEvent::Transform(key) => self.transform_selection(&key),
            DesktopEvent::CapturedKey { keycode, label } => {
                let path = if self.capture_target.take().as_deref() == Some("assistant") {
                    "assistant.hotkey"
                } else {
                    "hotkey"
                };
                self.store
                    .set_setting(path, &json!({"keycode":keycode,"label":label}))
                    .map(|_| self.update_hotkeys())
            }
            DesktopEvent::CaptureTimedOut => {
                self.capture_target = None;
                Ok(())
            }
            DesktopEvent::Error(e) => Err(anyhow!(e)),
        };
        if let Err(e) = result {
            self.error(e);
        }
        self.publish();
    }
    fn update_hotkeys(&mut self) {
        if let Some(h) = &self.hotkeys {
            h.update_config(HotkeyConfig::from_settings(
                &self.store.data["settings"],
                &self.store.data["transforms"],
            ));
        }
    }
    fn action(&mut self, a: Action) -> Result<()> {
        if self.shutdown.requested.load(Ordering::SeqCst) {
            return Ok(());
        }
        match a {
            Action::Set(path, value) => {
                self.store.set_setting(&path, &value)?;
                self.update_hotkeys();
                if path == "micId" {
                    self.warm_microphone();
                }
                if path == "launchAtLogin" {
                    platform::set_autostart(value.as_bool().unwrap_or(false))?;
                }
                if matches!(path.as_str(), "model" | "llm" | "llmModel") {
                    let engines = self.engines.clone();
                    let db = self.store.data.clone();
                    let done = self.done_tx.clone();
                    self.rt["engine"] = json!("loading");
                    thread::spawn(move || {
                        let mut engine = engines.lock().unwrap();
                        let r = engine.prepare(&db);
                        let _ = done.send(Completion::Ready {
                            result: r,
                            speech: engine.speech_ready,
                            llm: engine.llm_ready,
                            error: engine.engine_error.clone(),
                        });
                    });
                }
            }
            Action::Upsert(coll, item) => {
                self.store.upsert(&coll, &item)?;
                self.update_hotkeys();
            }
            Action::Remove(coll, id) => {
                self.store.remove(&coll, &id)?;
                self.update_hotkeys();
            }
            Action::History(id, action) => {
                if action == "retry" {
                    self.retry(&id)?;
                } else {
                    self.store.history_action(&id, &action)?;
                }
            }
            Action::ToggleRecording => {
                if self.recording.is_some() {
                    self.stop()?;
                } else {
                    self.start("dictate", "handsfree")?;
                }
            }
            Action::CancelRecording => self.cancel(),
            Action::ToggleNotetaker => self.notetaker()?,
            Action::Assistant(text) => {
                self.ask(text, platform::active_window().unwrap_or_default())
            }
            Action::StopAssistant => {
                self.assistant.stop();
            }
            Action::Download(id) => {
                if self.rt["download"].is_string() {
                    return Ok(());
                }
                let engines = self.engines.clone();
                let done = self.done_tx.clone();
                let db = self.store.data.clone();
                self.rt["download"] = json!(id);
                thread::spawn(move || {
                    let mut engine = engines.lock().unwrap();
                    let r = engine.download_model(&id).and_then(|_| engine.prepare(&db));
                    let _ = done.send(Completion::Download(r));
                    let _ = done.send(Completion::Ready {
                        result: Ok(()),
                        speech: engine.speech_ready,
                        llm: engine.llm_ready,
                        error: engine.engine_error.clone(),
                    });
                });
            }
            Action::Transform(id, text) => self.transform(&id, text, None)?,
            Action::TransformSelection(id) => self.transform_selection(&id)?,
            Action::CaptureHotkey(target) => {
                self.capture_target = Some(target);
                if let Some(h) = &self.hotkeys {
                    h.capture_next_key();
                }
            }
            Action::Copy(text) => platform::copy_text(&text)?,
            Action::Play(id) => {
                let path = self.audio_path(&id)?;
                platform::play_audio(&path)?;
            }
            Action::Export => {
                self.rt["message"] = json!(format!(
                    "Exported to {}",
                    self.store.export_data()?.display()
                ));
            }
            Action::DeleteData => {
                self.cancel();
                if let Some(c) = self.meeting.take() {
                    c.recorder.cancel();
                }
                self.assistant.stop();
                self.generation = self.generation.wrapping_add(1);
                self.done_tx.epoch = self.done_tx.epoch.wrapping_add(1);
                self.pending = 0;
                self.rt["notetaker"] = json!(false);
                self.rt["processing"] = json!(false);
                self.rt["assistant"] = json!(false);
                self.store.delete_data()?;
            }
            Action::OpenData => {
                std::process::Command::new("xdg-open")
                    .arg(&self.store.data_dir)
                    .spawn()?;
            }
            Action::Quit => self.rt["quit"] = json!(true),
            Action::ShowHub => {
                self.rt["navigation"] = json!("home");
                self.rt["showHub"] = json!(now_ms());
            }
        }
        Ok(())
    }
    fn start(&mut self, kind: &str, mode: &str) -> Result<()> {
        let shutdown = self.shutdown.clone();
        let _resources = shutdown.resources.lock().unwrap_or_else(|e| e.into_inner());
        if shutdown.requested.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.recording.is_some() || self.rt["processing"] == true {
            return Ok(());
        }
        let id = new_id();
        let path = self.store.data_dir.join("audio").join(format!("{id}.wav"));
        let win = platform::active_window().unwrap_or_default();
        let mic = self.store.data["settings"]["micId"]
            .as_str()
            .filter(|m| !m.is_empty());
        let recorder = Recorder::start(&path, mic)?;
        let mute = if self.store.data["settings"]["muteWhileDictating"] == true {
            MuteGuard::mute().ok()
        } else {
            None
        };
        self.recording = Some(Capture {
            recorder,
            id,
            started: now_ms(),
            win,
            kind: kind.into(),
            _mute: mute,
        });
        self.rt["recording"] = json!(mode);
        self.rt["recordingKind"] = json!(kind);
        if self.store.data["settings"]["sounds"] == true {
            platform::play_tone(true);
        }
        Ok(())
    }
    fn cancel(&mut self) {
        if let Some(c) = self.recording.take() {
            c.recorder.cancel();
        }
        self.rt["recording"] = json!(false);
    }
    fn stop(&mut self) -> Result<()> {
        let Some(c) = self.recording.take() else {
            return Ok(());
        };
        self.rt["recording"] = json!(false);
        let recording = c.recorder.stop()?;
        drop(c._mute);
        if self.store.data["settings"]["sounds"] == true {
            platform::play_tone(false);
        }
        if recording.ms < 300 {
            let _ = std::fs::remove_file(recording.path);
            return Ok(());
        }
        self.pending += 1;
        self.rt["processing"] = json!(true);
        let engine = self.engines.clone();
        let db = self.store.data.clone();
        let done = self.done_tx.clone();
        thread::spawn(move || {
            let path = recording.path;
            let r = (|| {
                let mut e = engine.lock().unwrap();
                let raw = e.transcribe(&path, &db, true)?;
                let out = if c.kind == "assistant" {
                    text::apply_dictionary(&raw, &db["dictionary"])
                } else {
                    e.finish(&raw, &db, &c.win.cls, &c.win.title)?
                };
                Ok((raw, out))
            })();
            let _ = done.send(Completion::Dictation {
                id: c.id,
                started: c.started,
                win: c.win,
                kind: c.kind,
                path,
                ms: recording.ms,
                result: r,
                dry: std::env::var_os("LILT_DRY").is_some(),
            });
        });
        Ok(())
    }
    fn ask(&mut self, text: String, win: ActiveWindow) {
        self.generation += 1;
        let generation = self.generation;
        let done = self.done_tx.clone();
        let db = self.store.data.clone();
        self.rt["assistant"] = json!("running");
        let assistant = self.assistant.clone();
        thread::spawn(move || {
            let record = assistant.run(&text, &db["settings"], &win.cls, &win.title);
            let _ = done.send(Completion::Assistant(record, generation));
        });
    }
    fn audio_path(&self, id: &str) -> Result<PathBuf> {
        for coll in ["history", "meetings"] {
            if let Some(row) = self.store.data[coll]
                .as_array()
                .and_then(|a| a.iter().find(|r| r["id"] == id))
            {
                let name = row["audio"]
                    .as_str()
                    .ok_or_else(|| anyhow!("No saved audio"))?;
                if std::path::Path::new(name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    != Some(name)
                {
                    return Err(anyhow!("Invalid audio path"));
                }
                return Ok(self.store.data_dir.join("audio").join(name));
            }
        }
        Err(anyhow!("Unknown record"))
    }
    fn retry(&mut self, id: &str) -> Result<()> {
        let path = self.audio_path(id)?;
        let row = self.store.data["history"]
            .as_array()
            .and_then(|a| a.iter().find(|r| r["id"] == id))
            .cloned()
            .ok_or_else(|| anyhow!("Missing history"))?;
        let id = id.to_string();
        let engines = self.engines.clone();
        let db = self.store.data.clone();
        let done = self.done_tx.clone();
        self.pending += 1;
        self.rt["processing"] = json!(true);
        thread::spawn(move || {
            let r = (|| {
                let mut e = engines.lock().unwrap();
                let raw = e.transcribe(&path, &db, true)?;
                let text = e.finish(
                    &raw,
                    &db,
                    row["app"].as_str().unwrap_or(""),
                    row["title"].as_str().unwrap_or(""),
                )?;
                Ok((raw, text))
            })();
            let _ = done.send(Completion::Retry { id, result: r });
        });
        Ok(())
    }
    fn transform_selection(&mut self, key: &str) -> Result<()> {
        let win = platform::active_window()?;
        let text = platform::read_selection()?;
        if text.trim().is_empty() {
            return Ok(());
        }
        let id = self.store.data["transforms"]
            .as_array()
            .and_then(|a| a.iter().find(|r| r["key"] == key || r["id"] == key))
            .and_then(|r| r["id"].as_str())
            .unwrap_or(key)
            .to_string();
        self.transform(&id, text, Some(win))
    }
    fn transform(&mut self, id: &str, text: String, win: Option<ActiveWindow>) -> Result<()> {
        let transform = self.store.data["transforms"]
            .as_array()
            .and_then(|a| a.iter().find(|r| r["id"] == id))
            .cloned()
            .ok_or_else(|| anyhow!("Unknown transform"))?;
        let db = self.store.data.clone();
        let engine = self.engines.clone();
        let done = self.done_tx.clone();
        self.pending += 1;
        self.rt["processing"] = json!(true);
        thread::spawn(move || {
            let text = engine.lock().unwrap().transform(&transform, &text, &db);
            let _ = done.send(Completion::Transform { text, win });
        });
        Ok(())
    }
    fn notetaker(&mut self) -> Result<()> {
        let shutdown = self.shutdown.clone();
        let _resources = shutdown.resources.lock().unwrap_or_else(|e| e.into_inner());
        if shutdown.requested.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(c) = self.meeting.take() {
            self.rt["notetaker"] = json!(false);
            let audio = c.recorder.stop()?;
            self.pending += 1;
            self.rt["processing"] = json!(true);
            let engine = self.engines.clone();
            let db = self.store.data.clone();
            let done = self.done_tx.clone();
            thread::spawn(move || {
                let mut record = json!({"id":c.id,"title":"Untitled meeting","ts":c.started,"ms":audio.ms,"transcript":"","summary":"","audio":audio.path.file_name().unwrap_or_default().to_string_lossy()});
                match engine.lock().unwrap().meeting(&audio.path, &db) {
                    Ok((title, transcript, summary)) => {
                        record["title"] = json!(title);
                        record["transcript"] = json!(transcript);
                        record["summary"] = json!(summary);
                    }
                    Err(e) => record["summary"] = json!(format!("Transcription failed: {e}")),
                };
                let _ = done.send(Completion::Meeting {
                    record,
                    path: audio.path,
                    store_audio: db["settings"]["privacy"]["storeAudio"] == true,
                });
            });
        } else {
            let id = new_id();
            let path = self
                .store
                .data_dir
                .join("audio")
                .join(format!("meeting-{id}.wav"));
            let recorder = Recorder::start_meeting(&path)?;
            let started = now_ms();
            self.meeting = Some(Capture {
                recorder,
                id,
                started,
                win: ActiveWindow::default(),
                kind: "meeting".into(),
                _mute: None,
            });
            self.rt["notetaker"] = json!({"startedAt":started});
        }
        Ok(())
    }
    fn finish(&mut self, done: Finished) {
        if (done.epoch != self.done_tx.epoch
            && !matches!(
                &done.completion,
                Completion::Ready { .. } | Completion::Download(_)
            ))
            || self.shutdown.requested.load(Ordering::SeqCst)
        {
            match done.completion {
                Completion::Dictation { path, .. } | Completion::Meeting { path, .. } => {
                    let _ = std::fs::remove_file(path);
                }
                _ => {}
            }
            return;
        }
        if matches!(
            &done.completion,
            Completion::Dictation { .. }
                | Completion::Meeting { .. }
                | Completion::Retry { .. }
                | Completion::Transform { .. }
        ) {
            self.pending = self.pending.saturating_sub(1);
            self.rt["processing"] = json!(self.pending > 0);
        }
        self.complete(done.completion);
    }
    fn complete(&mut self, done: Completion) {
        match done {
            Completion::Ready {
                result,
                speech,
                llm,
                error,
            } => {
                self.rt["engine"] = json!(if speech { "ready" } else { "off" });
                self.rt["llm"] = json!(if llm { "ready" } else { "off" });
                self.rt["engineError"] = json!(error);
                if let Err(e) = result {
                    self.error(e);
                }
            }
            Completion::Download(r) => {
                if let Some(id) = self.rt["download"].as_str() {
                    self.download_progress
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(id);
                }
                self.rt["download"] = Value::Null;
                if let Err(e) = r {
                    self.error(e);
                } else {
                    self.rt["engine"] = json!("ready");
                }
            }
            Completion::Dictation {
                id,
                started,
                win,
                kind,
                path,
                ms,
                result,
                dry,
            } => match result {
                Ok((raw, text)) => {
                    let keep = !dry
                        && !text.trim().is_empty()
                        && kind != "assistant"
                        && self.store.data["settings"]["privacy"]["storeAudio"] == true;
                    if dry {
                        println!("{}", json!({"raw":raw,"text":text,"ms":ms}));
                    } else if kind == "assistant" {
                        self.ask(text, win);
                    } else if !text.trim().is_empty() {
                        if let Err(e) = platform::insert_text(&text, &win) {
                            self.error(e);
                        }
                        let row = json!({"id":id,"ts":started,"text":text,"raw":raw,"app":win.cls,"title":win.title,"words":text::count_words(&text),"ms":ms,"audio":if keep{json!(path.file_name().unwrap_or_default().to_string_lossy())}else{Value::Null},"dismissed":false,"flagged":false,"edited":raw!=text});
                        if let Err(e) = self.store.upsert("history", &row) {
                            let _ = std::fs::remove_file(&path);
                            self.error(e);
                        }
                    }
                    if !keep {
                        let _ = std::fs::remove_file(path);
                    }
                }
                Err(e) => {
                    self.error(e);
                    let _ = std::fs::remove_file(path);
                }
            },
            Completion::Retry { id, result } => match result {
                Ok((raw, text)) => {
                    if !self.store.data["history"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["id"] == id))
                    {
                        return;
                    }
                    let _=self.store.upsert("history",&json!({"id":id,"raw":raw,"text":text,"edited":raw!=text,"words":text::count_words(&text)}));
                }
                Err(e) => self.error(e),
            },
            Completion::Meeting {
                mut record,
                path,
                store_audio,
            } => {
                if !store_audio || self.store.data["settings"]["privacy"]["storeAudio"] != true {
                    let _ = std::fs::remove_file(&path);
                    record["audio"] = Value::Null;
                }
                if let Err(e) = self.store.upsert("meetings", &record) {
                    let _ = std::fs::remove_file(&path);
                    self.error(e);
                }
            }
            Completion::Transform { text, win } => match text {
                Ok(text) => {
                    let r = if let Some(win) = win {
                        platform::insert_text(&text, &win)
                    } else {
                        self.rt["transformResult"] = json!(text);
                        platform::copy_text(&text)
                    };
                    if let Err(e) = r {
                        self.error(e);
                    }
                }
                Err(e) => self.error(e),
            },
            Completion::Assistant(record, generation) => {
                if generation == self.generation {
                    self.rt["assistant"] = json!(false);
                }
                if let Err(e) = self.store.upsert("commands", &record) {
                    self.error(e);
                }
                if let Some(rows) = self.store.data["commands"].as_array_mut() {
                    rows.truncate(1000);
                }
                let _ = self.store.save();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> Controller {
        let dir = std::env::temp_dir().join(format!("lilt-runtime-test-{}", new_id()));
        let store = Store::load_at(dir.clone()).unwrap();
        let (_hot_tx, hot_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        Controller {
            store,
            state: Arc::new(Mutex::new(json!({}))),
            rt: json!({}),
            engines: Arc::new(Mutex::new(Engines::new(dir.clone()).unwrap())),
            download_progress: Arc::default(),
            published_download_progress: HashMap::new(),
            assistant: Assistant::new(dir),
            recording: None,
            meeting: None,
            hotkeys: None,
            hot_rx,
            done_tx: CompletionSender {
                tx: done_tx,
                epoch: 0,
            },
            done_rx,
            shutdown: Arc::new(Shutdown::default()),
            pending: 0,
            capture_target: None,
            generation: 0,
        }
    }

    #[test]
    fn deletion_discards_late_meeting_and_assistant_results() {
        let mut app = controller();
        let path = app.store.data_dir.join("audio/late.wav");
        std::fs::write(&path, b"private audio").unwrap();
        app.action(Action::DeleteData).unwrap();
        app.finish(Finished {
            epoch: 0,
            completion: Completion::Meeting {
                record: json!({"id":"late","transcript":"private"}),
                path: path.clone(),
                store_audio: true,
            },
        });
        app.finish(Finished {
            epoch: 0,
            completion: Completion::Assistant(json!({"id":"late","reply":"private"}), 0),
        });
        assert!(!path.exists());
        assert!(app.store.data["meetings"].as_array().unwrap().is_empty());
        assert!(app.store.data["commands"].as_array().unwrap().is_empty());
        std::fs::remove_dir_all(&app.store.data_dir).unwrap();
    }

    #[test]
    fn concurrent_completion_keeps_processing_and_retry_does_not_restore_removed_row() {
        let mut app = controller();
        app.pending = 2;
        app.finish(Finished {
            epoch: 0,
            completion: Completion::Retry {
                id: "removed".into(),
                result: Ok(("raw".into(), "result".into())),
            },
        });
        assert_eq!(app.rt["processing"], true);
        assert!(app.store.data["history"].as_array().unwrap().is_empty());
        app.finish(Finished {
            epoch: 0,
            completion: Completion::Retry {
                id: "removed".into(),
                result: Ok(("raw".into(), "result".into())),
            },
        });
        assert_eq!(app.rt["processing"], false);
        std::fs::remove_dir_all(&app.store.data_dir).unwrap();
    }

    #[test]
    fn meeting_uses_current_audio_privacy_setting() {
        let mut app = controller();
        let path = app.store.data_dir.join("audio/private.wav");
        std::fs::write(&path, b"audio").unwrap();
        app.store.data["settings"]["privacy"]["storeAudio"] = json!(false);
        app.finish(Finished {
            epoch: 0,
            completion: Completion::Meeting {
                record: json!({"id":"meeting","audio":"private.wav"}),
                path: path.clone(),
                store_audio: true,
            },
        });
        assert!(!path.exists());
        assert!(app.store.data["meetings"][0]["audio"].is_null());
        std::fs::remove_dir_all(&app.store.data_dir).unwrap();
    }
}
