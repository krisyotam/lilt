//! Linux desktop integration. All audio and input work happens outside the UI thread.
//!
//! The X11 helpers intentionally retain the same dependencies as the original
//! application: xinput, xdotool, xclip and PulseAudio's pactl/paplay. PipeWire's
//! PulseAudio compatibility server works as well. ffmpeg replaces Chromium's
//! microphone capture and produces Whisper-compatible 16 kHz mono PCM WAV files.

use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone, Debug, Default)]
pub struct ActiveWindow {
    pub id: String,
    pub cls: String,
    pub title: String,
}

fn output_timeout(command: &mut Command, timeout: Duration) -> Result<Output> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().context("missing process stdout")?;
    let mut stderr = child.stderr.take().context("missing process stderr")?;
    let out = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stdout.read_to_end(&mut b);
        b
    });
    let err = thread::spawn(move || {
        let mut b = Vec::new();
        let _ = stderr.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("desktop command timed out: {command:?}");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let output = Output {
        status,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    };
    if !output.status.success() {
        bail!(
            "desktop command failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output)
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = output_timeout(Command::new(program).args(args), Duration::from_secs(3))
        .with_context(|| {
            format!(
                "running {program}; ensure it is installed and the desktop session is available"
            )
        })?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn active_window() -> Result<ActiveWindow> {
    let id = run("xdotool", &["getactivewindow"])?.trim().to_owned();
    let cls = run("xdotool", &["getwindowclassname", &id])?
        .trim_end()
        .to_owned();
    let title = run("xdotool", &["getwindowname", &id])?
        .trim_end()
        .to_owned();
    Ok(ActiveWindow { id, cls, title })
}

pub fn is_terminal(class: &str) -> bool {
    let class = class.to_lowercase();
    [
        "st",
        "st-256color",
        "kitty",
        "alacritty",
        "foot",
        "xterm",
        "urxvt",
        "wezterm",
        "ghostty",
        "konsole",
        "gnome-terminal",
        "gnome-terminal-server",
        "xfce4-terminal",
        "tilix",
        "terminator",
    ]
    .contains(&class.as_str())
        || class.contains("terminal")
        || class.ends_with("term")
}

fn read_clipboard(selection: &str) -> Result<String> {
    run("xclip", &["-o", "-selection", selection])
}

pub fn read_selection() -> Result<String> {
    read_clipboard("primary")
}

pub fn copy_text(text: &str) -> Result<()> {
    write_clipboard("clipboard", text)
}

fn write_clipboard(selection: &str, text: &str) -> Result<()> {
    // xclip forks an owner process. Do not inherit pipes from it or wait for its
    // clipboard-owning child: that child must live until another owner appears.
    let mut child = Command::new("xclip")
        .args(["-selection", selection, "-i"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting xclip")?;
    child
        .stdin
        .take()
        .context("missing clipboard input")?
        .write_all(text.as_bytes())?;
    let status = child.wait()?;
    if !status.success() {
        bail!("xclip could not own the {selection} selection");
    }
    Ok(())
}

/// Paste into the window captured when recording began, then restore text
/// clipboards after applications have had time to request the new selection.
/// As in the Electron implementation, non-text clipboard formats are not saved.
pub fn insert_text(text: &str, target: &ActiveWindow) -> Result<()> {
    let old = read_clipboard("clipboard").ok();
    let primary = read_clipboard("primary").ok();
    write_clipboard("clipboard", text)?;
    write_clipboard("primary", text)?;
    let result = (|| -> Result<()> {
        if !target.id.is_empty() {
            run("xdotool", &["windowactivate", "--sync", &target.id])?;
        }
        run(
            "xdotool",
            &[
                "key",
                "--clearmodifiers",
                if is_terminal(&target.cls) {
                    "ctrl+shift+v"
                } else {
                    "ctrl+v"
                },
            ],
        )?;
        Ok(())
    })();
    let inserted = text.to_owned();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        // Do not overwrite something the user copied while transcription ran.
        if read_clipboard("clipboard").ok().as_deref() == Some(inserted.as_str()) {
            if let Some(old) = old {
                let _ = write_clipboard("clipboard", &old);
            }
        }
        if read_clipboard("primary").ok().as_deref() == Some(inserted.as_str()) {
            if let Some(primary) = primary {
                let _ = write_clipboard("primary", &primary);
            }
        }
    });
    result
}

#[derive(Clone, Debug)]
pub struct Microphone {
    pub id: String,
    pub label: String,
}

pub fn microphones() -> Result<Vec<Microphone>> {
    let raw = run("pactl", &["--format=json", "list", "sources"])?;
    let values: serde_json::Value = serde_json::from_str(&raw)?;
    let sources = values
        .as_array()
        .context("pactl returned invalid source data")?;
    Ok(sources
        .iter()
        .filter_map(|source| {
            let id = source.get("name")?.as_str()?;
            if id.ends_with(".monitor") {
                return None;
            }
            let label = source
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or(id);
            Some(Microphone {
                id: id.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect())
}

#[derive(Debug)]
pub struct Recording {
    pub path: PathBuf,
    pub ms: u64,
}

const PRE_ROLL_BYTES: usize = 16_000 * 2 * 300 / 1000;
const ERROR_LIMIT: usize = 32 * 1024;

/// A recording writes PCM as it arrives; even long recordings never accumulate
/// their audio in memory. Only the fixed 300 ms pre-roll remains resident.
struct PcmCapture {
    id: u64,
    file: fs::File,
    bytes: u32,
    error: Option<String>,
}
impl PcmCapture {
    fn append(&mut self, pcm: &[u8]) {
        if self.error.is_some() {
            return;
        }
        let Some(bytes) = self
            .bytes
            .checked_add(pcm.len() as u32)
            .filter(|n| *n <= u32::MAX - 36)
        else {
            self.error = Some("recording exceeds the WAV file size limit".into());
            return;
        };
        if let Err(error) = self.file.write_all(pcm) {
            self.error = Some(format!("writing microphone audio: {error}"));
        } else {
            self.bytes = bytes;
        }
    }
    fn finish(mut self) -> Result<()> {
        if let Some(error) = self.error.take() {
            bail!("{error}");
        }
        if self.bytes == 0 {
            bail!("microphone produced no audio");
        }
        self.file.seek(SeekFrom::Start(4))?;
        self.file.write_all(&(self.bytes + 36).to_le_bytes())?;
        self.file.seek(SeekFrom::Start(40))?;
        self.file.write_all(&self.bytes.to_le_bytes())?;
        self.file.flush()?;
        Ok(())
    }
}

#[derive(Default)]
struct WarmState {
    ring: VecDeque<u8>,
    capture: Option<PcmCapture>,
    next_id: u64,
    level: f32,
    error: Option<String>,
}
impl WarmState {
    fn receive(&mut self, pcm: &[u8]) {
        debug_assert_eq!(pcm.len() % 2, 0);
        let energy: f32 = pcm
            .chunks_exact(2)
            .map(|s| {
                let sample = i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0;
                sample * sample
            })
            .sum();
        self.level = (energy / (pcm.len() / 2).max(1) as f32).sqrt().min(1.0);
        if let Some(capture) = &mut self.capture {
            capture.append(pcm);
        }
        let excess = (self.ring.len() + pcm.len()).saturating_sub(PRE_ROLL_BYTES);
        self.ring.drain(..excess.min(self.ring.len()));
        self.ring
            .extend(pcm.iter().rev().take(PRE_ROLL_BYTES).rev().copied());
    }
}

struct WarmMicrophone {
    requested: String,
    child: Child,
    state: Arc<Mutex<WarmState>>,
    reader: Option<JoinHandle<()>>,
    errors: Arc<Mutex<Vec<u8>>>,
    error_reader: Option<JoinHandle<()>>,
}
impl Drop for WarmMicrophone {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.error_reader.take() {
            let _ = reader.join();
        }
        if let Ok(mut state) = self.state.lock() {
            state.level = 0.0;
            state.error = Some("microphone capture stopped".into());
        }
    }
}

static WARM_MICROPHONE: OnceLock<Mutex<Option<WarmMicrophone>>> = OnceLock::new();
fn warm_slot() -> &'static Mutex<Option<WarmMicrophone>> {
    WARM_MICROPHONE.get_or_init(|| Mutex::new(None))
}
fn microphone_source(microphone: Option<&str>) -> String {
    // Chromium device IDs in an existing database are opaque hashes. They
    // cannot identify PulseAudio sources, so migrate gracefully to default.
    microphone
        .filter(|s| !s.is_empty() && *s != "default")
        .and_then(|id| {
            microphones()
                .ok()
                .and_then(|sources| sources.into_iter().find(|s| s.id == id).map(|s| s.id))
        })
        .unwrap_or_else(|| "default".into())
}
fn read_errors(mut stderr: impl Read, output: Arc<Mutex<Vec<u8>>>) {
    let mut buffer = [0; 1024];
    while let Ok(count) = stderr.read(&mut buffer) {
        if count == 0 {
            break;
        }
        if let Ok(mut bytes) = output.lock() {
            let excess = (bytes.len() + count).saturating_sub(ERROR_LIMIT);
            let remove = excess.min(bytes.len());
            bytes.drain(..remove);
            bytes.extend_from_slice(&buffer[..count]);
        }
    }
}

/// Keep a single microphone stream open for immediate recording and pre-roll.
/// Call `stop_microphone` when the application exits or microphone access ends.
pub fn warm_microphone(microphone: Option<&str>) -> Result<()> {
    let mut slot = warm_slot()
        .lock()
        .map_err(|_| anyhow::anyhow!("microphone lock poisoned"))?;
    // The overwhelmingly common path must not spawn pactl for each recording.
    let requested = microphone.filter(|s| !s.is_empty()).unwrap_or("default");
    if let Some(warm) = slot.as_mut() {
        if warm.requested == requested
            && warm.child.try_wait()?.is_none()
            && warm
                .state
                .lock()
                .map(|s| s.error.is_none())
                .unwrap_or(false)
        {
            return Ok(());
        }
        if warm
            .state
            .lock()
            .map(|s| s.capture.is_some())
            .unwrap_or(false)
        {
            bail!("cannot change microphone while recording");
        }
    }
    let source = microphone_source(microphone);
    // Drop reaps both the process and its reader threads before replacement.
    *slot = None;
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "pulse",
            "-i",
            &source,
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting microphone capture; install ffmpeg with PulseAudio input support")?;
    let state = Arc::new(Mutex::new(WarmState::default()));
    let errors = Arc::new(Mutex::new(Vec::new()));
    let stdout = child.stdout.take().context("missing microphone stdout")?;
    let stderr = child.stderr.take().context("missing microphone stderr")?;
    let errors_out = errors.clone();
    let error_reader = thread::spawn(move || read_errors(stderr, errors_out));
    let state_out = state.clone();
    let reader = thread::spawn(move || {
        let mut stdout = stdout;
        let mut buffer = [0_u8; 640];
        loop {
            // 20 ms, sample-aligned packets keep the waveform responsive.
            match stdout.read_exact(&mut buffer) {
                Ok(()) => {
                    if let Ok(mut state) = state_out.lock() {
                        state.receive(&buffer);
                    }
                }
                Err(error) => {
                    if let Ok(mut state) = state_out.lock() {
                        state.level = 0.0;
                        state.error = Some(format!("microphone stream ended: {error}"));
                    }
                    break;
                }
            }
        }
    });
    let mut warm = WarmMicrophone {
        requested: requested.to_owned(),
        child,
        state,
        reader: Some(reader),
        errors,
        error_reader: Some(error_reader),
    };
    thread::sleep(Duration::from_millis(80));
    if warm.child.try_wait()?.is_some() {
        let errors = warm
            .errors
            .lock()
            .map(|e| String::from_utf8_lossy(&e).trim().to_owned())
            .unwrap_or_default();
        bail!("microphone capture failed: {errors}");
    }
    *slot = Some(warm);
    Ok(())
}

pub fn stop_microphone() {
    if let Ok(mut slot) = warm_slot().lock() {
        *slot = None;
    }
}

/// Root-mean-square amplitude, normalized to 0..=1, from the latest 20 ms.
pub fn microphone_level() -> f32 {
    warm_slot()
        .try_lock()
        .ok()
        .and_then(|slot| {
            slot.as_ref()
                .and_then(|warm| warm.state.try_lock().ok().map(|s| s.level))
        })
        .unwrap_or(0.0)
}

pub struct Recorder {
    child: Option<Child>,
    warm_capture: Option<(Arc<Mutex<WarmState>>, u64)>,
    path: PathBuf,
    started: Instant,
    errors: Arc<Mutex<Vec<u8>>>,
    error_reader: Option<JoinHandle<()>>,
}

impl Recorder {
    pub fn start(path: impl AsRef<Path>, microphone: Option<&str>) -> Result<Self> {
        warm_microphone(microphone)?;
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let slot = warm_slot()
            .lock()
            .map_err(|_| anyhow::anyhow!("microphone lock poisoned"))?;
        let warm = slot.as_ref().context("microphone was stopped")?;
        let mut state = warm
            .state
            .lock()
            .map_err(|_| anyhow::anyhow!("microphone state poisoned"))?;
        if let Some(error) = &state.error {
            bail!("{error}");
        }
        if state.capture.is_some() {
            bail!("microphone is already recording");
        }
        let mut file = fs::File::create(&path).context("creating microphone recording")?;
        file.write_all(&crate::text::wav_buffer(&[], 16000))?;
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        let mut capture = PcmCapture {
            id,
            file,
            bytes: 0,
            error: None,
        };
        let pre_roll: Vec<u8> = state.ring.iter().copied().collect();
        capture.append(&pre_roll);
        state.capture = Some(capture);
        Ok(Self {
            child: None,
            warm_capture: Some((warm.state.clone(), id)),
            path,
            started: Instant::now(),
            errors: Arc::new(Mutex::new(Vec::new())),
            error_reader: None,
        })
    }

    /// Capture both sides of a call: microphone plus the default sink monitor.
    pub fn start_meeting(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let sink = run("pactl", &["get-default-sink"])?;
        let mut command = Command::new("ffmpeg");
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "pulse",
            "-i",
            "default",
        ]);
        if !sink.trim().is_empty() {
            command.args([
                "-f",
                "pulse",
                "-i",
                &format!("{}.monitor", sink.trim()),
                "-filter_complex",
                "amix=inputs=2:duration=longest",
            ]);
        }
        Self::launch(path, command)
    }

    fn launch(path: PathBuf, mut command: Command) -> Result<Self> {
        let mut child = command
            .args(["-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-f", "wav"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting microphone capture; install ffmpeg with PulseAudio input support")?;
        let errors = Arc::new(Mutex::new(Vec::new()));
        let errors_out = errors.clone();
        let stderr = child.stderr.take().context("missing recorder stderr")?;
        let error_reader = thread::spawn(move || read_errors(stderr, errors_out));
        let mut recorder = Self {
            child: Some(child),
            warm_capture: None,
            path,
            started: Instant::now(),
            errors,
            error_reader: Some(error_reader),
        };
        thread::sleep(Duration::from_millis(80));
        if recorder
            .child
            .as_mut()
            .context("recorder exited")?
            .try_wait()?
            .is_some()
        {
            recorder.join_errors();
            bail!("microphone capture failed: {}", recorder.error_text());
        }
        Ok(recorder)
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn stop(mut self) -> Result<Recording> {
        let ms = self.elapsed_ms();
        if let Some((state, id)) = self.warm_capture.take() {
            let mut state = state
                .lock()
                .map_err(|_| anyhow::anyhow!("microphone state poisoned"))?;
            let capture = state
                .capture
                .take()
                .filter(|capture| capture.id == id)
                .context("recording already stopped")?;
            if let Some(error) = &state.error {
                drop(capture);
                let _ = fs::remove_file(&self.path);
                bail!("{error}");
            }
            drop(state);
            if let Err(error) = capture.finish() {
                let _ = fs::remove_file(&self.path);
                return Err(error);
            }
            return Ok(Recording {
                path: self.path.clone(),
                ms,
            });
        }
        let mut child = self.child.take().context("recording already stopped")?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(b"q\n");
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => (),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    self.join_errors();
                    let _ = fs::remove_file(&self.path);
                    return Err(error).context("waiting for microphone capture");
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                self.join_errors();
                let _ = fs::remove_file(&self.path);
                bail!("microphone capture did not finish within five seconds");
            }
            thread::sleep(Duration::from_millis(10));
        };
        self.join_errors();
        if !status.success() {
            let _ = fs::remove_file(&self.path);
            bail!("microphone capture failed: {}", self.error_text());
        }
        if fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0) <= 44 {
            let _ = fs::remove_file(&self.path);
            bail!("microphone produced no audio");
        }
        Ok(Recording {
            path: self.path.clone(),
            ms,
        })
    }

    pub fn cancel(mut self) {
        self.kill();
        let _ = fs::remove_file(&self.path);
    }

    fn error_text(&self) -> String {
        self.errors
            .lock()
            .map(|s| String::from_utf8_lossy(&s).trim().to_owned())
            .unwrap_or_default()
    }
    fn join_errors(&mut self) {
        if let Some(reader) = self.error_reader.take() {
            let _ = reader.join();
        }
    }
    fn kill(&mut self) {
        if let Some((state, id)) = self.warm_capture.take() {
            if let Ok(mut state) = state.lock() {
                if state
                    .capture
                    .as_ref()
                    .is_some_and(|capture| capture.id == id)
                {
                    state.capture = None;
                }
            }
        }
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.join_errors();
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.child.is_some() || self.warm_capture.is_some() {
            self.kill();
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Only unmute if this recording changed the sink from audible to muted.
pub struct MuteGuard {
    restore: bool,
}
impl MuteGuard {
    pub fn mute() -> Result<Self> {
        Self::new(true)
    }
    pub fn new(enabled: bool) -> Result<Self> {
        let restore =
            enabled && !run("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])?.contains("yes");
        if restore {
            run("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "1"])?;
        }
        Ok(Self { restore })
    }
}
impl Drop for MuteGuard {
    fn drop(&mut self) {
        if self.restore {
            let _ = run("pactl", &["set-sink-mute", "@DEFAULT_SINK@", "0"]);
        }
    }
}

pub fn play_audio(path: impl AsRef<Path>) -> Result<()> {
    let path = path.as_ref().to_path_buf();
    // Reap playback children even when the UI does not need a completion event.
    let mut child = Command::new("ffplay")
        .args(["-nodisp", "-autoexit", "-loglevel", "error"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("starting audio playback; install ffplay")?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn play_tone(start: bool) {
    thread::spawn(move || {
        let mut child = match Command::new("paplay")
            .args(["--raw", "--format=s16le", "--rate=48000", "--channels=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => return,
        };
        let mut pcm = Vec::with_capacity(16_320);
        let mut phase = 0.0_f64;
        for i in 0..8_160 {
            let t = i as f64 / 48_000.0;
            let progress = (t / 0.09).min(1.0);
            let (from, to): (f64, f64) = if start {
                (560.0, 820.0)
            } else {
                (820.0, 560.0)
            };
            phase += std::f64::consts::TAU * from * (to / from).powf(progress) / 48_000.0;
            let gain = if t < 0.015 {
                t / 0.015
            } else {
                ((0.15 - t) / 0.135).max(0.0)
            };
            let sample = (phase.sin() * gain * 0.1 * i16::MAX as f64) as i16;
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(&pcm);
        }
        let _ = child.wait();
    });
}

pub fn set_autostart(enabled: bool) -> Result<()> {
    let home = std::env::var_os("HOME").context("HOME is unavailable")?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home).join(".config"));
    let file = config.join("autostart/lilt.desktop");
    if !enabled {
        match fs::remove_file(file) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        return Ok(());
    }
    let executable = std::env::current_exe()?;
    let path = executable
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('`', "\\`")
        .replace('$', "\\$")
        .replace('%', "%%");
    fs::create_dir_all(file.parent().context("missing autostart directory")?)?;
    fs::write(
        file,
        format!(
            "[Desktop Entry]\nType=Application\nName=lilt\nExec=\"{path}\" --hidden\nX-GNOME-Autostart-enabled=true\n"
        ),
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingKind {
    Dictate,
    Assistant,
}
impl RecordingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dictate => "dictate",
            Self::Assistant => "assistant",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingMode {
    Hold,
    HandsFree,
}
impl RecordingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::HandsFree => "handsfree",
        }
    }
}

#[derive(Clone, Debug)]
pub enum DesktopEvent {
    StartRecording { kind: String, mode: String },
    StopRecording,
    CancelRecording,
    HandsFree,
    CapturedKey { keycode: u32, label: String },
    CaptureTimedOut,
    ToggleNotetaker,
    Transform(String),
    Error(String),
}

#[derive(Clone, Debug)]
pub struct HotkeyConfig {
    pub dictation_key: u32,
    pub assistant_key: u32,
    pub assistant_enabled: bool,
    /// (single letter/digit shortcut, transform ID), with Ctrl+Alt modifiers.
    pub transforms: Vec<(String, String)>,
}
impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            dictation_key: 108,
            assistant_key: 50,
            assistant_enabled: true,
            transforms: Vec::new(),
        }
    }
}
impl HotkeyConfig {
    pub fn from_settings(settings: &serde_json::Value, transforms: &serde_json::Value) -> Self {
        let mut config = Self {
            dictation_key: settings["hotkey"]["keycode"].as_u64().unwrap_or(108) as u32,
            assistant_key: settings["assistant"]["hotkey"]["keycode"]
                .as_u64()
                .unwrap_or(50) as u32,
            assistant_enabled: settings["assistant"]["enabled"].as_bool().unwrap_or(true),
            transforms: Vec::new(),
        };
        if settings["transformsOptIn"].as_bool().unwrap_or(true) {
            if let Some(items) = transforms.as_array() {
                for item in items {
                    if let (Some(key), Some(id)) = (item["key"].as_str(), item["id"].as_str()) {
                        if key.len() == 1 && key.chars().all(|c| c.is_ascii_alphanumeric()) {
                            config.transforms.push((key.to_owned(), id.to_owned()));
                        }
                    }
                }
            }
        }
        config
    }
}

enum WatcherCommand {
    Configure(HotkeyConfig),
    Capture,
    Busy(bool),
    Recording(Option<(RecordingKind, RecordingMode)>),
    Shutdown,
}

/// Own this for the application lifetime. Its worker restarts xinput after a
/// server disconnect; Drop stops and reaps it. Events can be polled by GPUI.
pub struct HotkeyWatcher {
    commands: mpsc::Sender<WatcherCommand>,
    worker: Option<JoinHandle<()>>,
}
impl HotkeyWatcher {
    pub fn start(config: HotkeyConfig, events: mpsc::Sender<DesktopEvent>) -> Result<Self> {
        let child = spawn_xinput()
            .context("starting global hotkeys; install xinput and use an X11 session")?;
        let (commands, receiver) = mpsc::channel();
        let worker = thread::spawn(move || watch_hotkeys(child, config, receiver, events));
        Ok(Self {
            commands,
            worker: Some(worker),
        })
    }
    pub fn update_config(&self, config: HotkeyConfig) {
        let _ = self.commands.send(WatcherCommand::Configure(config));
    }
    pub fn capture_next_key(&self) {
        let _ = self.commands.send(WatcherCommand::Capture);
    }
    pub fn set_busy(&self, busy: bool) {
        let _ = self.commands.send(WatcherCommand::Busy(busy));
    }
    pub fn set_recording(&self, recording: Option<(RecordingKind, RecordingMode)>) {
        let _ = self.commands.send(WatcherCommand::Recording(recording));
    }
}
impl Drop for HotkeyWatcher {
    fn drop(&mut self) {
        let _ = self.commands.send(WatcherCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn spawn_xinput() -> Result<Child> {
    Ok(Command::new("xinput")
        .args(["test-xi2", "--root", "3"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?)
}

fn input_reader(child: &mut Child) -> mpsc::Receiver<(bool, u32)> {
    let (sender, receiver) = mpsc::channel();
    if let Some(stdout) = child.stdout.take() {
        thread::spawn(move || {
            let mut event_type = 0;
            for line in BufReader::new(stdout)
                .lines()
                .map_while(std::result::Result::ok)
            {
                let trimmed = line.trim();
                if let Some(event) = trimmed.strip_prefix("EVENT type ") {
                    event_type = event
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<u32>().ok())
                        .unwrap_or(0);
                } else if let Some(detail) = trimmed.strip_prefix("detail:") {
                    if event_type == 13 || event_type == 14 {
                        if let Ok(code) = detail.trim().parse() {
                            if sender.send((event_type == 13, code)).is_err() {
                                break;
                            }
                        }
                        event_type = 0;
                    }
                }
            }
        });
    }
    receiver
}

struct Keys {
    config: HotkeyConfig,
    down: HashSet<u32>,
    recording: Option<(RecordingKind, RecordingMode)>,
    busy: bool,
    press: Instant,
    last_tap: Option<(Instant, RecordingKind)>,
    pending: Option<Instant>,
    chord: bool,
    capture: Option<Instant>,
    labels: HashMap<u32, String>,
}

impl Keys {
    fn new(config: HotkeyConfig) -> Self {
        Self::with_labels(config, key_map())
    }
    fn with_labels(config: HotkeyConfig, labels: HashMap<u32, String>) -> Self {
        Self {
            config,
            down: HashSet::new(),
            recording: None,
            busy: false,
            press: Instant::now(),
            last_tap: None,
            pending: None,
            chord: false,
            capture: None,
            labels,
        }
    }
    fn emit_start(
        &mut self,
        kind: RecordingKind,
        mode: RecordingMode,
        out: &mpsc::Sender<DesktopEvent>,
    ) {
        if self.busy || self.recording.is_some() {
            return;
        }
        self.recording = Some((kind, mode));
        let _ = out.send(DesktopEvent::StartRecording {
            kind: kind.as_str().into(),
            mode: mode.as_str().into(),
        });
    }
    fn double_tap(&self, now: Instant, kind: RecordingKind) -> bool {
        self.last_tap
            .map(|(time, previous)| {
                previous == kind && now.duration_since(time) < Duration::from_millis(400)
            })
            .unwrap_or(false)
    }
    fn tick(&mut self, out: &mpsc::Sender<DesktopEvent>) {
        let now = Instant::now();
        if self.capture.is_some_and(|deadline| now >= deadline) {
            self.capture = None;
            let _ = out.send(DesktopEvent::CaptureTimedOut);
        }
        if self.pending.is_some_and(|deadline| now >= deadline) {
            self.pending = None;
            self.emit_start(RecordingKind::Assistant, RecordingMode::Hold, out);
        }
    }
    fn key(&mut self, pressed: bool, code: u32, out: &mpsc::Sender<DesktopEvent>) {
        let now = Instant::now();
        if pressed {
            if !self.down.insert(code) {
                return;
            }
            if self.capture.is_some() {
                self.capture = None;
                let _ = if code == 9 {
                    out.send(DesktopEvent::CaptureTimedOut)
                } else {
                    out.send(DesktopEvent::CapturedKey {
                        keycode: code,
                        label: key_label(code),
                    })
                };
                return;
            }
            if code == 9 && self.recording.is_some() {
                self.recording = None;
                self.pending = None;
                self.last_tap = None;
                let _ = out.send(DesktopEvent::CancelRecording);
                return;
            }
            let ctrl = self.down.contains(&37) || self.down.contains(&105);
            let alt = self.down.contains(&64) || self.down.contains(&108);
            if ctrl && alt {
                if self
                    .labels
                    .get(&code)
                    .is_some_and(|name| name.eq_ignore_ascii_case("m"))
                {
                    let _ = out.send(DesktopEvent::ToggleNotetaker);
                }
                if let Some(key) = self.labels.get(&code) {
                    for (shortcut, id) in &self.config.transforms {
                        if key.eq_ignore_ascii_case(shortcut) {
                            let _ = out.send(DesktopEvent::Transform(id.clone()));
                        }
                    }
                }
            }
            if self.pending.take().is_some() {
                return;
            }
            if matches!(self.recording, Some((_, RecordingMode::Hold))) {
                self.chord = true;
                return;
            }
            let kind = if code == self.config.dictation_key {
                RecordingKind::Dictate
            } else if self.config.assistant_enabled && code == self.config.assistant_key {
                RecordingKind::Assistant
            } else {
                return;
            };
            self.press = now;
            self.chord = false;
            if matches!(self.recording, Some((_, RecordingMode::HandsFree))) {
                self.recording = None;
                let _ = out.send(DesktopEvent::StopRecording);
                return;
            }
            if self.busy {
                return;
            }
            if kind == RecordingKind::Assistant {
                self.pending = Some(now + Duration::from_millis(200));
            } else {
                self.emit_start(kind, RecordingMode::Hold, out);
            }
        } else {
            if !self.down.remove(&code) {
                return;
            }
            if self.pending.is_some() && code == self.config.assistant_key {
                self.pending = None;
                if self.double_tap(now, RecordingKind::Assistant) {
                    self.last_tap = None;
                    self.emit_start(RecordingKind::Assistant, RecordingMode::HandsFree, out);
                } else {
                    self.last_tap = Some((now, RecordingKind::Assistant));
                }
                return;
            }
            let Some((kind, RecordingMode::Hold)) = self.recording else {
                return;
            };
            let key = if kind == RecordingKind::Assistant {
                self.config.assistant_key
            } else {
                self.config.dictation_key
            };
            if code != key {
                return;
            }
            if self.chord {
                self.last_tap = None;
                self.recording = None;
                let _ = out.send(DesktopEvent::CancelRecording);
                return;
            }
            if now.duration_since(self.press) >= Duration::from_millis(250) {
                self.last_tap = None;
                self.recording = None;
                let _ = out.send(DesktopEvent::StopRecording);
                return;
            }
            if self.double_tap(now, kind) {
                self.recording = Some((kind, RecordingMode::HandsFree));
                self.last_tap = None;
                let _ = out.send(DesktopEvent::HandsFree);
            } else {
                self.last_tap = Some((now, kind));
                self.recording = None;
                let _ = out.send(DesktopEvent::CancelRecording);
            }
        }
    }
}

fn watch_hotkeys(
    mut child: Child,
    config: HotkeyConfig,
    commands: mpsc::Receiver<WatcherCommand>,
    events: mpsc::Sender<DesktopEvent>,
) {
    let mut input = input_reader(&mut child);
    let mut keys = Keys::new(config);
    let mut retry_at = None;
    loop {
        while let Ok(command) = commands.try_recv() {
            match command {
                WatcherCommand::Shutdown => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                WatcherCommand::Configure(config) => {
                    keys.config = config;
                    keys.pending = None;
                    keys.down.clear();
                }
                WatcherCommand::Capture => {
                    keys.capture = Some(Instant::now() + Duration::from_secs(10));
                    keys.pending = None;
                }
                WatcherCommand::Busy(busy) => keys.busy = busy,
                WatcherCommand::Recording(recording) => {
                    keys.recording = recording;
                    keys.pending = None;
                }
            }
        }
        match input.recv_timeout(Duration::from_millis(10)) {
            Ok((pressed, code)) => keys.key(pressed, code, &events),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if retry_at.is_none() {
                    let _ = child.wait();
                    keys.down.clear();
                    keys.pending = None;
                    if keys.recording.take().is_some() {
                        let _ = events.send(DesktopEvent::CancelRecording);
                    }
                    let _ = events.send(DesktopEvent::Error(
                        "Global hotkeys disconnected; reconnecting to X11.".into(),
                    ));
                    retry_at = Some(Instant::now() + Duration::from_secs(1));
                }
                if retry_at.is_some_and(|when| Instant::now() >= when) {
                    match spawn_xinput() {
                        Ok(new_child) => {
                            child = new_child;
                            input = input_reader(&mut child);
                            retry_at = None;
                        }
                        Err(_) => retry_at = Some(Instant::now() + Duration::from_secs(1)),
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        keys.tick(&events);
    }
}

fn key_map() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    if let Ok(raw) = run("xmodmap", &["-pke"]) {
        for line in raw.lines() {
            let Some((left, right)) = line.split_once('=') else {
                continue;
            };
            if let Some(code) = left.split_whitespace().nth(1).and_then(|s| s.parse().ok()) {
                if let Some(name) = right.split_whitespace().next() {
                    map.insert(code, name.to_owned());
                }
            }
        }
    }
    map
}

pub fn key_label(code: u32) -> String {
    match code {
        9 => "Escape",
        37 => "Left Ctrl",
        105 => "Right Ctrl",
        64 => "Left Alt",
        108 => "Right Alt",
        50 => "Left Shift",
        62 => "Right Shift",
        133 => "Left Super",
        134 => "Right Super",
        66 => "Caps Lock",
        135 => "Menu",
        65 => "Space",
        95 => "F11",
        96 => "F12",
        118 => "Insert",
        127 => "Pause",
        78 => "Scroll Lock",
        67..=76 => return format!("F{}", code - 66),
        _ => return format!("Key {code}"),
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys() -> (
        Keys,
        mpsc::Sender<DesktopEvent>,
        mpsc::Receiver<DesktopEvent>,
    ) {
        let (sender, receiver) = mpsc::channel();
        // Tests are entirely independent of X11, PulseAudio, and helper binaries.
        let labels = HashMap::from([(58, "m".into()), (54, "c".into())]);
        (
            Keys::with_labels(HotkeyConfig::default(), labels),
            sender,
            receiver,
        )
    }

    #[test]
    fn hold_stops_once_and_ignores_key_repeat() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 108, &sender);
        keys.key(true, 108, &sender);
        assert!(
            matches!(receiver.try_recv().unwrap(), DesktopEvent::StartRecording { kind, mode } if kind == "dictate" && mode == "hold")
        );
        assert!(receiver.try_recv().is_err());
        keys.press = Instant::now() - Duration::from_millis(300);
        keys.key(false, 108, &sender);
        keys.key(false, 108, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::StopRecording
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn dictation_double_tap_latches_until_next_hotkey() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 108, &sender);
        keys.key(false, 108, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::StartRecording { .. }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::CancelRecording
        ));
        keys.key(true, 108, &sender);
        keys.key(false, 108, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::StartRecording { .. }
        ));
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::HandsFree
        ));
        assert_eq!(
            keys.recording,
            Some((RecordingKind::Dictate, RecordingMode::HandsFree))
        );
        keys.key(true, 108, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::StopRecording
        ));
    }

    #[test]
    fn assistant_double_tap_avoids_opening_on_normal_shift() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 50, &sender);
        keys.key(false, 50, &sender);
        assert!(receiver.try_recv().is_err());
        keys.key(true, 50, &sender);
        keys.key(false, 50, &sender);
        assert!(
            matches!(receiver.try_recv().unwrap(), DesktopEvent::StartRecording { kind, mode } if kind == "assistant" && mode == "handsfree")
        );
    }

    #[test]
    fn assistant_shift_chord_does_not_start_recording() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 50, &sender);
        keys.key(true, 54, &sender);
        keys.key(false, 54, &sender);
        keys.key(false, 50, &sender);
        keys.tick(&sender);
        assert!(receiver.try_recv().is_err());
        assert!(keys.pending.is_none());
    }

    #[test]
    fn assistant_hold_starts_after_pending_deadline() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 50, &sender);
        keys.pending = Some(Instant::now() - Duration::from_millis(1));
        keys.tick(&sender);
        assert!(
            matches!(receiver.try_recv().unwrap(), DesktopEvent::StartRecording { kind, mode } if kind == "assistant" && mode == "hold")
        );
        keys.press = Instant::now() - Duration::from_millis(300);
        keys.key(false, 50, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::StopRecording
        ));
    }

    #[test]
    fn chords_cancel_hold_and_escape_cancels_handsfree() {
        let (mut keys, sender, receiver) = keys();
        keys.key(true, 108, &sender);
        let _ = receiver.try_recv();
        keys.key(true, 54, &sender);
        keys.key(false, 108, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::CancelRecording
        ));
        keys.recording = Some((RecordingKind::Assistant, RecordingMode::HandsFree));
        keys.key(true, 9, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::CancelRecording
        ));
        assert!(keys.recording.is_none());
    }

    #[test]
    fn busy_blocks_recording_and_capture_consumes_key() {
        let (mut keys, sender, receiver) = keys();
        keys.busy = true;
        keys.key(true, 108, &sender);
        keys.key(false, 108, &sender);
        assert!(receiver.try_recv().is_err());
        keys.capture = Some(Instant::now() + Duration::from_secs(10));
        keys.key(true, 50, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::CapturedKey { keycode: 50, .. }
        ));
        assert!(keys.pending.is_none());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn control_alt_shortcuts_dispatch_transform_and_meeting() {
        let (mut keys, sender, receiver) = keys();
        keys.config.transforms.push(("c".into(), "cleanup".into()));
        keys.key(true, 37, &sender);
        keys.key(true, 64, &sender);
        keys.key(true, 54, &sender);
        assert!(
            matches!(receiver.try_recv().unwrap(), DesktopEvent::Transform(id) if id == "cleanup")
        );
        keys.key(true, 58, &sender);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DesktopEvent::ToggleNotetaker
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn preroll_is_bounded_sample_aligned_and_measures_rms() {
        let mut state = WarmState::default();
        state.receive(&vec![0; PRE_ROLL_BYTES]);
        assert_eq!(state.ring.len(), PRE_ROLL_BYTES);
        let pcm = i16::MAX.to_le_bytes().repeat(320);
        state.receive(&pcm);
        assert_eq!(state.ring.len(), PRE_ROLL_BYTES);
        assert_eq!(
            state
                .ring
                .iter()
                .rev()
                .take(640)
                .copied()
                .collect::<Vec<_>>(),
            pcm.iter().rev().copied().collect::<Vec<_>>()
        );
        assert!(state.level > 0.99 && state.level <= 1.0);
    }

    #[test]
    fn streamed_capture_finalizes_wav_header_and_pcm() {
        let path = std::env::temp_dir().join(format!("lilt-pcm-test-{}.wav", uuid::Uuid::new_v4()));
        let mut file = fs::File::create(&path).unwrap();
        file.write_all(&crate::text::wav_buffer(&[], 16000))
            .unwrap();
        let mut capture = PcmCapture {
            id: 1,
            file,
            bytes: 0,
            error: None,
        };
        capture.append(&[1, 2, 3, 4]);
        capture.append(&[5, 6]);
        capture.finish().unwrap();
        let wav = fs::read(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 6);
        assert_eq!(&wav[44..], &[1, 2, 3, 4, 5, 6]);
    }
}
