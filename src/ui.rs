//! The native desktop hub. All persistent changes go through the controller.
use crate::input::{self, TextInput};
use anyhow::Result;
use gpui::{
    AnyElement, App, Application, Bounds, Context, Entity, FontWeight, PathPromptOptions,
    SharedString, TitlebarOptions, Window, WindowAppearance, WindowBackgroundAppearance,
    WindowBounds, WindowHandle, WindowKind, WindowOptions, div, prelude::*, px, rgb, size,
};
use lilt::runtime::{Action, Backend};
use serde_json::{Value, json};
use std::{borrow::Cow, time::Duration};

const NAV: &[(&str, &str, &str)] = &[
    ("home", "⌂", "Home"),
    ("history", "◷", "History"),
    ("insights", "▥", "Insights"),
    ("dictionary", "Aa", "Dictionary"),
    ("snippets", "▤", "Snippets"),
    ("style", "✦", "Style"),
    ("transforms", "↗", "Transforms"),
    ("notes", "▧", "Scratchpad"),
    ("meetings", "◉", "Notetaker"),
    ("assistant", "✳", "Assistant"),
    ("settings", "⚙", "Settings"),
];

#[derive(Clone, Copy)]
struct Colors {
    bg: u32,
    panel: u32,
    line: u32,
    text: u32,
    muted: u32,
    card: u32,
}
impl Colors {
    fn from(data: &Value, system_dark: bool) -> Self {
        if data["settings"]["theme"] == "dark"
            || (data["settings"]["theme"] == "system" && system_dark)
        {
            Self {
                bg: 0x1d1d1d,
                panel: 0x181818,
                line: 0x333333,
                text: 0xe5e3e1,
                muted: 0x92908e,
                card: 0x252525,
            }
        } else {
            Self {
                bg: 0xf3f1ed,
                panel: 0xfbfbf8,
                line: 0xeae5de,
                text: 0x1a1a19,
                muted: 0x656562,
                card: 0xf3f1ed,
            }
        }
    }
}
#[derive(Clone)]
enum Intent {
    Page(String),
    Dispatch(Action),
    Edit(String, Value),
    SaveRecord,
    CloseEditor,
    Setting(String, Value),
    EditSetting(String),
    SaveSetting,
    Advanced,
    SaveAdvanced,
    RunAssistant,
    Transform(String),
    ApplySearch,
    ClearSearch,
    ConfirmDelete,
    Import(String),
    DeleteRecord,
    CancelDeleteRecord,
    Quit,
}
struct Field {
    key: String,
    label: String,
    input: Entity<TextInput>,
}
struct Editor {
    collection: String,
    original: Value,
    fields: Vec<Field>,
}
struct Hub {
    backend: Backend,
    data: Value,
    page: String,
    query: String,
    search: Entity<TextInput>,
    command: Entity<TextInput>,
    transform_input: Entity<TextInput>,
    editor: Option<Editor>,
    setting: Option<(String, Entity<TextInput>)>,
    advanced: Option<Entity<TextInput>>,
    notice: String,
    confirm_delete: bool,
    pending_delete: Option<(String, String)>,
    show_hub: u64,
    system_dark: bool,
}

fn text(value: &Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_default()
}
fn when(ts: &Value) -> String {
    ts.as_u64()
        .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64))
        .map(|date| {
            date.with_timezone(&chrono::Local)
                .format("%b %-d, %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}
fn duration(ms: u64) -> String {
    format!("{}:{:02}", ms / 60000, (ms / 1000) % 60)
}
fn short(s: &str, length: usize) -> String {
    let mut chars = s.chars();
    let out: String = chars.by_ref().take(length).collect();
    if chars.next().is_some() {
        format!("{out}…")
    } else {
        out
    }
}
fn column() -> gpui::Div {
    div().flex().flex_col().gap_3()
}
fn row() -> gpui::Div {
    div().flex().items_center().gap_3()
}

/// Read the legacy text import formats before dispatching any mutations, so a
/// failed file read leaves the existing collection untouched.
fn read_imports(collection: &str, paths: Vec<std::path::PathBuf>) -> Result<Vec<Value>> {
    let separators = regex::Regex::new(r"\t|\s*->\s*|\s*→\s*|,")?;
    let mut records = Vec::new();
    for path in paths {
        let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
        let allowed = if collection == "notes" {
            ["txt", "md"].contains(&extension)
        } else {
            ["txt", "csv", "tsv"].contains(&extension)
        };
        anyhow::ensure!(allowed, "Unsupported file type: {}", path.display());
        let body = std::fs::read_to_string(&path)
            .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
        if collection == "notes" {
            let title = path
                .file_stem()
                .and_then(|name| name.to_str())
                .unwrap_or("Untitled");
            let now = lilt::store::now_ms();
            records.push(json!({ "title": title, "body": body, "ts": now, "updated": now }));
            continue;
        }
        for line in body.lines() {
            let mut parts = separators.split(line);
            let first = parts.next().unwrap_or("").trim();
            let rest = parts.collect::<Vec<_>>().join(", ").trim().to_owned();
            if first.is_empty() {
                continue;
            }
            if collection == "dictionary" {
                records.push(if rest.is_empty() {
                    json!({ "word": first })
                } else {
                    json!({ "word": first, "to": rest })
                });
            } else if !rest.is_empty() {
                records.push(json!({ "trigger": first, "text": rest }));
            }
        }
    }
    Ok(records)
}

impl Hub {
    fn new(backend: Backend, cx: &mut Context<Self>) -> Self {
        let data = backend.snapshot();
        let search = cx.new(|cx| TextInput::new("Search…", cx));
        let command = cx.new(|cx| TextInput::new("e.g. open my notes folder", cx).multiline(true));
        let transform_input =
            cx.new(|cx| TextInput::new("Paste or type text to transform…", cx).multiline(true));
        // Weak entity ownership makes this task stop when the window goes away.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                if this
                    .update(cx, |this, cx| {
                        if let Some(next) = this.backend.snapshot_if_changed(
                            this.data["runtime"]["revision"].as_u64().unwrap_or(0),
                        ) {
                            this.data = next;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            backend,
            data,
            page: "home".into(),
            query: String::new(),
            search,
            command,
            transform_input,
            editor: None,
            setting: None,
            advanced: None,
            notice: String::new(),
            confirm_delete: false,
            pending_delete: None,
            show_hub: 0,
            system_dark: false,
        }
    }
    fn colors(&self) -> Colors {
        Colors::from(&self.data, self.system_dark)
    }
    fn records(&self, collection: &str) -> Vec<Value> {
        self.data[collection]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|v| {
                self.query.is_empty()
                    || v.to_string()
                        .to_lowercase()
                        .contains(&self.query.to_lowercase())
            })
            .collect()
    }
    fn setting_value(&self, path: &str) -> Value {
        let mut value = &self.data["settings"];
        for key in path.split('.') {
            value = &value[key];
        }
        value.clone()
    }
    fn start_edit(&mut self, collection: String, original: Value, cx: &mut Context<Self>) {
        let specs: &[(&str, &str, bool)] = match collection.as_str() {
            "dictionary" => &[
                ("word", "Spoken word or phrase", false),
                ("to", "Replace with", false),
            ],
            "snippets" => &[
                ("trigger", "Spoken trigger", false),
                ("text", "Expanded text", true),
            ],
            "transforms" => &[
                ("name", "Name", false),
                ("desc", "Description", false),
                ("key", "Shortcut number (Ctrl + Alt + number)", false),
                ("prompt", "Instructions for the local language model", true),
            ],
            "notes" => &[("title", "Title", false), ("body", "Note", true)],
            "meetings" => &[
                ("title", "Meeting title", false),
                ("summary", "Summary", true),
                ("transcript", "Transcript", true),
            ],
            "history" => &[("text", "Dictation", true)],
            _ => &[("text", "Text", true)],
        };
        let fields = specs
            .iter()
            .map(|(key, label, multiline)| {
                let initial = text(&original[*key]);
                let input = cx.new(|cx| {
                    let mut field = TextInput::new(label, cx).multiline(*multiline);
                    field.set_value(&initial, cx);
                    field
                });
                Field {
                    key: (*key).into(),
                    label: (*label).into(),
                    input,
                }
            })
            .collect();
        self.editor = Some(Editor {
            collection,
            original,
            fields,
        });
        self.notice.clear();
    }
    fn perform(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        match intent {
            Intent::Quit => cx.quit(),
            Intent::Page(page) => {
                self.page = page;
                self.query.clear();
                self.editor = None;
                self.setting = None;
                self.advanced = None;
                self.notice.clear();
                self.confirm_delete = false;
                self.pending_delete = None;
                self.search.update(cx, |input, cx| input.set_value("", cx));
            }
            Intent::Dispatch(Action::Remove(collection, id))
                if collection == "notes" || collection == "meetings" =>
            {
                self.pending_delete = Some((collection, id));
            }
            Intent::Dispatch(action) => self.backend.dispatch(action),
            Intent::DeleteRecord => {
                if let Some((collection, id)) = self.pending_delete.take() {
                    self.backend.dispatch(Action::Remove(collection, id));
                    self.notice = "Deleted.".into();
                }
            }
            Intent::CancelDeleteRecord => self.pending_delete = None,
            Intent::Import(collection) => {
                let picker = cx.prompt_for_paths(PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: true,
                    prompt: Some("Import".into()),
                });
                cx.spawn(async move |this, cx| {
                    let result = match picker.await {
                        Ok(Ok(Some(paths))) => {
                            let import_collection = collection.clone();
                            cx.background_executor()
                                .spawn(async move { read_imports(&import_collection, paths) })
                                .await
                        }
                        Ok(Ok(None)) => return,
                        Ok(Err(error)) => Err(error),
                        Err(error) => Err(anyhow::anyhow!(error)),
                    };
                    let _ = this.update(cx, |this, cx| {
                        match result {
                            Ok(records) => {
                                let count = records.len();
                                for record in records {
                                    this.backend
                                        .dispatch(Action::Upsert(collection.clone(), record));
                                }
                                this.notice = format!(
                                    "Imported {count} {}.",
                                    match collection.as_str() {
                                        "dictionary" => "words",
                                        "snippets" => "snippets",
                                        _ => "notes",
                                    }
                                );
                            }
                            Err(error) => this.notice = format!("Import failed: {error}"),
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            Intent::Setting(path, value) => self.backend.dispatch(Action::Set(path, value)),
            Intent::Edit(collection, item) => self.start_edit(collection, item, cx),
            Intent::CloseEditor => {
                self.editor = None;
                self.setting = None;
                self.advanced = None;
                self.notice.clear();
            }
            Intent::SaveRecord => {
                if let Some(editor) = &self.editor {
                    let mut item = editor.original.clone();
                    if !item.is_object() {
                        item = json!({});
                    }
                    for field in &editor.fields {
                        item[&field.key] = json!(field.input.read(cx).value());
                    }
                    let primary = editor
                        .fields
                        .first()
                        .map(|f| f.input.read(cx).value())
                        .unwrap_or_default();
                    if editor.collection != "notes" && primary.trim().is_empty() {
                        self.notice = "Please fill in the first field before saving.".into();
                    } else {
                        if editor.collection == "notes" {
                            item["updated"] = json!(lilt::store::now_ms());
                        }
                        if editor.collection == "history" {
                            item["edited"] = json!(true);
                            item["words"] = json!(text(&item["text"]).split_whitespace().count());
                        }
                        self.backend
                            .dispatch(Action::Upsert(editor.collection.clone(), item));
                        self.editor = None;
                        self.notice = "Saved.".into();
                    }
                }
            }
            Intent::EditSetting(path) => {
                let current = self.setting_value(&path);
                let value = if current.is_string() {
                    text(&current)
                } else {
                    current.to_string()
                };
                let input = cx.new(|cx| {
                    let mut input =
                        TextInput::new("Value", cx).multiline(path == "assistant.systemPrompt");
                    input.set_value(&value, cx);
                    input
                });
                self.setting = Some((path, input));
                self.notice.clear();
            }
            Intent::SaveSetting => {
                if let Some((path, input)) = &self.setting {
                    let input = input.read(cx).value();
                    let old = self.setting_value(path);
                    let value = if old.is_string() {
                        Ok(json!(input))
                    } else {
                        serde_json::from_str::<Value>(&input)
                    };
                    match value {
                        Ok(value) => {
                            self.backend.dispatch(Action::Set(path.clone(), value));
                            self.setting = None;
                            self.notice = "Setting saved.".into();
                        }
                        Err(e) => self.notice = format!("Enter a valid value: {e}"),
                    }
                }
            }
            Intent::Advanced => {
                let value =
                    serde_json::to_string_pretty(&self.data["settings"]).unwrap_or_default();
                self.advanced = Some(cx.new(|cx| {
                    let mut input = TextInput::new("Settings JSON", cx).multiline(true);
                    input.set_value(&value, cx);
                    input
                }));
            }
            Intent::SaveAdvanced => {
                if let Some(input) = &self.advanced {
                    match serde_json::from_str::<Value>(&input.read(cx).value()) {
                        Ok(Value::Object(settings)) => {
                            for (key, value) in settings {
                                self.backend.dispatch(Action::Set(key, value));
                            }
                            self.advanced = None;
                            self.notice = "Settings saved.".into();
                        }
                        Ok(_) => self.notice = "Settings must be a JSON object.".into(),
                        Err(e) => self.notice = format!("Settings JSON: {e}"),
                    }
                }
            }
            Intent::RunAssistant => {
                let prompt = self.command.read(cx).value();
                if !prompt.trim().is_empty() {
                    self.backend.dispatch(Action::Assistant(prompt));
                    self.command.update(cx, |input, cx| input.set_value("", cx));
                }
            }
            Intent::Transform(id) => {
                let text = self.transform_input.read(cx).value();
                if !text.trim().is_empty() {
                    self.backend.dispatch(Action::Transform(id, text));
                } else {
                    self.notice = "Enter text above, then choose a transform.".into();
                }
            }
            Intent::ApplySearch => self.query = self.search.read(cx).value(),
            Intent::ClearSearch => {
                self.query.clear();
                self.search.update(cx, |input, cx| input.set_value("", cx));
            }
            Intent::ConfirmDelete => {
                if self.confirm_delete {
                    self.backend.dispatch(Action::DeleteData);
                    self.confirm_delete = false;
                    self.notice = "History, notes, meetings and command records cleared.".into();
                } else {
                    self.confirm_delete = true;
                }
            }
        }
        let _ = window;
        cx.notify();
    }
    fn button(
        &self,
        id: impl ToString,
        label: impl Into<SharedString>,
        intent: Intent,
        primary: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = self.colors();
        div()
            .id(SharedString::from(id.to_string()))
            .px_3()
            .py_2()
            .rounded_lg()
            .cursor_pointer()
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .bg(rgb(if primary { 0xfc9e40 } else { colors.card }))
            .text_color(rgb(if primary { 0x181818 } else { colors.text }))
            .border_1()
            .border_color(rgb(if primary { 0xfc9e40 } else { colors.line }))
            .hover(|s| s.opacity(0.8))
            .child(label.into())
            .on_click(
                cx.listener(move |this, _, window, cx| this.perform(intent.clone(), window, cx)),
            )
            .into_any_element()
    }
    fn action(
        &self,
        id: impl ToString,
        label: impl Into<SharedString>,
        action: Action,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.button(id, label, Intent::Dispatch(action), false, cx)
    }
    fn heading(
        &self,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> AnyElement {
        column()
            .gap_2()
            .mb_3()
            .child(
                div()
                    .text_size(px(27.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.into()),
            )
            .child(
                div()
                    .text_color(rgb(self.colors().muted))
                    .child(description.into()),
            )
            .into_any_element()
    }
    fn card(&self) -> gpui::Div {
        column()
            .p_5()
            .rounded_xl()
            .border_1()
            .border_color(rgb(self.colors().line))
            .bg(rgb(self.colors().panel))
    }
    fn subtitle(&self, title: impl Into<SharedString>) -> AnyElement {
        div()
            .text_size(px(25.))
            .font_family("EB Garamond")
            .child(title.into())
            .into_any_element()
    }
    fn empty(&self, title: &str, body: &str) -> AnyElement {
        self.card()
            .py_8()
            .items_center()
            .child(
                div()
                    .text_size(px(21.))
                    .font_family("EB Garamond")
                    .child(title.to_owned()),
            )
            .child(
                div()
                    .text_color(rgb(self.colors().muted))
                    .child(body.to_owned()),
            )
            .into_any_element()
    }
    fn search_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        row()
            .mb_3()
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .child(self.button("search-apply", "Search", Intent::ApplySearch, false, cx))
            .child(self.button("search-clear", "Clear", Intent::ClearSearch, false, cx))
            .into_any_element()
    }
    fn setting_row(
        &self,
        label: &str,
        description: &str,
        path: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let value = self.setting_value(path);
        let control = if let Some(enabled) = value.as_bool() {
            self.button(
                format!("set-{path}"),
                if enabled { "On  ●" } else { "Off  ○" },
                Intent::Setting(path.into(), json!(!enabled)),
                enabled,
                cx,
            )
        } else {
            let display = if value.is_string() {
                text(&value)
            } else {
                value.to_string()
            };
            self.button(
                format!("edit-{path}"),
                if display.is_empty() {
                    "Set…".into()
                } else {
                    short(&display, 38)
                },
                Intent::EditSetting(path.into()),
                false,
                cx,
            )
        };
        row()
            .justify_between()
            .py_3()
            .border_b_1()
            .border_color(rgb(self.colors().line))
            .child(
                column()
                    .flex_1()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(label.to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(rgb(self.colors().muted))
                            .child(description.to_owned()),
                    ),
            )
            .child(control)
            .into_any_element()
    }
    fn choices(&self, path: &str, values: &[(&str, &str)], cx: &mut Context<Self>) -> AnyElement {
        let current = self.setting_value(path);
        row()
            .flex_wrap()
            .children(values.iter().map(|(value, label)| {
                self.button(
                    format!("choice-{path}-{value}"),
                    (*label).to_owned(),
                    Intent::Setting(path.into(), json!(value)),
                    current == *value,
                    cx,
                )
            }))
            .into_any_element()
    }
    fn editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut panel = self.card().bg(rgb(self.colors().card));
        if let Some(editor) = &self.editor {
            panel = panel.child(
                row()
                    .justify_between()
                    .child(self.subtitle(if editor.original["id"].is_string() {
                        "Edit entry"
                    } else {
                        "New entry"
                    }))
                    .child(self.button("close-editor", "Cancel", Intent::CloseEditor, false, cx)),
            );
            for field in &editor.fields {
                panel = panel.child(
                    column()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(13.))
                                .text_color(rgb(self.colors().muted))
                                .child(field.label.clone()),
                        )
                        .child(field.input.clone()),
                );
            }
            panel = panel.child(row().justify_end().child(self.button(
                "save-record",
                "Save",
                Intent::SaveRecord,
                true,
                cx,
            )));
        }
        if let Some((path, input)) = &self.setting {
            panel = panel
                .child(self.subtitle(format!("Edit {path}")))
                .child(input.clone())
                .child(
                    row()
                        .justify_end()
                        .child(self.button(
                            "cancel-setting",
                            "Cancel",
                            Intent::CloseEditor,
                            false,
                            cx,
                        ))
                        .child(self.button(
                            "save-setting",
                            "Save setting",
                            Intent::SaveSetting,
                            true,
                            cx,
                        )),
                );
        }
        if let Some(input) = &self.advanced {
            panel = panel
                .child(self.subtitle("All settings"))
                .child(
                    div()
                        .text_color(rgb(self.colors().muted))
                        .child("Edit the complete settings object. Existing keys are preserved."),
                )
                .child(input.clone())
                .child(
                    row()
                        .justify_end()
                        .child(self.button("cancel-json", "Cancel", Intent::CloseEditor, false, cx))
                        .child(self.button(
                            "save-json",
                            "Save settings",
                            Intent::SaveAdvanced,
                            true,
                            cx,
                        )),
                );
        }
        panel.into_any_element()
    }
    fn home(&self, cx: &mut Context<Self>) -> AnyElement {
        let name = text(&self.data["settings"]["firstName"]);
        let greeting = if name.is_empty() {
            "Welcome to lilt".into()
        } else {
            format!("Hey, {name}.")
        };
        let recording = self.data["runtime"]["recording"] != false
            && !self.data["runtime"]["recording"].is_null();
        let history = self.data["history"].as_array().cloned().unwrap_or_default();
        let words: u64 = history
            .iter()
            .filter(|r| r["dismissed"] != true)
            .map(|r| r["words"].as_u64().unwrap_or(0))
            .sum();
        let minutes: u64 = history
            .iter()
            .map(|r| r["ms"].as_u64().unwrap_or(0))
            .sum::<u64>()
            / 60000;
        let mut page = column()
            .gap_5()
            .child(self.heading(greeting, "Your voice, a little more you."))
            .child(
                self.card()
                    .bg(rgb(0xfc9e40))
                    .text_color(rgb(0x181818))
                    .p_6()
                    .child(
                        div()
                            .text_size(px(38.))
                            .font_family("EB Garamond")
                            .child("Less typing. More thinking."),
                    )
                    .child(div().text_size(px(15.)).child(format!(
                        "Hold {} to dictate in any app. Double tap for hands-free dictation.",
                        text(&self.data["runtime"]["hotkeyLabel"])
                    )))
                    .child(
                        row()
                            .mt_2()
                            .child(self.button(
                                "record-home",
                                if recording {
                                    "Stop dictation"
                                } else {
                                    "Start dictation"
                                },
                                Intent::Dispatch(Action::ToggleRecording),
                                false,
                                cx,
                            ))
                            .child(self.button(
                                "home-assistant",
                                "Ask your assistant",
                                Intent::Page("assistant".into()),
                                false,
                                cx,
                            )),
                    ),
            )
            .child(
                row().items_start().children(
                    [
                        (words.to_string(), "WORDS DICTATED"),
                        (minutes.to_string(), "MINUTES SPOKEN"),
                        (format!("{} min", words / 40), "TYPING TIME SAVED"),
                    ]
                    .into_iter()
                    .map(|(value, label)| {
                        self.card()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(px(31.))
                                    .font_family("EB Garamond")
                                    .child(value),
                            )
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(label),
                            )
                    }),
                ),
            )
            .child(
                row()
                    .justify_between()
                    .child(self.subtitle("Recent dictations"))
                    .child(self.button(
                        "view-history",
                        "View all",
                        Intent::Page("history".into()),
                        false,
                        cx,
                    )),
            );
        let recent: Vec<_> = history
            .into_iter()
            .filter(|r| r["dismissed"] != true)
            .take(8)
            .collect();
        if recent.is_empty() {
            page =
                page.child(self.empty("Ready when you are", "Your dictations will appear here."));
        }
        for record in recent {
            page = page.child(self.history_record(&record, cx));
        }
        page.into_any_element()
    }
    fn history_record(&self, record: &Value, cx: &mut Context<Self>) -> AnyElement {
        let id = text(&record["id"]);
        let value = text(&record["text"]);
        let mut actions = row()
            .flex_wrap()
            .gap_2()
            .child(self.action(
                format!("copy-{id}"),
                "Copy",
                Action::Copy(value.clone()),
                cx,
            ))
            .child(self.button(
                format!("edit-h-{id}"),
                "Edit",
                Intent::Edit("history".into(), record.clone()),
                false,
                cx,
            ))
            .child(self.action(
                format!("flag-{id}"),
                if record["flagged"] == true {
                    "Unflag"
                } else {
                    "Flag"
                },
                Action::History(id.clone(), "flag".into()),
                cx,
            ));
        if record["audio"].is_string() {
            actions = actions
                .child(self.action(format!("play-{id}"), "Play", Action::Play(id.clone()), cx))
                .child(self.action(
                    format!("retry-{id}"),
                    "Retry",
                    Action::History(id.clone(), "retry".into()),
                    cx,
                ));
        }
        if record["edited"] == true {
            actions = actions.child(self.action(
                format!("undo-{id}"),
                "Undo AI edit",
                Action::History(id.clone(), "undo".into()),
                cx,
            ));
        }
        actions = actions
            .child(self.action(
                format!("dismiss-{id}"),
                if record["dismissed"] == true {
                    "Recover"
                } else {
                    "Dismiss"
                },
                Action::History(
                    id.clone(),
                    if record["dismissed"] == true {
                        "recover".into()
                    } else {
                        "dismiss".into()
                    },
                ),
                cx,
            ))
            .child(self.action(
                format!("delete-h-{id}"),
                "Delete",
                Action::History(id, "delete".into()),
                cx,
            ));
        self.card()
            .gap_3()
            .child(
                row()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(self.colors().muted))
                            .child(format!(
                                "{}  ·  {}",
                                when(&record["ts"]),
                                text(&record["app"])
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(self.colors().muted))
                            .child(format!(
                                "{} words  ·  {}{}",
                                record["words"].as_u64().unwrap_or(0),
                                duration(record["ms"].as_u64().unwrap_or(0)),
                                if record["flagged"] == true {
                                    "  ⚑"
                                } else {
                                    ""
                                }
                            )),
                    ),
            )
            .child(value)
            .child(actions)
            .into_any_element()
    }
    fn history(&self, cx: &mut Context<Self>) -> AnyElement {
        let records = self.records("history");
        let mut page = column()
            .gap_4()
            .child(self.heading(
                "History",
                "Every dictation, with your original words preserved.",
            ))
            .child(self.search_bar(cx));
        if records.is_empty() {
            page = page.child(self.empty(
                "No dictations found",
                "Try another search or start speaking.",
            ));
        }
        for record in records.iter().take(500) {
            page = page.child(self.history_record(record, cx));
        }
        page.into_any_element()
    }
    fn collection(&self, collection: &str, cx: &mut Context<Self>) -> AnyElement {
        let (title, description, label) = match collection {
            "dictionary" => (
                "Dictionary",
                "Teach lilt your names, vocabulary, and preferred spellings.",
                "Add word",
            ),
            "snippets" => (
                "Snippets",
                "Say a short phrase to insert your frequently used text.",
                "Add snippet",
            ),
            "notes" => (
                "Scratchpad",
                "A quiet place for thoughts, drafts, and things to remember.",
                "New note",
            ),
            _ => ("Entries", "", "Add entry"),
        };
        let mut page = column()
            .gap_4()
            .child(
                row()
                    .justify_between()
                    .items_start()
                    .child(self.heading(title, description))
                    .child(
                        row()
                            .child(self.button(
                                "import-entries",
                                "Import…",
                                Intent::Import(collection.into()),
                                false,
                                cx,
                            ))
                            .child(self.button(
                                "new-entry",
                                label,
                                Intent::Edit(collection.into(), json!({})),
                                true,
                                cx,
                            )),
                    ),
            )
            .child(self.search_bar(cx));
        let records = self.records(collection);
        if records.is_empty() {
            page =
                page.child(self.empty("Nothing here yet", "Add your first entry to get started."));
        }
        for record in records {
            let id = text(&record["id"]);
            let (title, body) = match collection {
                "dictionary" => (text(&record["word"]), format!("→  {}", text(&record["to"]))),
                "snippets" => (text(&record["trigger"]), text(&record["text"])),
                _ => (text(&record["title"]), text(&record["body"])),
            };
            page = page.child(
                self.card()
                    .child(
                        row()
                            .justify_between()
                            .child(div().font_weight(FontWeight::MEDIUM).child(
                                if title.is_empty() {
                                    "Untitled".into()
                                } else {
                                    title
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(when(&record["ts"])),
                            ),
                    )
                    .child(
                        div()
                            .text_color(rgb(self.colors().muted))
                            .child(short(&body, 600)),
                    )
                    .child(
                        row()
                            .child(self.button(
                                format!("edit-{collection}-{id}"),
                                "Edit",
                                Intent::Edit(collection.into(), record.clone()),
                                false,
                                cx,
                            ))
                            .child(self.action(
                                format!("copy-{collection}-{id}"),
                                "Copy",
                                Action::Copy(body),
                                cx,
                            ))
                            .child(self.action(
                                format!("remove-{collection}-{id}"),
                                "Delete",
                                Action::Remove(collection.into(), id),
                                cx,
                            )),
                    ),
            );
        }
        page.into_any_element()
    }
    fn styles(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page=column().gap_5().child(self.heading("Style","Make lilt sound like you, wherever you write."))
            .child(self.card().bg(rgb(0xefe4fb)).text_color(rgb(0x4a2770))
                .child(div().font_family("EB Garamond").text_size(px(34.)).child("Your words. Your voice."))
                .child("Choose how your dictation is punctuated and polished for each kind of app."));
        for (key, label) in [
            ("personal", "Personal messages"),
            ("work", "Work messages"),
            ("email", "Email"),
            ("other", "Other apps"),
        ] {
            page = page.child(self.card().child(self.subtitle(label)).child(self.choices(
                &format!("styles.{key}"),
                &[
                    ("formal", "Formal.  ·  Caps + punctuation"),
                    ("casual", "Casual  ·  Less punctuation"),
                    ("veryCasual", "very casual  ·  No caps"),
                ],
                cx,
            )));
        }
        page = page.child(
            self.card()
                .child(self.subtitle("Auto cleanup"))
                .child(
                    div()
                        .text_color(rgb(self.colors().muted))
                        .child("Remove filler words and fix grammar before applying your style."),
                )
                .child(self.choices(
                    "cleanup",
                    &[("none", "None"), ("light", "Light"), ("medium", "Medium")],
                    cx,
                )),
        );
        page.into_any_element()
    }
    fn transforms(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page = column()
            .gap_4()
            .child(
                row()
                    .justify_between()
                    .items_start()
                    .child(self.heading(
                        "Transforms",
                        "Rewrite selected text with your local language model.",
                    ))
                    .child(self.button(
                        "new-transform",
                        "New transform",
                        Intent::Edit("transforms".into(), json!({})),
                        true,
                        cx,
                    )),
            )
            .child(self.setting_row(
                "Enable transforms",
                "Use Ctrl + Alt + a transform’s number in any app.",
                "transformsOptIn",
                cx,
            ))
            .child(self.setting_row(
                "Auto apply",
                "Apply a transform automatically after each dictation.",
                "autoTransform.enabled",
                cx,
            ))
            .child(self.setting_row(
                "Auto apply transform",
                "Use a transform’s ID from the cards below.",
                "autoTransform.id",
                cx,
            ))
            .child(
                self.card()
                    .child(self.subtitle("Try a transform"))
                    .child(self.transform_input.clone())
                    .child(div().text_color(rgb(self.colors().muted)).child(
                        "Choose “Run on text” below. The result is also copied to your clipboard.",
                    )),
            );
        let result = text(&self.data["runtime"]["transformResult"]);
        if !result.is_empty() {
            page = page.child(
                self.card()
                    .child(self.subtitle("Result"))
                    .child(result.clone())
                    .child(self.action("copy-result", "Copy result", Action::Copy(result), cx)),
            );
        }
        for record in self.records("transforms") {
            let id = text(&record["id"]);
            page = page.child(
                self.card()
                    .child(
                        row()
                            .justify_between()
                            .child(self.subtitle(text(&record["name"])))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .child(format!("Ctrl + Alt + {}", text(&record["key"]))),
                            ),
                    )
                    .child(
                        div()
                            .text_color(rgb(self.colors().muted))
                            .child(text(&record["desc"])),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(rgb(self.colors().muted))
                            .child(format!("ID: {id}")),
                    )
                    .child(text(&record["prompt"]))
                    .child(
                        row()
                            .flex_wrap()
                            .child(self.button(
                                format!("run-transform-{id}"),
                                "Run on text",
                                Intent::Transform(id.clone()),
                                true,
                                cx,
                            ))
                            .child(self.action(
                                format!("selection-{id}"),
                                "Transform selection",
                                Action::TransformSelection(id.clone()),
                                cx,
                            ))
                            .child(self.button(
                                format!("edit-transform-{id}"),
                                "Edit",
                                Intent::Edit("transforms".into(), record),
                                false,
                                cx,
                            ))
                            .child(self.action(
                                format!("delete-transform-{id}"),
                                "Delete",
                                Action::Remove("transforms".into(), id),
                                cx,
                            )),
                    ),
            );
        }
        page.into_any_element()
    }
    fn meetings(&self, cx: &mut Context<Self>) -> AnyElement {
        let active = self.data["runtime"]["notetaker"].is_object();
        let mut page=column().gap_4().child(self.heading("Notetaker","Be present. Let lilt take the notes."))
            .child(self.card().bg(rgb(if active{0xefe4fb}else{self.colors().card}))
                .child(self.subtitle(if active{"● Meeting recording is live"}else{"Capture your next conversation"}))
                .child(div().text_color(rgb(self.colors().muted)).child("Records your microphone and system audio. A transcript and summary are generated locally when you stop."))
                .child(row().child(self.button("meeting-toggle",if active{"Stop and summarize"}else{"Start meeting"},Intent::Dispatch(Action::ToggleNotetaker),true,cx))
                    .child(self.button("meeting-settings","Recording settings",Intent::Page("settings".into()),false,cx))))
            .child(self.search_bar(cx));
        let records = self.records("meetings");
        if records.is_empty() {
            page = page.child(self.empty(
                "Your meetings will appear here",
                "Start a recording to capture a transcript and summary.",
            ));
        }
        for record in records {
            let id = text(&record["id"]);
            let summary = text(&record["summary"]);
            let transcript = text(&record["transcript"]);
            let mut controls = row()
                .flex_wrap()
                .child(self.button(
                    format!("edit-meeting-{id}"),
                    "Edit notes",
                    Intent::Edit("meetings".into(), record.clone()),
                    false,
                    cx,
                ))
                .child(self.action(
                    format!("copy-meeting-{id}"),
                    "Copy summary",
                    Action::Copy(summary.clone()),
                    cx,
                ))
                .child(self.action(
                    format!("copy-transcript-{id}"),
                    "Copy transcript",
                    Action::Copy(transcript.clone()),
                    cx,
                ));
            if record["audio"].is_string() {
                controls = controls.child(self.action(
                    format!("play-meeting-{id}"),
                    "Play audio",
                    Action::Play(id.clone()),
                    cx,
                ));
            }
            controls = controls.child(self.action(
                format!("delete-meeting-{id}"),
                "Delete",
                Action::Remove("meetings".into(), id),
                cx,
            ));
            page = page.child(
                self.card()
                    .child(
                        row()
                            .justify_between()
                            .child(self.subtitle(text(&record["title"])))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(format!(
                                        "{}  ·  {}",
                                        when(&record["ts"]),
                                        duration(record["ms"].as_u64().unwrap_or(0))
                                    )),
                            ),
                    )
                    .child(summary)
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("TRANSCRIPT"),
                    )
                    .child(div().text_color(rgb(self.colors().muted)).child(transcript))
                    .child(controls),
            );
        }
        page.into_any_element()
    }
    fn assistant(&self, cx: &mut Context<Self>) -> AnyElement {
        let active = self.data["runtime"]["assistant"] == "running";
        let hotkey = text(&self.data["settings"]["assistant"]["hotkey"]["label"]);
        let mut page = column()
            .gap_4()
            .child(self.heading(
                "Assistant",
                "Say what you need. Your agent takes it from there.",
            ))
            .child(
                self.card()
                    .child(
                        row()
                            .justify_between()
                            .child(self.subtitle("Command"))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(format!(
                                        "{}  ·  {}",
                                        text(&self.data["settings"]["assistant"]["model"]),
                                        if active { "Running…" } else { "Ready" }
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_color(rgb(self.colors().muted))
                            .child(format!("Hold {hotkey} and speak, or type a command below.")),
                    )
                    .child(self.command.clone())
                    .child(
                        row()
                            .justify_end()
                            .child(self.action("stop-assistant", "Stop", Action::StopAssistant, cx))
                            .child(self.button(
                                "run-assistant",
                                "Run command",
                                Intent::RunAssistant,
                                true,
                                cx,
                            )),
                    ),
            )
            .child(self.setting_row(
                "System prompt",
                "Added to each command after ~/.config/agents/AGENTS.md.",
                "assistant.systemPrompt",
                cx,
            ))
            .child(self.search_bar(cx));
        let records = self.records("commands");
        if records.is_empty() {
            page = page.child(self.empty(
                "No commands yet",
                "Your assistant’s replies will appear here.",
            ));
        }
        for record in records.iter().take(300) {
            let id = text(&record["id"]);
            let reply = text(&record["reply"]);
            let prompt = text(&record["text"]);
            page = page.child(
                self.card()
                    .child(
                        row()
                            .justify_between()
                            .child(div().font_weight(FontWeight::MEDIUM).child(prompt.clone()))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(when(&record["ts"])),
                            ),
                    )
                    .child(
                        div()
                            .text_color(rgb(if record["ok"] == false {
                                0xe5484d
                            } else {
                                self.colors().muted
                            }))
                            .child(if reply.is_empty() {
                                "No reply recorded.".into()
                            } else {
                                reply.clone()
                            }),
                    )
                    .child(
                        row()
                            .flex_wrap()
                            .child(self.action(
                                format!("copy-command-{id}"),
                                "Copy reply",
                                Action::Copy(reply),
                                cx,
                            ))
                            .child(self.action(
                                format!("copy-prompt-{id}"),
                                "Copy prompt",
                                Action::Copy(text(&record["prompt"])),
                                cx,
                            ))
                            .child(self.action(
                                format!("rerun-command-{id}"),
                                "Run again",
                                Action::Assistant(prompt),
                                cx,
                            ))
                            .child(self.action(
                                format!("delete-command-{id}"),
                                "Delete",
                                Action::Remove("commands".into(), id),
                                cx,
                            )),
                    ),
            );
        }
        page.into_any_element()
    }
    fn insights(&self, cx: &mut Context<Self>) -> AnyElement {
        let records: Vec<_> = self
            .records("history")
            .into_iter()
            .filter(|r| r["dismissed"] != true)
            .collect();
        let words = records
            .iter()
            .map(|r| r["words"].as_u64().unwrap_or(0))
            .sum::<u64>();
        let milliseconds = records
            .iter()
            .map(|r| r["ms"].as_u64().unwrap_or(0))
            .sum::<u64>();
        let wpm = if milliseconds > 0 {
            words * 60000 / milliseconds
        } else {
            0
        };
        let corrected = records.iter().filter(|r| r["edited"] == true).count();
        let mut apps = std::collections::BTreeMap::<String, u64>::new();
        let mut days = std::collections::BTreeMap::<String, u64>::new();
        for record in &records {
            *apps.entry(text(&record["app"])).or_default() += record["words"].as_u64().unwrap_or(0);
            if let Some(date) = record["ts"]
                .as_u64()
                .and_then(|t| chrono::DateTime::from_timestamp_millis(t as i64))
            {
                *days
                    .entry(
                        date.with_timezone(&chrono::Local)
                            .format("%Y-%m-%d")
                            .to_string(),
                    )
                    .or_default() += record["words"].as_u64().unwrap_or(0);
            }
        }
        let mut page = column()
            .gap_5()
            .child(self.heading(
                "Insights",
                "A little perspective on the words you’ve spoken.",
            ))
            .child(
                row().flex_wrap().items_start().children(
                    [
                        (words.to_string(), "Words dictated"),
                        (format!("{wpm} wpm"), "Speaking speed"),
                        (duration(milliseconds), "Time speaking"),
                        (format!("{} min", words / 40), "Typing time saved"),
                    ]
                    .into_iter()
                    .map(|(value, label)| {
                        self.card()
                            .flex_1()
                            .min_w(px(150.))
                            .child(
                                div()
                                    .text_size(px(32.))
                                    .font_family("EB Garamond")
                                    .child(value),
                            )
                            .child(div().text_color(rgb(self.colors().muted)).child(label))
                    }),
                ),
            )
            .child(self.card().child(self.subtitle("Your activity")).child(
                div().text_color(rgb(self.colors().muted)).child(format!(
                    "{} dictations  ·  {} AI-edited dictations  ·  {} active days",
                    records.len(),
                    corrected,
                    days.len()
                )),
            ));
        let max = apps.values().copied().max().unwrap_or(1).max(1);
        let mut app_card = self.card().child(self.subtitle("Where you dictate"));
        let mut apps: Vec<_> = apps.into_iter().collect();
        apps.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (app, count) in apps.into_iter().take(15) {
            app_card = app_card.child(
                column()
                    .gap_1()
                    .child(
                        row()
                            .justify_between()
                            .child(if app.is_empty() { "Other".into() } else { app })
                            .child(format!("{count} words")),
                    )
                    .child(
                        div()
                            .h(px(7.))
                            .rounded_full()
                            .bg(rgb(self.colors().line))
                            .child(
                                div()
                                    .h_full()
                                    .rounded_full()
                                    .w(px(480. * count as f32 / max as f32))
                                    .max_w_full()
                                    .bg(rgb(0x2f8f86)),
                            ),
                    ),
            );
        }
        page = page.child(app_card);
        let mut activity = self.card().child(self.subtitle("Daily word count"));
        for (day, count) in days.iter().rev().take(30) {
            activity = activity.child(
                row()
                    .justify_between()
                    .child(day.clone())
                    .child(format!("{count} words")),
            );
        }
        page = page.child(activity).child(self.action(
            "insights-export",
            "Export your data",
            Action::Export,
            cx,
        ));
        page.into_any_element()
    }
    fn settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut page = column()
            .gap_5()
            .child(self.heading("Settings", "Make yourself at home."));
        let mut general = self
            .card()
            .child(self.subtitle("General"))
            .child(self.choices(
                "theme",
                &[("system", "System"), ("light", "Light"), ("dark", "Dark")],
                cx,
            ));
        for (label, desc, path) in [
            ("First name", "Used to greet you in your hub.", "firstName"),
            ("Last name", "Your profile name.", "lastName"),
            ("Email", "Your profile email.", "email"),
            (
                "Launch at login",
                "Start lilt when you sign in.",
                "launchAtLogin",
            ),
            (
                "Always show the dictation bar",
                "Keep the floating bar visible.",
                "showBarAlways",
            ),
            (
                "Recording sounds",
                "Play a tone when dictation starts and stops.",
                "sounds",
            ),
            (
                "Mute while dictating",
                "Mute system playback during voice dictation.",
                "muteWhileDictating",
            ),
        ] {
            general = general.child(self.setting_row(label, desc, path, cx));
        }
        page = page.child(general);
        page = page.child(
            self.card()
                .child(self.subtitle("Dictation"))
                .child(
                    row()
                        .justify_between()
                        .child(
                            column().gap_1().child("Dictation shortcut").child(
                                div()
                                    .text_size(px(13.))
                                    .text_color(rgb(self.colors().muted))
                                    .child("Choose Capture, then press the key you want to hold."),
                            ),
                        )
                        .child(self.action(
                            "capture-dictation",
                            format!(
                                "Capture · {}",
                                text(&self.data["settings"]["hotkey"]["label"])
                            ),
                            Action::CaptureHotkey("dictation".into()),
                            cx,
                        )),
                )
                .child(self.setting_row(
                    "Microphone",
                    "PulseAudio source name. Leave empty for the default microphone.",
                    "micId",
                    cx,
                ))
                .child(self.setting_row(
                    "Language",
                    "Language code, such as en, es or fr; auto for detection.",
                    "language",
                    cx,
                ))
                .child(self.setting_row(
                    "Language model",
                    "Ollama model tag for cleanup and transforms.",
                    "llmModel",
                    cx,
                ))
                .child(self.choices(
                    "llm",
                    &[
                        ("claude-haiku", "Claude Haiku 5.5 · Claude Code sign-in"),
                        ("codex-luna", "GPT-5.6 Luna · ChatGPT sign-in"),
                        ("ollama", "Local · Ollama"),
                        ("none", "Disabled"),
                    ],
                    cx,
                )),
        );
        let mut models = self.card().child(self.subtitle("Speech models")).child(
            div().text_color(rgb(self.colors().muted)).child(format!(
                "Engine: {}  ·  Models run locally.",
                text(&self.data["runtime"]["engine"])
            )),
        );
        if let Some(catalog) = self.data["runtime"]["models"].as_array() {
            for model in catalog {
                let id = text(&model["id"]);
                let installed = model["installed"] == true;
                let downloading = self.data["runtime"]["download"] == id;
                models = models.child(
                    row()
                        .justify_between()
                        .py_3()
                        .border_b_1()
                        .border_color(rgb(self.colors().line))
                        .child(
                            column().gap_1().child(text(&model["name"])).child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(format!(
                                        "{}  ·  {} languages  ·  {}",
                                        text(&model["size"]),
                                        text(&model["langs"]),
                                        if installed {
                                            "Installed"
                                        } else {
                                            "Not downloaded"
                                        }
                                    )),
                            ),
                        )
                        .child(if installed {
                            self.button(
                                format!("select-model-{id}"),
                                if self.setting_value("model") == id {
                                    "Selected"
                                } else {
                                    "Use model"
                                },
                                Intent::Setting("model".into(), json!(id)),
                                self.setting_value("model") == id,
                                cx,
                            )
                        } else {
                            self.button(
                                format!("download-{id}"),
                                if downloading {
                                    model["progress"]
                                        .as_f64()
                                        .map(|p| format!("Downloading {:.0}%", p * 100.))
                                        .unwrap_or_else(|| "Downloading…".into())
                                } else {
                                    "Download".into()
                                },
                                Intent::Dispatch(Action::Download(id)),
                                false,
                                cx,
                            )
                        }),
                );
            }
        }
        page = page.child(models);
        let mut assistant = self
            .card()
            .child(self.subtitle("Assistant"))
            .child(self.setting_row(
                "Assistant shortcut",
                "Enable the hold-to-command key.",
                "assistant.enabled",
                cx,
            ))
            .child(
                row()
                    .justify_between()
                    .child("Assistant key")
                    .child(self.action(
                        "capture-assistant",
                        format!(
                            "Capture · {}",
                            text(&self.data["settings"]["assistant"]["hotkey"]["label"])
                        ),
                        Action::CaptureHotkey("assistant".into()),
                        cx,
                    )),
            )
            .child(self.setting_row(
                "Agent model",
                "Use an available model from the list below.",
                "assistant.model",
                cx,
            ))
            .child(self.setting_row(
                "System prompt",
                "Additional instructions sent with every command.",
                "assistant.systemPrompt",
                cx,
            ));
        if let Some(models) = self.data["runtime"]["assistantModels"].as_array() {
            for model in models {
                let id = text(&model["id"]);
                assistant = assistant.child(
                    row()
                        .justify_between()
                        .py_2()
                        .child(
                            column().gap_1().child(text(&model["name"])).child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(rgb(self.colors().muted))
                                    .child(if model["available"] == true {
                                        "CLI available"
                                    } else {
                                        "CLI not installed"
                                    }),
                            ),
                        )
                        .child(self.button(
                            format!("agent-{id}"),
                            if self.setting_value("assistant.model") == id {
                                "Selected"
                            } else {
                                "Select"
                            },
                            Intent::Setting("assistant.model".into(), json!(id)),
                            self.setting_value("assistant.model") == id,
                            cx,
                        )),
                );
            }
        }
        page = page.child(assistant);
        let mut notes = self.card().child(self.subtitle("Notetaker"));
        for (label, desc, path) in [
            (
                "Maximum meeting length",
                "Minutes before recording stops automatically.",
                "notetaker.maxMinutes",
            ),
            (
                "Consent reminder",
                "Show a reminder to inform participants before recording.",
                "notetaker.consentNotice",
            ),
            (
                "Live transcript",
                "Keep the transcript available while recording.",
                "notetaker.liveTranscript",
            ),
            (
                "Detect meetings",
                "Watch for call activity.",
                "notetaker.autoDetect",
            ),
            (
                "Automatically start",
                "Start when a meeting is detected.",
                "notetaker.autoStart",
            ),
            (
                "Stop on call end",
                "Stop recording when the call ends.",
                "notetaker.stopOnCallEnd",
            ),
        ] {
            notes = notes.child(self.setting_row(label, desc, path, cx));
        }
        page=page.child(notes).child(self.card().child(self.subtitle("Privacy & data"))
            .child(self.setting_row("Context awareness","Use the focused application to select your writing style.","privacy.contextAwareness",cx))
            .child(self.setting_row("Save audio","Keep audio recordings for playback and retries.","privacy.storeAudio",cx))
            .child(div().text_size(px(12.)).text_color(rgb(self.colors().muted)).child(format!("Data: {}",text(&self.data["runtime"]["dataDir"]))))
            .child(div().text_size(px(12.)).text_color(rgb(self.colors().muted)).child(format!("MCP: {}",text(&self.data["runtime"]["mcpUrl"]))))
            .child(row().flex_wrap().child(self.action("open-data","Open data folder",Action::OpenData,cx))
                .child(self.action("export-data","Export data",Action::Export,cx))
                .child(self.button("advanced-settings","Edit all settings",Intent::Advanced,false,cx)))
            .child(div().text_size(px(13.)).text_color(rgb(self.colors().muted)).child("Clear history, notes, meetings, and command records. Settings, vocabulary, models, and the assistant archive are retained."))
            .child(self.button("delete-data",if self.confirm_delete{"Confirm: clear all saved content"}else{"Clear saved content…"},Intent::ConfirmDelete,false,cx)))
            .child(row().justify_between()
                .child(div().text_size(px(12.)).text_color(rgb(self.colors().muted)).child(format!("lilt {}  ·  Rust + GPUI",env!("CARGO_PKG_VERSION"))))
                .child(self.button("quit-app","Quit lilt",Intent::Quit,false,cx)));
        page.into_any_element()
    }
}

impl Render for Hub {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.system_dark = matches!(
            window.appearance(),
            WindowAppearance::Dark | WindowAppearance::VibrantDark
        );
        let colors = self.colors();
        let show_hub = self.data["runtime"]["showHub"].as_u64().unwrap_or(0);
        if show_hub > self.show_hub {
            self.show_hub = show_hub;
            window.activate_window();
        }
        let content = match self.page.as_str() {
            "home" => self.home(cx),
            "history" => self.history(cx),
            "insights" => self.insights(cx),
            "dictionary" => self.collection("dictionary", cx),
            "snippets" => self.collection("snippets", cx),
            "notes" => self.collection("notes", cx),
            "style" => self.styles(cx),
            "transforms" => self.transforms(cx),
            "meetings" => self.meetings(cx),
            "assistant" => self.assistant(cx),
            _ => self.settings(cx),
        };
        let mut side = column()
            .w(px(208.))
            .flex_shrink_0()
            .py_5()
            .px_3()
            .gap_1()
            .child(
                row()
                    .px_3()
                    .mb_5()
                    .gap_2()
                    .child(
                        div()
                            .text_color(rgb(0xfc9e40))
                            .text_size(px(29.))
                            .child("✳"),
                    )
                    .child(
                        div()
                            .text_size(px(35.))
                            .font_family("EB Garamond")
                            .italic()
                            .child("lilt"),
                    ),
            );
        for &(id, icon, label) in NAV {
            let page = id.to_string();
            let selected = self.page == id;
            side = side.child(
                row()
                    .id(SharedString::from(format!("nav-{id}")))
                    .h(px(38.))
                    .px_3()
                    .rounded_lg()
                    .cursor_pointer()
                    .bg(rgb(if selected { colors.line } else { colors.bg }))
                    .hover(|s| s.bg(rgb(colors.line)))
                    .child(
                        div()
                            .w(px(22.))
                            .text_size(px(17.))
                            .text_color(rgb(colors.muted))
                            .child(icon),
                    )
                    .child(label)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.perform(Intent::Page(page.clone()), window, cx)
                    })),
            );
        }
        side = side.child(div().flex_1()).child(
            column()
                .gap_2()
                .px_3()
                .pt_4()
                .border_t_1()
                .border_color(rgb(colors.line))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(rgb(colors.muted))
                        .child(format!("●  {}", text(&self.data["runtime"]["engine"]))),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(rgb(colors.muted))
                        .child(format!("lilt {}", env!("CARGO_PKG_VERSION"))),
                ),
        );
        let mut body = column().w_full().max_w(px(1100.)).mx_auto().p_8().gap_4();
        let error = text(&self.data["runtime"]["engineError"]);
        if !error.is_empty() {
            body = body.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(0xffe8de))
                    .text_color(rgb(0x8b3525))
                    .text_size(px(13.))
                    .child(error),
            );
        }
        if !self.notice.is_empty() {
            body = body.child(
                div()
                    .p_3()
                    .rounded_lg()
                    .bg(rgb(0xc3eee6))
                    .text_color(rgb(0x11463f))
                    .child(self.notice.clone()),
            );
        }
        let message = text(&self.data["runtime"]["message"]);
        if !message.is_empty() {
            body = body.child(
                div()
                    .text_size(px(13.))
                    .text_color(rgb(colors.muted))
                    .child(message),
            );
        }
        if let Some((collection, _)) = &self.pending_delete {
            body = body.child(
                self.card()
                    .child(self.subtitle(if collection == "notes" {
                        "Delete note?"
                    } else {
                        "Delete meeting?"
                    }))
                    .child(if collection == "notes" {
                        "This cannot be undone."
                    } else {
                        "The transcript, summary and audio will be removed. This cannot be undone."
                    })
                    .child(
                        row()
                            .child(self.button(
                                "cancel-record-delete",
                                "Cancel",
                                Intent::CancelDeleteRecord,
                                false,
                                cx,
                            ))
                            .child(self.button(
                                "confirm-record-delete",
                                "Confirm delete",
                                Intent::DeleteRecord,
                                true,
                                cx,
                            )),
                    ),
            );
        }
        if self.editor.is_some() || self.setting.is_some() || self.advanced.is_some() {
            body = body.child(self.editor(cx));
        }
        body = body.child(content);
        div()
            .size_full()
            .flex()
            .bg(rgb(colors.bg))
            .text_color(rgb(colors.text))
            .font_family("Figtree")
            .text_size(px(15.))
            .child(side)
            .child(
                div().flex_1().min_w_0().py_3().pr_3().child(
                    div()
                        .id("main-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .rounded_xl()
                        .border_1()
                        .border_color(rgb(colors.line))
                        .bg(rgb(colors.panel))
                        .child(body),
                ),
            )
    }
}

pub fn run() -> Result<()> {
    let backend = Backend::start()?;
    let _server = lilt::server::start(backend.clone())?;
    let _tray = if std::env::var_os("LILT_NO_TRAY").is_none() {
        lilt::tray::start(backend.clone()).ok()
    } else {
        None
    };
    let shutdown = backend.clone();
    let startup_error = std::sync::Arc::new(std::sync::Mutex::new(None));
    let error_output = startup_error.clone();
    let hidden = std::env::args().any(|arg| arg == "--hidden");
    Application::new().with_assets(crate::bar::Assets).run(move |cx: &mut App| {
        input::init(cx);
        if let Err(error) = cx.text_system().add_fonts(vec![
            Cow::Borrowed(include_bytes!("../fonts/Figtree.ttf")),
            Cow::Borrowed(include_bytes!("../fonts/FigtreeBar-Medium.ttf")),
            Cow::Borrowed(include_bytes!("../fonts/FigtreeBar-SemiBold.ttf")),
            Cow::Borrowed(include_bytes!("../fonts/FigtreeBar-Bold.ttf")),
            Cow::Borrowed(include_bytes!("../fonts/EBGaramond.ttf")),
            Cow::Borrowed(include_bytes!("../fonts/EBGaramond-Italic.ttf")),
        ]) {
            eprintln!("lilt fonts: {error}");
        }
        let bounds = Bounds::centered(None, size(px(1200.), px(820.)), cx);
        let hub = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("lilt".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(900.), px(620.))),
                app_id: Some("dev.lilt.Lilt".into()),
                show: !hidden,
                focus: !hidden,
                ..Default::default()
            },
            |_, cx| cx.new(|cx| Hub::new(backend.clone(), cx)),
        );
        match hub {
            Ok(hub) => {
                let _ = hub.update(cx, |_, window, cx| {
                    // Closing hides the hub, as the Electron app did; lilt keeps
                    // running in the tray and the bar.
                    window.on_window_should_close(cx, |_, _| {
                        crate::bar::show_hub(false);
                        false
                    });
                });
                // Own the optional bar centrally: hidden bars have no input surface.
                let backend = backend.clone();
                cx.spawn(async move |cx| {
                    let mut pill: Option<WindowHandle<crate::bar::Bar>> = None;
                    let open: crate::bar::Open = {
                        let backend = backend.clone();
                        std::rc::Rc::new(move |page: Option<&'static str>, cx: &mut App| {
                            crate::bar::show_hub(true);
                            let _ = hub.update(cx, |hub, window, cx| {
                                if let Some(page) = page {
                                    hub.perform(Intent::Page(page.into()), window, cx);
                                }
                                window.activate_window();
                            });
                            if page.is_none() {
                                backend.dispatch(Action::ShowHub);
                            }
                        })
                    };
                    let mut shown_at = 0;
                    loop {
                        cx.background_executor()
                            .timer(Duration::from_millis(80))
                            .await;
                        if cx
                            .update(|cx| {
                                let (quit, show, show_hub) = {
                                    let data =
                                        backend.state.lock().unwrap_or_else(|e| e.into_inner());
                                    (
                                        data["runtime"]["quit"] == true,
                                        data["settings"]["showBarAlways"].as_bool().unwrap_or(true)
                                            || data["runtime"]["recording"].is_string()
                                            || data["runtime"]["processing"] == true
                                            || data["runtime"]["notetaker"].is_object(),
                                        data["runtime"]["showHub"].as_u64().unwrap_or(0),
                                    )
                                };
                                if quit {
                                    cx.quit();
                                    return;
                                }
                                // A hidden hub does not render, so its own showHub check
                                // cannot bring it back: map it here (tray, second launch).
                                if show_hub > shown_at {
                                    if shown_at > 0 {
                                        crate::bar::show_hub(true);
                                        let _ = hub.update(cx, |_, window, _| window.activate_window());
                                    }
                                    shown_at = show_hub;
                                }
                                if show && pill.is_none() {
                                    let bounds = crate::bar::initial_bounds(cx);
                                    match cx.open_window(
                                        WindowOptions {
                                            window_bounds: Some(WindowBounds::Windowed(bounds)),
                                            titlebar: None,
                                            kind: WindowKind::PopUp,
                                            focus: false,
                                            is_resizable: false,
                                            window_background:
                                                WindowBackgroundAppearance::Transparent,
                                            app_id: Some("dev.lilt.Lilt".into()),
                                            ..Default::default()
                                        },
                                        |window, cx| {
                                            window.set_window_title(crate::bar::TITLE);
                                            let open = open.clone();
                                            let backend = backend.clone();
                                            cx.new(|cx| crate::bar::Bar::new(backend, open, window, cx))
                                        },
                                    ) {
                                        Ok(window) => pill = Some(window),
                                        Err(e) => eprintln!("lilt dictation bar: {e}"),
                                    }
                                } else if !show {
                                    if let Some(pill) = pill.take() {
                                        let _ =
                                            pill.update(cx, |_, window, _| window.remove_window());
                                    }
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(error) => {
                *error_output.lock().unwrap() =
                    Some(format!("Could not open GPUI window: {error}"));
                cx.quit();
            }
        }
        if !hidden {
            cx.activate(true);
        }
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
    });
    shutdown.shutdown();
    if let Some(error) = startup_error.lock().unwrap().take() {
        anyhow::bail!(error);
    }
    Ok(())
}
