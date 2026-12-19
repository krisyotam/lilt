use anyhow::{Result, bail};
use lilt::{engines::Engines, store::Store};
use serde_json::json;
use std::{path::PathBuf, time::Instant};
#[cfg(feature = "desktop")]
mod bar;
#[cfg(feature = "desktop")]
mod input;
#[cfg(feature = "desktop")]
mod ui;

fn main() {
    if let Err(error) = run() {
        eprintln!("lilt: {error:#}");
        std::process::exit(1);
    }
}
fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version") | Some("-V") => {
            println!("lilt {} (Rust + GPUI)", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--help") | Some("-h") => {
            println!(
                "lilt — local voice dictation\n\n  lilt                         Open the native GPUI hub\n  lilt --transcribe FILE        Transcribe a file, print JSON, exit\n  lilt --ask COMMAND            Send a command to the running assistant\n  lilt --check                  Check installed tools and models\n  lilt --version                Show version\n\nLILT_DRY=1 disables dictation paste/history. LILT_LLM selects cleanup backend."
            );
            Ok(())
        }
        Some("--transcribe") => {
            let path = PathBuf::from(
                args.next()
                    .ok_or_else(|| anyhow::anyhow!("--transcribe needs a file"))?,
            );
            if !path.is_file() {
                bail!("Audio file does not exist: {}", path.display());
            }
            let mut store = Store::load()?;
            if let Ok(llm) = std::env::var("LILT_LLM") {
                store.data["settings"]["llm"] = json!(llm);
            }
            let mut engine = Engines::new(store.data_dir.clone())?;
            engine.prepare(&store.data)?;
            let start = Instant::now();
            let raw = engine.transcribe(&path, &store.data, true)?;
            let transcribe_ms = start.elapsed().as_millis();
            let text = engine.finish(
                &raw,
                &store.data,
                &std::env::var("LILT_APP").unwrap_or_default(),
                "",
            )?;
            println!(
                "{}",
                json!({"raw":raw,"text":text,"engine":store.data["settings"]["model"],"llm":if engine.llm_ready{"ready"}else{"off"},"transcribeMs":transcribe_ms,"cleanupMs":start.elapsed().as_millis()-transcribe_ms})
            );
            Ok(())
        }
        Some("--ask") => {
            let text = args.collect::<Vec<_>>().join(" ");
            if text.trim().is_empty() {
                bail!("--ask needs a command");
            }
            lilt::server::send_command(&text)
        }
        Some("--check") => {
            let store = Store::load()?;
            let mut missing = vec![];
            for tool in [
                "ffmpeg",
                "whisper-server",
                "xinput",
                "xdotool",
                "xclip",
                "pactl",
            ] {
                let found = std::process::Command::new("sh")
                    .args(["-c", &format!("command -v {tool}")])
                    .output()
                    .is_ok_and(|o| o.status.success());
                println!("{} {tool}", if found { "✓" } else { "✗" });
                if !found {
                    missing.push(tool);
                }
            }
            println!("Data: {}", store.data_dir.display());
            for model in lilt::store::catalog().as_array().unwrap() {
                let installed = store
                    .data_dir
                    .join("models")
                    .join(model["file"].as_str().unwrap())
                    .is_file();
                println!(
                    "{} {}",
                    if installed { "✓" } else { "·" },
                    model["name"].as_str().unwrap()
                );
            }
            if !missing.is_empty() {
                bail!("Missing desktop dependencies: {}", missing.join(", "));
            }
            Ok(())
        }
        None | Some("--hidden") => desktop(),
        Some(arg) => bail!("Unknown option {arg}; use --help"),
    }
}
#[cfg(feature = "desktop")]
fn desktop() -> Result<()> {
    if lilt::server::show_running()? {
        return Ok(());
    }
    ui::run()
}
#[cfg(not(feature = "desktop"))]
fn desktop() -> Result<()> {
    bail!("Build with the default desktop feature to open GPUI")
}
