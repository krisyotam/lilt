//! Native freedesktop StatusNotifierItem tray, independent of GPUI and GTK.
use crate::runtime::{Action, Backend};
use anyhow::{Context, Result, bail};
use ksni::{Icon, MenuItem, blocking::TrayMethods, menu::StandardItem};
use serde_json::Value;
use std::{sync::mpsc, thread, time::Duration};

/// Keep this guard alive for the desktop application's lifetime.
///
/// Dropping it wakes the worker and requests D-Bus service shutdown. Shutdown
/// never waits for the session bus on the UI thread, even during initialization.
pub struct TrayGuard {
    stop: mpsc::Sender<()>,
}

impl Drop for TrayGuard {
    fn drop(&mut self) {
        let _ = self.stop.send(());
    }
}

/// Start the tray without waiting for D-Bus registration on the calling thread.
/// A desktop with no StatusNotifierWatcher remains usable; its registration
/// error is logged by the worker and does not terminate the application.
pub fn start(backend: Backend) -> Result<TrayGuard> {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        bail!("tray unavailable: no graphical desktop session");
    }
    let (stop, stopped) = mpsc::channel();
    thread::Builder::new()
        .name("lilt-tray".into())
        .spawn(move || run(backend, stopped))
        .context("start system tray worker")?;
    Ok(TrayGuard { stop })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct TrayState {
    revision: u64,
    recording: bool,
    processing: bool,
    meeting: bool,
    assistant: bool,
}

impl TrayState {
    fn read(backend: &Backend) -> Self {
        // Only read five small fields, rather than cloning history and settings
        // four times each second while the tray is idle.
        let snapshot = backend.state.lock().unwrap_or_else(|e| e.into_inner());
        let rt = &snapshot["runtime"];
        Self {
            revision: rt["revision"].as_u64().unwrap_or(0),
            recording: active(&rt["recording"]),
            processing: active(&rt["processing"]),
            meeting: active(&rt["notetaker"]),
            assistant: active(&rt["assistant"]),
        }
    }
}

fn active(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn run(backend: Backend, stopped: mpsc::Receiver<()>) {
    let mut state = TrayState::read(&backend);
    let tray = LiltTray {
        backend: backend.clone(),
        state,
    };
    let handle = match tray.spawn() {
        Ok(handle) => handle,
        Err(error) => {
            eprintln!("lilt tray: {error}");
            return;
        }
    };
    loop {
        match stopped.recv_timeout(Duration::from_millis(250)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if handle.is_closed() {
            return;
        }
        let next = TrayState::read(&backend);
        if next.revision != state.revision {
            state = next;
            if handle.update(|tray| tray.state = next).is_none() {
                return;
            }
        }
    }
    // Handles a guard dropped during D-Bus initialization as well: its queued
    // stop message is consumed immediately after registration completes.
    let _ = handle.shutdown();
}

struct LiltTray {
    backend: Backend,
    state: TrayState,
}

impl LiltTray {
    fn item(label: &str, enabled: bool, action: Action) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            enabled,
            activate: Box::new(move |tray: &mut Self| tray.backend.dispatch(action.clone())),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for LiltTray {
    fn id(&self) -> String {
        "lilt".into()
    }

    fn title(&self) -> String {
        let status = if self.state.recording {
            "Recording"
        } else if self.state.processing {
            "Processing"
        } else if self.state.meeting {
            "Notetaker recording"
        } else if self.state.assistant {
            "Assistant running"
        } else {
            "Ready"
        };
        format!("lilt — {status}")
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.backend.dispatch(Action::ShowHub);
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        [16, 22, 32]
            .into_iter()
            .map(|size| microphone_icon(size, self.state.recording || self.state.meeting))
            .collect()
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let state = self.state;
        vec![
            Self::item("Open lilt", true, Action::ShowHub),
            MenuItem::Separator,
            Self::item(
                if state.recording {
                    "Stop dictation"
                } else {
                    "Start dictation"
                },
                state.recording || !state.processing,
                Action::ToggleRecording,
            ),
            Self::item("Cancel dictation", state.recording, Action::CancelRecording),
            Self::item(
                if state.meeting {
                    "Stop notetaker"
                } else {
                    "Start notetaker"
                },
                state.meeting || !state.processing,
                Action::ToggleNotetaker,
            ),
            Self::item("Stop assistant", state.assistant, Action::StopAssistant),
            MenuItem::Separator,
            Self::item("Quit lilt", true, Action::Quit),
        ]
    }

    fn menu_about_to_show(&mut self) {
        self.state = TrayState::read(&self.backend);
    }
}

/// Tiny scalable microphone, encoded as network-order ARGB for SNI. Keeping
/// the icon here avoids depending on a desktop icon theme or image decoder.
fn microphone_icon(size: i32, recording: bool) -> Icon {
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    let color = if recording {
        [255, 244, 83, 83]
    } else {
        [255, 234, 138, 69]
    };
    for y in 0..size {
        for x in 0..size {
            let px = (x as f32 + 0.5) / size as f32;
            let py = (y as f32 + 0.5) / size as f32;
            let stem = (px - 0.5).abs() < 0.035 && (0.68..0.86).contains(&py);
            let base = (0.34..0.66).contains(&px) && (0.83..0.89).contains(&py);
            let capsule_y = py.clamp(0.27, 0.49);
            let capsule = (px - 0.5).powi(2) + (py - capsule_y).powi(2) < 0.13f32.powi(2);
            let dx = px - 0.5;
            let dy = py - 0.48;
            let radius = (dx * dx + dy * dy).sqrt();
            let cradle = (0.20..0.26).contains(&radius) && py > 0.47;
            data.extend_from_slice(if stem || base || capsule || cradle {
                &color
            } else {
                &[0, 0, 0, 0]
            });
        }
    }
    Icon {
        width: size,
        height: size,
        data,
    }
}
