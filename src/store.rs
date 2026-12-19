//! JSON persistence shared with the original Electron application.
//!
//! Unknown fields are retained so switching between application versions does
//! not discard data. Callers serialize access to a Store (usually with a Mutex).
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const COLLECTIONS: &[&str] = &[
    "history",
    "dictionary",
    "snippets",
    "transforms",
    "notes",
    "meetings",
    "commands",
];

pub struct Store {
    pub data: Value,
    pub data_dir: PathBuf,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn catalog() -> Value {
    json!([
        {"id":"large-v3-turbo","name":"Whisper Ultra Turbo V3","engine":"whisper","file":"ggml-large-v3-turbo.bin","size":"1.6 GB","langs":"100+","url":"https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin"},
        {"id":"large-v3","name":"Whisper Ultra V3","engine":"whisper","file":"ggml-large-v3.bin","size":"3.1 GB","langs":"100+","url":"https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3.bin"},
        {"id":"parakeet-v3","name":"Parakeet V3 (NVIDIA)","engine":"parakeet","file":"ggml-parakeet-tdt-0.6b-v3-f16.bin","size":"1.3 GB","langs":"25","url":"https://huggingface.co/ggml-org/parakeet-GGUF/resolve/main/ggml-parakeet-tdt-0.6b-v3-f16.bin"},
        {"id":"small","name":"Whisper Standard","engine":"whisper","file":"ggml-small.bin","size":"488 MB","langs":"100+","url":"https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin"}
    ])
}

pub fn defaults() -> Value {
    let username = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_default();
    let mut chars = username.chars();
    let first_name = chars
        .next()
        .map(|c| c.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default();
    json!({
        "theme":"system", "firstName":first_name, "lastName":"", "email":"",
        "hotkey":{"keycode":108,"label":"Right Alt"}, "micId":"", "micLabel":"", "language":"en",
        "model":"large-v3-turbo", "llm":"ollama", "llmModel":"qwen3.5:4b", "cleanup":"light",
        "styles":{"personal":"casual","work":"formal","email":"formal","other":"casual"},
        "transformsOptIn":true, "autoTransform":{"enabled":false,"id":"polish"},
        "launchAtLogin":false, "showBarAlways":true, "showInDock":true, "sounds":true, "muteWhileDictating":false,
        "scratchpadInBar":false, "privacy":{"contextAwareness":true,"storeAudio":true},
        "notetaker":{"notifyBefore":15,"showNextMeeting":true,"autoDetect":true,"autoStart":false,"maxMinutes":120,
            "stopOnCallEnd":true,"hideFromCapture":true,"notepadView":"open","liveTranscript":true,
            "calendarNotice":"off","consentNotice":false,"linkSharing":"anyone","autoShareWho":"no one","autoShareFor":"all meetings"},
        "vibe":{"variableRecognition":false,"fileTagging":true},
        "assistant":{"enabled":true,"model":"claude-sonnet","hotkey":{"keycode":50,"label":"Left Shift"},"systemPrompt":""},
        "dismissed":{}
    })
}

fn seed() -> Value {
    let ts = now_ms();
    json!({
        "settings":defaults(), "history":[],
        "dictionary":[{"id":new_id(),"word":"btw","to":"by the way","ts":ts}],
        "snippets":[{"id":new_id(),"trigger":"organize thoughts prompt","text":"Organize these unstructured thoughts into a clear, polished version without changing the meaning.","ts":ts}],
        "transforms":[
            {"id":"polish","name":"Polish","desc":"Improve clarity and conciseness","key":"1","prompt":"Rewrite the text to be clearer and more concise. Fix grammar and flow, keep the meaning, tone and any names or numbers. Output only the rewritten text."},
            {"id":"prompt-engineer","name":"Prompt Engineer","desc":"Constructs optimal prompts","key":"2","prompt":"Turn the text into a well-structured prompt for an AI assistant: state the goal, the relevant context, constraints and the expected output format. Keep every detail the user gave. Output only the prompt."}
        ], "notes":[], "meetings":[], "commands":[]
    })
}

/// Recursively fill new settings while retaining user values and unknown keys.
fn merge_defaults(default: &Value, current: &mut Value) {
    if let Some(default) = default.as_object() {
        if !current.is_object() {
            *current = Value::Object(Map::new());
        }
        let current = current.as_object_mut().expect("made object above");
        for (key, value) in default {
            match current.get_mut(key) {
                Some(existing) if value.is_object() => merge_defaults(value, existing),
                None => {
                    current.insert(key.clone(), value.clone());
                }
                _ => {}
            }
        }
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("data file needs a parent directory")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".lilt-{}.tmp", new_id()));
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temporary, path)?;
        // Flush the rename as well as the file's contents.
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("write {}", path.display()))
}

impl Store {
    pub fn load() -> Result<Self> {
        if let Some(path) = std::env::var_os("LILT_DATA_DIR") {
            return Self::load_at(PathBuf::from(path));
        }
        let home = dirs::home_dir().context("cannot locate home directory")?;
        Self::load_at(home.join(".local/share/lilt"))
    }

    pub fn load_at(data_dir: PathBuf) -> Result<Self> {
        // The first release used Flow's name. Never replace an existing Lilt folder.
        if !data_dir.exists() && data_dir.file_name().is_some_and(|name| name == "lilt") {
            let old = data_dir.with_file_name("flow");
            if old.exists() {
                fs::rename(&old, &data_dir).context("migrate Flow data to Lilt")?;
            }
        }
        for directory in ["audio", "models", "cli"] {
            fs::create_dir_all(data_dir.join(directory))?;
        }
        let path = data_dir.join("db.json");
        let mut data = match fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(value) if value.is_object() => value,
                _ => {
                    let backup = data_dir.join(format!("db.json.bad-{}-{}", now_ms(), new_id()));
                    fs::rename(&path, &backup).context("preserve corrupt database")?;
                    seed()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => seed(),
            Err(error) => return Err(error).context("read Lilt database"),
        };
        let seeded = seed();
        for &collection in COLLECTIONS {
            if !data[collection].is_array() {
                data[collection] = seeded[collection].clone();
            }
        }
        merge_defaults(&defaults(), &mut data["settings"]);
        let store = Self { data, data_dir };
        // Preserve the append-only assistant archive when upgrading an older DB.
        let log = store.data_dir.join("commands.jsonl");
        if !log.exists() && !store.data["commands"].as_array().unwrap().is_empty() {
            let mut output = Vec::new();
            for command in store.data["commands"].as_array().unwrap().iter().rev() {
                if command["reply"]
                    .as_str()
                    .is_some_and(|reply| !reply.is_empty())
                {
                    serde_json::to_writer(&mut output, command)?;
                    output.push(b'\n');
                }
            }
            atomic_write(&log, &output)?;
        }
        // Loading deliberately does not rewrite a valid database. This also
        // lets --transcribe inspect settings without changing persistent state.
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        atomic_write(
            &self.data_dir.join("db.json"),
            &serde_json::to_vec(&self.data)?,
        )
    }

    pub fn set_setting(&mut self, path: &str, value: &Value) -> Result<()> {
        let keys: Vec<_> = path.split('.').collect();
        if keys.iter().any(|key| key.is_empty()) {
            bail!("setting path cannot be empty");
        }
        let mut current = &mut self.data["settings"];
        for key in keys {
            if !current.is_object() {
                *current = json!({});
            }
            current = current
                .as_object_mut()
                .unwrap()
                .entry(key)
                .or_insert(Value::Null);
        }
        *current = value.clone();
        self.save()
    }

    pub fn upsert(&mut self, collection: &str, item: &Value) -> Result<Value> {
        check_collection(collection)?;
        let incoming = item.as_object().context("record must be an object")?;
        let list = self.data[collection]
            .as_array_mut()
            .context("collection must be an array")?;
        let existing = incoming
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .and_then(|id| list.iter().position(|record| record["id"] == id));
        let result = if let Some(index) = existing {
            let record = list[index]
                .as_object_mut()
                .context("stored record must be an object")?;
            record.extend(incoming.clone());
            list[index].clone()
        } else {
            let mut record = incoming.clone();
            if record
                .get("id")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                record.insert("id".into(), json!(new_id()));
            }
            if record.get("ts").is_none_or(|ts| ts.is_null() || ts == 0) {
                record.insert("ts".into(), json!(now_ms()));
            }
            let record = Value::Object(record);
            list.insert(0, record.clone());
            record
        };
        self.save()?;
        Ok(result)
    }

    pub fn remove(&mut self, collection: &str, id: &str) -> Result<()> {
        check_collection(collection)?;
        let list = self.data[collection]
            .as_array_mut()
            .context("collection must be an array")?;
        let audio: Vec<_> = list
            .iter()
            .filter(|item| item["id"] == id)
            .filter_map(|item| item["audio"].as_str().map(str::to_owned))
            .collect();
        list.retain(|item| item["id"] != id);
        // Persist the deletion before removing its recording.
        self.save()?;
        for name in audio {
            self.remove_audio(&name)?;
        }
        Ok(())
    }

    /// Handle metadata-only history actions. Retrying transcription is done by
    /// the speech runtime, which then upserts the updated history record.
    pub fn history_action(&mut self, id: &str, action: &str) -> Result<Option<Value>> {
        if action == "delete" {
            let record = self.data["history"]
                .as_array()
                .and_then(|list| list.iter().find(|item| item["id"] == id))
                .cloned();
            self.remove("history", id)?;
            return Ok(record);
        }
        if !matches!(action, "dismiss" | "recover" | "flag" | "undo") {
            bail!("history action {action} requires the speech runtime or is unsupported");
        }
        let Some(item) = self.data["history"]
            .as_array_mut()
            .and_then(|list| list.iter_mut().find(|item| item["id"] == id))
        else {
            return Ok(None);
        };
        match action {
            "dismiss" => item["dismissed"] = json!(true),
            "recover" => item["dismissed"] = json!(false),
            "flag" => item["flagged"] = json!(!item["flagged"].as_bool().unwrap_or(false)),
            "undo" => {
                item["text"] = item["raw"].clone();
                item["edited"] = json!(false);
                item["words"] = json!(
                    item["text"]
                        .as_str()
                        .unwrap_or_default()
                        .split_whitespace()
                        .count()
                );
            }
            _ => unreachable!(),
        }
        let result = item.clone();
        self.save()?;
        Ok(Some(result))
    }

    pub fn export_data(&self) -> Result<PathBuf> {
        let directory = dirs::home_dir()
            .map(|home| home.join("dl"))
            .filter(|directory| directory.is_dir())
            .unwrap_or_else(|| self.data_dir.clone());
        let path = directory.join(format!("lilt-export-{}.json", utc_date(now_ms())));
        self.save()?;
        atomic_write(&path, &serde_json::to_vec(&self.data)?)?;
        Ok(path)
    }

    /// Match the existing app: keep settings, dictionary, snippets, transforms,
    /// models and the append-only assistant archive while clearing user content.
    pub fn delete_data(&mut self) -> Result<()> {
        for collection in ["history", "notes", "meetings", "commands"] {
            self.data[collection] = json!([]);
        }
        self.save()?;
        let audio = self.data_dir.join("audio");
        for entry in fs::read_dir(&audio)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn remove_audio(&self, name: &str) -> Result<()> {
        // DB contents can be imported; never interpret an audio filename as a
        // path outside the app's audio directory (including symlink targets).
        let mut parts = Path::new(name).components();
        if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some() {
            bail!("invalid recording filename");
        }
        match fs::remove_file(self.data_dir.join("audio").join(name)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).context("remove recording"),
        }
    }
}

fn check_collection(collection: &str) -> Result<()> {
    if !COLLECTIONS.contains(&collection) {
        bail!("unknown collection: {collection}");
    }
    Ok(())
}

// Gregorian civil date from Unix days, without a date/time runtime dependency.
fn utc_date(milliseconds: u64) -> String {
    let days = (milliseconds / 86_400_000) as i64 + 719_468;
    let era = days / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!("lilt-store-test-{}", new_id()));
            fs::create_dir_all(&directory).unwrap();
            Self(directory)
        }
        fn store(&self) -> Store {
            Store::load_at(self.0.join("lilt")).unwrap()
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn old_settings_and_unknown_fields_survive_roundtrip() {
        let directory = Temp::new();
        let mut store = directory.store();
        store.data = json!({"settings":{"privacy":{"storeAudio":false,"futureOption":42},"theme":"dark"},"dictionary":[],"futureTop":{"x":true}});
        store.save().unwrap();
        let mut reloaded = directory.store();
        assert_eq!(reloaded.data["settings"]["privacy"]["storeAudio"], false);
        assert_eq!(
            reloaded.data["settings"]["privacy"]["contextAwareness"],
            true
        );
        assert_eq!(reloaded.data["settings"]["privacy"]["futureOption"], 42);
        assert_eq!(reloaded.data["futureTop"]["x"], true);
        assert!(reloaded.data["dictionary"].as_array().unwrap().is_empty());
        reloaded
            .set_setting("assistant.systemPrompt", &json!("keep this"))
            .unwrap();
        assert_eq!(
            directory.store().data["settings"]["assistant"]["systemPrompt"],
            "keep this"
        );
        assert_eq!(directory.store().data["futureTop"]["x"], true);
    }

    #[test]
    fn corrupt_database_is_preserved_and_missing_collections_seeded() {
        let directory = Temp::new();
        let store = directory.store();
        let corrupt = b"{ not valid JSON";
        fs::write(store.data_dir.join("db.json"), corrupt).unwrap();
        let recovered = directory.store();
        assert_eq!(recovered.data["transforms"][0]["id"], "polish");
        let backup = fs::read_dir(&store.data_dir)
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("db.json.bad-")
            })
            .unwrap();
        assert_eq!(fs::read(backup.path()).unwrap(), corrupt);
    }

    #[test]
    fn flow_migration_keeps_recordings_and_creates_chronological_archive() {
        let directory = Temp::new();
        let old = directory.0.join("flow");
        fs::create_dir_all(old.join("audio")).unwrap();
        fs::write(old.join("audio/keep.wav"), b"audio").unwrap();
        fs::write(old.join("db.json"), serde_json::to_vec(&json!({"commands":[
            {"id":"new","reply":"new reply"},{"id":"pending","reply":""},{"id":"old","reply":"old reply"}
        ]})).unwrap()).unwrap();
        let store = directory.store();
        assert!(!old.exists());
        assert!(store.data_dir.join("audio/keep.wav").exists());
        let log = fs::read_to_string(store.data_dir.join("commands.jsonl")).unwrap();
        let entries: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], "old");
        assert_eq!(entries[1]["id"], "new");
    }

    #[test]
    fn upsert_merges_and_history_actions_persist() {
        let directory = Temp::new();
        let mut store = directory.store();
        let item = store
            .upsert(
                "history",
                &json!({"raw":"one two","text":"Three.","edited":true,"extra":1}),
            )
            .unwrap();
        let id = item["id"].as_str().unwrap();
        store
            .upsert("history", &json!({"id":id,"title":"title"}))
            .unwrap();
        assert_eq!(store.data["history"].as_array().unwrap().len(), 1);
        assert_eq!(store.data["history"][0]["extra"], 1);
        store.history_action(id, "flag").unwrap();
        store.history_action(id, "undo").unwrap();
        store.history_action(id, "dismiss").unwrap();
        let item = &directory.store().data["history"][0];
        assert_eq!(item["text"], "one two");
        assert_eq!(item["words"], 2);
        assert_eq!(item["flagged"], true);
        assert_eq!(item["dismissed"], true);
        assert!(store.upsert("unknown", &json!({})).is_err());
    }

    #[test]
    fn delete_content_preserves_customizations_and_archive() {
        let directory = Temp::new();
        let mut store = directory.store();
        store.upsert("notes", &json!({"title":"private"})).unwrap();
        store.set_setting("theme", &json!("dark")).unwrap();
        fs::write(store.data_dir.join("audio/test.wav"), b"audio").unwrap();
        fs::write(store.data_dir.join("commands.jsonl"), b"archive").unwrap();
        store.delete_data().unwrap();
        assert!(store.data["notes"].as_array().unwrap().is_empty());
        assert_eq!(store.data["settings"]["theme"], "dark");
        assert_eq!(store.data["dictionary"][0]["word"], "btw");
        assert!(!store.data_dir.join("audio/test.wav").exists());
        assert_eq!(
            fs::read(store.data_dir.join("commands.jsonl")).unwrap(),
            b"archive"
        );
    }

    #[test]
    fn removing_imported_audio_never_escapes_audio_directory() {
        let directory = Temp::new();
        let mut store = directory.store();
        fs::write(store.data_dir.join("keep.txt"), b"keep").unwrap();
        store
            .upsert("history", &json!({"id":"x","audio":"../keep.txt"}))
            .unwrap();
        assert!(store.remove("history", "x").is_err());
        assert!(store.data_dir.join("keep.txt").exists());
    }

    #[test]
    fn utc_export_dates_handle_epoch_and_leap_day() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(1_709_164_800_000), "2024-02-29");
    }
}
