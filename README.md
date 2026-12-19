# Lilt

Hold **Right Alt**, speak, then release the key. Lilt transcribes your
speech locally and pastes the text into the window where you started.
Double-tap the same key to dictate hands-free.

Lilt is a Rust and GPUI desktop app for **Linux on X11**. It uses
[whisper.cpp](https://github.com/ggml-org/whisper.cpp) or Parakeet for
speech recognition. You can dictate without an account or a language model.
Global shortcuts and automatic paste require X11.

## Build and run

Use a current stable Rust toolchain with Cargo and Rust 2024 support.
Install a C/C++ toolchain, `pkg-config`, and the development libraries for
X11/XCB, xkbcommon (including `libxkbcommon-x11`), Fontconfig, FreeType,
and Vulkan.

The desktop needs a Vulkan driver and these tools on your `PATH`.

| Purpose | Requirements |
| --- | --- |
| Audio capture | FFmpeg with PulseAudio input, `pactl`, and PulseAudio or PipeWire with `pipewire-pulse` |
| Saved recordings and tones | `ffplay` for playback, `paplay` for start and stop sounds |
| Global shortcuts and paste | `xinput`, `xdotool`, `xclip` |
| Speech recognition | `whisper-server` from whisper.cpp, or `parakeet-cli` for Parakeet |

```sh
git clone https://github.com/krisyotam/lilt.git
cd lilt
cargo build --release --locked
./lilt --check
./lilt
```

The launcher looks in `target/release/` first, then `target/debug/`.
If you use a custom Cargo target directory, run the binary from there.
`--check` lists tools and downloaded models. It always checks for
`whisper-server`, even if you plan to use Parakeet.

1. Open **Settings → Speech models** and download **Whisper Ultra Turbo V3**
   (the default, 1.6 GB) or **Whisper Standard** (488 MB).
2. Click **Use model** if the model isn't already selected. Leave
   **Microphone** blank to use the system default.
3. Open a text editor, hold **Right Alt**, and say a sentence. Release the
   key and wait for the text to appear. You can review it in **History**.

For local text cleanup, install [Ollama](https://ollama.com/). Lilt starts
Ollama if needed and pulls the configured model, `qwen3.5:4b` by default.
Choose **Disabled** under **Language model** to skip model-based cleanup.

## Shortcuts

| Default shortcut | Action |
| --- | --- |
| Hold Right Alt | Dictate until you release the key |
| Double-tap Right Alt | Record hands-free, then tap again to finish |
| Escape | Cancel the current voice recording |
| Ctrl+Alt+1 | Polish the selected text |
| Ctrl+Alt+2 | Turn the selection into a prompt |
| Ctrl+Alt+M | Start or stop Notetaker |
| Hold Left Shift alone for 200 ms | Speak an Assistant command |

Change either voice key in **Settings**. Closing the main window leaves
Lilt running. Choose **Quit lilt** in Settings or the tray menu to stop it.

Use **Dictionary** to correct recurring mistakes and **Snippets** to
expand a spoken phrase into saved text. **Transforms** rewrite the X11
primary selection with your chosen language model. Lilt restores the
previous clipboard text after pasting. Other clipboard formats may be lost.

**Notetaker** records both the microphone and system playback. Stop the
recording to generate a transcript and, if a language model is available,
meeting notes. **Scratchpad** holds your own notes.

## Assistant and privacy

**Assistant commands run without interactive approval.** The Left Shift
shortcut is enabled by default. Turn off **Settings → Assistant → Assistant
shortcut** if you only want dictation. Assistant uses an installed and
signed-in Claude, Codex, or Grok CLI. It can run commands and change files
with your permissions. The prompt includes the focused window and asks the
agent to read `~/.config/agents/AGENTS.md`.

Speech recognition runs locally. Choosing a hosted CLI for cleanup or
Assistant can send text and window context to that service.

While running, Lilt keeps the microphone open with a rolling 300 ms buffer.
It saves audio for playback and retries by default. Turn off **Save audio**
under **Settings → Privacy & data** to stop keeping recordings.

Lilt stores data in `~/.local/share/lilt/`. Set `LILT_DATA_DIR` to use a
different directory.

| Path | Contents |
| --- | --- |
| `db.json` | Settings, history, vocabulary, snippets, transforms, notes, meetings, and commands |
| `audio/` | Saved WAV recordings |
| `models/` | Speech and voice activity detection models |
| `commands.jsonl` | Assistant prompts and replies, retained even after clearing saved content |
| `lilt.log` | Controller errors |

While the desktop app runs, local programs can read meeting transcripts
and search notes through the MCP endpoint at `http://127.0.0.1:7865/mcp`.
It does not require authentication.

## Command line

After downloading a model, transcribe a file without opening the desktop
window. The JSON output includes the raw transcript in `raw` and the
processed text in `text`.

```sh
./lilt --transcribe recording.wav
LILT_LLM=none ./lilt --transcribe recording.wav
```

Use `./lilt --hidden` for a background launch. To try dictation without
pasting or adding to history, quit any running instance and start
`LILT_DRY=1 ./lilt`.

## Development

```sh
cargo test --locked --all-targets
cargo test --locked --no-default-features
```

The default `desktop` feature includes GPUI. For the command-line tools
alone, build with `cargo build --release --locked --no-default-features`.

## License

Lilt's original code is available under the [Zero-Clause BSD license](LICENSE)
(`0BSD`). You can use, modify, and redistribute it for any purpose, including
commercial use, without attribution.

[Third-party notices](LICENSES/NOTICE.md) cover the adapted GPUI input code
under [Apache 2.0](LICENSES/Apache-2.0.txt) and the bundled
[Figtree](fonts/OFL-Figtree.txt) and [EB Garamond](fonts/OFL-EBGaramond.txt)
fonts under the SIL Open Font License.
