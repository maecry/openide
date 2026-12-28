//! The provider configuration file. API keys are never stored in it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Provider {
    pub name: String,
    pub base_url: String,
    /// Name of an environment variable holding the key, never the key itself.
    pub key_env: Option<String>,
    pub models: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct ActiveModel {
    pub provider: String,
    pub model: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutoSave {
    #[default]
    Off,
    AfterDelay,
    OnFocusChange,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(from = "Value")]
pub struct EditorConfig {
    #[serde(serialize_with = "in_short")]
    pub font_size: f32,
    /// How many spaces the Tab key puts in, if it puts in spaces.
    pub tab_size: usize,
    pub insert_spaces: bool,
    pub word_wrap: bool,
    pub auto_save: AutoSave,
    pub auto_save_delay_ms: u64,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
}

impl Default for EditorConfig {
    fn default() -> EditorConfig {
        EditorConfig {
            font_size: 12.0,
            tab_size: 4,
            insert_spaces: true,
            word_wrap: false,
            auto_save: AutoSave::Off,
            auto_save_delay_ms: 1000,
            trim_trailing_whitespace: false,
            insert_final_newline: false,
        }
    }
}

/// As typed: 13.7 and not 13.699999809, which it becomes as an `f64`.
fn in_short<S: Serializer>(n: &f32, to: S) -> Result<S::Ok, S::Error> {
    to.serialize_f64(n.to_string().parse().unwrap_or(f64::from(*n)))
}

/// Takes what can be used and the default for the rest: one bad value here must not make the whole
/// file, with the providers in it, unreadable.
impl From<Value> for EditorConfig {
    fn from(json: Value) -> EditorConfig {
        let default = EditorConfig::default();
        let number = |key: &str| json.get(key).and_then(Value::as_f64);
        let on = |key: &str, or| json.get(key).and_then(Value::as_bool).unwrap_or(or);
        // The casts take the nearest number there is.
        EditorConfig {
            font_size: number("font_size").map_or(default.font_size, |n| n as f32),
            tab_size: number("tab_size").map_or(default.tab_size, |n| n.round() as usize),
            insert_spaces: on("insert_spaces", default.insert_spaces),
            word_wrap: on("word_wrap", default.word_wrap),
            auto_save: (json.get("auto_save"))
                .and_then(|v| AutoSave::deserialize(v).ok())
                .unwrap_or_default(),
            auto_save_delay_ms: number("auto_save_delay_ms")
                .map_or(default.auto_save_delay_ms, |n| n.round() as u64),
            trim_trailing_whitespace: on(
                "trim_trailing_whitespace",
                default.trim_trailing_whitespace,
            ),
            insert_final_newline: on("insert_final_newline", default.insert_final_newline),
        }
        .clamped()
    }
}

impl EditorConfig {
    pub const FONT_SIZE: RangeInclusive<f32> = 8.0..=40.0;
    pub const TAB_SIZE: RangeInclusive<usize> = 1..=16;
    /// In milliseconds.
    pub const AUTO_SAVE_DELAY: RangeInclusive<u64> = 200..=60_000;

    pub fn clamped(self) -> EditorConfig {
        let size = match self.font_size.is_nan() {
            true => EditorConfig::default().font_size,
            false => self.font_size,
        };
        EditorConfig {
            font_size: size.clamp(*Self::FONT_SIZE.start(), *Self::FONT_SIZE.end()),
            tab_size: (self.tab_size).clamp(*Self::TAB_SIZE.start(), *Self::TAB_SIZE.end()),
            auto_save_delay_ms: (self.auto_save_delay_ms)
                .clamp(*Self::AUTO_SAVE_DELAY.start(), *Self::AUTO_SAVE_DELAY.end()),
            ..self
        }
    }

    /// The values by their names in the file.
    fn fields(self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        }
    }
}

/// A language server of the user's own, or in place of one that the app knows.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct ServerConfig {
    /// What the protocol calls the language, such as `rust`.
    pub language: String,
    /// A name on PATH or an absolute path. Empty: no server for these extensions.
    pub command: String,
    pub args: Vec<String>,
    pub extensions: Vec<String>,
}

/// `null` for plain icons. Anything else is Material Icon Theme, the only theme there is, and the file
/// keeps what it says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(transparent)]
pub struct IconTheme(Value);

impl Default for IconTheme {
    fn default() -> IconTheme {
        IconTheme("material-icon-theme".into())
    }
}

impl IconTheme {
    pub fn is_on(&self) -> bool {
        !self.0.is_null()
    }
}

/// A switch. What is neither `true` nor `false` counts as `OR`, and the file keeps what it says.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(transparent)]
pub struct Switch<const OR: bool>(Value);

impl<const OR: bool> Default for Switch<OR> {
    fn default() -> Switch<OR> {
        Switch(OR.into())
    }
}

impl<const OR: bool> Switch<OR> {
    pub fn is_on(&self) -> bool {
        self.0.as_bool().unwrap_or(OR)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub providers: Vec<Provider>,
    pub active: Option<ActiveModel>,
    pub dark: Option<bool>,
    #[serde(rename = "workbench.iconTheme")]
    pub icon_theme: IconTheme,
    /// Whether a file that is only looked at takes the tab of the one before.
    #[serde(rename = "workbench.editor.enablePreview")]
    pub preview: Switch<true>,
    /// Whether one from Quick Open does, too.
    #[serde(rename = "workbench.editor.enablePreviewFromQuickOpen")]
    pub preview_from_quick_open: Switch<false>,
    pub last_folder: Option<PathBuf>,
    /// The tabs of `last_folder` when the window was last closed. Empty while it is open.
    pub open_files: Vec<PathBuf>,
    pub active_file: Option<PathBuf>,
    /// Changed through `change_editor`.
    pub editor: EditorConfig,
    /// What the file says for `editor` where that is not what is used, such as a number out of range.
    /// It stays there until the user changes that setting.
    #[serde(skip)]
    pub editor_kept: Map<String, Value>,
    /// These come before the ones that the app knows.
    pub language_servers: Vec<ServerConfig>,
    /// Whether language servers may run in a folder, by its real path. One that is not here was not
    /// asked about.
    pub language_server_folders: BTreeMap<String, bool>,
    /// The same for extensions.
    pub extension_folders: BTreeMap<String, bool>,
    /// By their ids, in small letters.
    pub disabled_extensions: Vec<String>,
}

impl Config {
    /// A missing file gives the default. After an error the caller must not `save` over the file,
    /// which is still there with everything in it.
    pub fn load(path: &Path) -> io::Result<Config> {
        Ok(patiently(|| Config::read(path))?.map_or_else(Config::default, |(config, _)| config))
    }

    /// The settings and all that the file says, or `None` if there is no file.
    fn read(path: &Path) -> io::Result<Option<(Config, Map<String, Value>)>> {
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            read => read?,
        };
        // Some editors on Windows put a byte order mark in front.
        let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let mut config: Config = serde_json::from_slice(json).map_err(|e| {
            // Not serde's own words: they can quote a value, and a key may have been put there.
            let at = format!("not valid at line {}, column {}", e.line(), e.column());
            io::Error::new(io::ErrorKind::InvalidData, at)
        })?;
        let used = config.editor.fields();
        let all: Map<_, _> = serde_json::from_slice(json).unwrap_or_default();
        if let Some(Value::Object(read)) = all.get("editor") {
            let odd = |(key, v): &(&String, &Value)| used.get(*key).is_some_and(|used| used != *v);
            let odd = read.iter().filter(odd);
            config.editor_kept = odd.map(|(key, v)| (key.clone(), v.clone())).collect();
        }
        Ok(Some((config, all)))
    }

    /// Changes the editor settings. False if they were like that.
    pub fn change_editor(&mut self, set: impl FnOnce(&mut EditorConfig)) -> bool {
        let old = self.editor;
        set(&mut self.editor);
        let (was, is) = (old.fields(), self.editor.fields());
        self.editor_kept
            .retain(|key, _| was.get(key) == is.get(key));
        self.editor != old
    }

    /// Where `save` first writes what then becomes `path`.
    pub fn temp(path: &Path) -> PathBuf {
        path.with_extension("json.tmp")
    }

    /// Changes in the file only what differs from `was`, which is how the caller last read or saved
    /// these settings. What another program wrote there since stays, and so does what we do not know.
    pub fn save_changes(&self, was: &Config, path: &Path) -> io::Result<()> {
        let (was, is) = (was.json()?, self.json()?);
        // All of it again: what is there may have changed while we waited.
        patiently(|| {
            let before = fs::read(path).ok();
            let Some((_, mut disk)) = Config::read(path)? else {
                return write(&is, path, || fs::read(path).ok() == before);
            };
            merge(&was, &is, &mut disk);
            // The tabs are those of that folder, whoever wrote them.
            let tabs = ["last_folder", "open_files", "active_file"];
            if tabs.iter().any(|key| was.get(*key) != is.get(*key)) {
                for key in tabs {
                    disk.insert(key.into(), is[key].clone());
                }
            }
            write(&disk, path, || fs::read(path).ok() == before)
        })
    }

    /// Writes all of it, whatever the file says. For changes there is `save_changes`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = self.json()?;
        patiently(|| write(&json, path, || true))
    }

    /// As the file has it.
    fn json(&self) -> io::Result<Map<String, Value>> {
        let mut json = serde_json::to_value(self)?;
        for (key, value) in &self.editor_kept {
            json["editor"][key] = value.clone();
        }
        Ok(serde_json::from_value(json)?)
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }
}

/// Does to `disk` what was done to `was` to make it `is`.
fn merge(was: &Map<String, Value>, is: &Map<String, Value>, disk: &mut Map<String, Value>) {
    let keys: BTreeSet<_> = was.keys().chain(is.keys()).collect();
    for key in keys.into_iter().filter(|key| was.get(*key) != is.get(*key)) {
        let Some(new) = is.get(key) else {
            // Not `remove`: with `preserve_order` that puts the last key in its place.
            disk.retain(|k, _| k != key);
            continue;
        };
        match (key.as_str(), was.get(key), new, disk.get_mut(key)) {
            (
                "editor" | "language_server_folders" | "extension_folders",
                Some(Value::Object(was)),
                Value::Object(is),
                Some(Value::Object(disk)),
            ) => merge(was, is, disk),
            (
                "providers" | "models" | "disabled_extensions",
                Some(Value::Array(was)),
                Value::Array(is),
                Some(Value::Array(disk)),
            ) => *disk = merge_list(was, is, disk),
            _ => {
                disk.insert(key.clone(), new.clone());
            }
        }
    }
}

/// The same for providers, each of which is known by its name, and for names of models and extensions.
fn merge_list(was: &[Value], is: &[Value], disk: &[Value]) -> Vec<Value> {
    fn find<'a>(list: &'a [Value], entry: &Value) -> Option<&'a Value> {
        let name = |v: &'a Value| v.get("name").unwrap_or(v);
        let wanted = entry.get("name").unwrap_or(entry);
        list.iter().find(|v| name(v) == wanted)
    }
    let ours = is.iter().filter_map(|new| {
        let old = find(was, new);
        match (find(disk, new), new) {
            (Some(Value::Object(there)), Value::Object(new)) => {
                let mut there = there.clone();
                let none = Map::new();
                merge(
                    old.and_then(Value::as_object).unwrap_or(&none),
                    new,
                    &mut there,
                );
                Some(Value::Object(there))
            }
            // Another program took it out.
            (None, new) if old == Some(new) => None,
            (_, new) => Some(new.clone()),
        }
    });
    let theirs = disk.iter();
    let theirs = theirs.filter(|v| find(was, v).is_none() && find(is, v).is_none());
    ours.chain(theirs.cloned()).collect()
}

/// Writes pretty JSON to a temp file, then renames it over `path` if that `is_same` still: a slow disk can take
/// long for the temp file, and another window may forbid a folder meanwhile.
/// shortcut: what comes during the renaming itself is lost, a lock on the file is needed if that ever happens.
fn write(json: &Map<String, Value>, path: &Path, is_same: impl Fn() -> bool) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = Config::temp(path);
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(json)?)?;
    file.sync_all()?;
    drop(file);
    if !is_same() {
        return Err(io::ErrorKind::ResourceBusy.into());
    }
    fs::rename(tmp, path)
}

/// Tries again for a tenth of a second if the file changed meanwhile, or if Windows refuses it: a virus scanner or a
/// backup has a file to itself for a moment, often one that was just written. Without the settings no extension and
/// no language server would run.
fn patiently<T>(mut act: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    // Of Windows: access denied, a sharing violation, a locked part.
    let is_refused = |e: &io::Error| {
        e.kind() == io::ErrorKind::ResourceBusy
            || cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
    };
    for _ in 0..5 {
        match act() {
            Err(e) if is_refused(&e) => std::thread::sleep(Duration::from_millis(20)),
            done => return done,
        }
    }
    act()
}

/// `$OPENIDE_CONFIG_DIR/config.json` if set, else `<config dir>/openide/config.json`.
pub fn config_path() -> PathBuf {
    config_path_from(std::env::var("OPENIDE_CONFIG_DIR").ok())
}

fn config_path_from(env: Option<String>) -> PathBuf {
    env.filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::config_dir().unwrap_or_default().join("openide"))
        .join("config.json")
}

/// Known providers as `(name, base_url)`.
pub const PRESETS: &[(&str, &str)] = &[
    ("OpenAI", "https://api.openai.com/v1"),
    ("OpenRouter", "https://openrouter.ai/api/v1"),
    ("Anthropic", "https://api.anthropic.com/v1"),
    (
        "Google Gemini",
        "https://generativelanguage.googleapis.com/v1beta/openai",
    ),
    ("Groq", "https://api.groq.com/openai/v1"),
    ("DeepSeek", "https://api.deepseek.com/v1"),
    ("Ollama (local)", "http://localhost:11434/v1"),
    ("LM Studio (local)", "http://localhost:1234/v1"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// A file that another program has to itself for a moment, as a virus scanner does.
    #[cfg(windows)]
    #[test]
    fn a_file_that_is_busy_for_a_moment_is_read_and_written() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        sample().save(&path).unwrap();
        let hold = || {
            let file = fs::File::options().read(true).share_mode(0).open(&path);
            let file = file.unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                drop(file);
            })
        };
        let held = hold();
        assert!(Config::load(&path).unwrap() == sample());
        held.join().unwrap();
        let held = hold();
        sample().save(&path).unwrap();
        held.join().unwrap();
        // Not for ever.
        let _held = fs::File::options().read(true).share_mode(0).open(&path);
        assert!(Config::load(&path).is_err());
    }

    /// What another program writes while we wait counts, such as a folder that was just forbidden.
    #[cfg(windows)]
    #[test]
    fn what_changes_between_two_tries_stays() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let folder = |allowed| BTreeMap::from([("C:/x".to_owned(), allowed)]);
        let was = Config {
            extension_folders: folder(true),
            ..sample()
        };
        was.save(&path).unwrap();
        // It can be read, but nothing can take its place.
        let mut options = fs::File::options();
        let held = options.read(true).write(true).share_mode(3).open(&path);
        let mut held = held.unwrap();
        let other = Config {
            extension_folders: folder(false),
            ..was.clone()
        };
        // Longer than what is there, so that no try sees half of it.
        let other = serde_json::to_vec_pretty(&other).unwrap();
        let writes = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            held.write_all(&other).unwrap();
            // No try that read the file before this can end before `held` does.
            std::thread::sleep(Duration::from_millis(30));
        });
        let mut ours = was.clone();
        ours.change_editor(|e| e.tab_size = 3);
        ours.save_changes(&was, &path).unwrap();
        writes.join().unwrap();
        let now = Config::load(&path).unwrap();
        assert_eq!(now.editor.tab_size, 3);
        assert_eq!(now.extension_folders, folder(false));

        // Changed as the temp file was written, which takes long on a slow disk.
        let there = fs::read(&path).unwrap();
        let e = write(&was.json().unwrap(), &path, || false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(fs::read(&path).unwrap(), there);
    }

    fn sample() -> Config {
        Config {
            providers: vec![
                Provider {
                    name: "OpenAI".into(),
                    base_url: "https://api.openai.com/v1".into(),
                    key_env: Some("OPENAI_API_KEY".into()),
                    models: vec!["a".into(), "b".into()],
                },
                Provider {
                    name: "Ollama (local)".into(),
                    base_url: "http://localhost:11434/v1".into(),
                    key_env: None,
                    models: vec![],
                },
            ],
            active: Some(ActiveModel {
                provider: "OpenAI".into(),
                model: "a".into(),
            }),
            dark: Some(true),
            last_folder: Some(PathBuf::from("some folder")),
            open_files: vec!["some folder/a".into(), "b".into()],
            active_file: Some("b".into()),
            editor: EditorConfig {
                font_size: 18.5,
                auto_save: AutoSave::OnFocusChange,
                ..EditorConfig::default()
            },
            language_servers: vec![ServerConfig {
                language: "rust".into(),
                command: "ra".into(),
                args: vec!["-v".into()],
                extensions: vec!["rs".into()],
            }],
            language_server_folders: [("a".into(), true), ("b".into(), false)].into(),
            ..Config::default()
        }
    }

    #[test]
    fn load_missing_is_default() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::load(&tmp.path().join("nope.json")).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn load_garbage_is_an_error_and_keeps_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        for garbage in [
            &b"{{{"[..],
            b"\xff\xfe",
            b"",
            br#"{"providers": ["sk-secret"]}"#,
        ] {
            fs::write(&path, garbage).unwrap();
            let error = Config::load(&path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(!error.to_string().contains("sk-secret"));
            assert_eq!(fs::read(&path).unwrap(), garbage);
        }
        // Not a file at all: there, but it cannot be read.
        assert!(Config::load(tmp.path()).is_err());
    }

    #[test]
    fn load_skips_a_byte_order_mark() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, b"\xef\xbb\xbf{\"dark\": true}").unwrap();
        assert_eq!(Config::load(&path).unwrap().dark, Some(true));
    }

    #[test]
    fn save_load_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("new dir").join("config.json");
        sample().save(&path).unwrap();
        // A second save must replace the existing file.
        sample().save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), sample());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn saved_json_has_no_key_field() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        sample().save(&path).unwrap();
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let mut fields: Vec<_> = json["providers"][0].as_object().unwrap().keys().collect();
        fields.sort();
        assert_eq!(fields, ["base_url", "key_env", "models", "name"]);
        assert!(json.get("key").is_none());
    }

    #[test]
    fn unknown_fields_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{"future": 1, "dark": false}"#).unwrap();
        assert_eq!(Config::load(&path).unwrap().dark, Some(false));
    }

    #[test]
    fn an_old_file_gets_the_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{"dark":true}"#).unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.open_files.is_empty() && config.active_file.is_none());
    }

    #[test]
    fn an_old_config_still_loads() {
        let old = r#"{"providers":[{"name":"A"}],"dark":true,"editor":{"tab_size":2}}"#;
        let config = load(old).unwrap();
        assert!(config.language_servers.is_empty() && config.language_server_folders.is_empty());
        assert!(config.extension_folders.is_empty() && config.disabled_extensions.is_empty());
        assert_eq!((config.providers.len(), config.editor.tab_size), (1, 2));
        // And an entry that says only what it must.
        let own = r#"{"language_servers":[{"command":"x","extensions":["rs"]}]}"#;
        assert_eq!(load(own).unwrap().language_servers[0].command, "x");
    }

    fn load(json: &str) -> io::Result<Config> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, json).unwrap();
        Config::load(&path)
    }

    #[test]
    fn editor_defaults() {
        let want = EditorConfig {
            font_size: 12.0,
            tab_size: 4,
            insert_spaces: true,
            word_wrap: false,
            auto_save: AutoSave::Off,
            auto_save_delay_ms: 1000,
            trim_trailing_whitespace: false,
            insert_final_newline: false,
        };
        assert_eq!(load(r#"{"dark":true}"#).unwrap().editor, want);
        assert_eq!(load(r#"{"editor":{}}"#).unwrap().editor, want);
        let some = r#"{"editor":{"word_wrap":true,"auto_save":"on_focus_change"}}"#;
        let some = load(some).unwrap().editor;
        assert!(some.word_wrap && some.insert_spaces);
        assert_eq!(some.auto_save, AutoSave::OnFocusChange);
    }

    #[test]
    fn editor_values_are_kept_in_range() {
        let editor = |json: &str| load(&format!(r#"{{"editor":{json}}}"#)).unwrap().editor;
        let low = editor(r#"{"font_size":0,"tab_size":0,"auto_save_delay_ms":0}"#);
        assert_eq!(
            (low.font_size, low.tab_size, low.auto_save_delay_ms),
            (8.0, 1, 200)
        );
        let high = editor(r#"{"font_size":500,"tab_size":99,"auto_save_delay_ms":9999999}"#);
        assert_eq!(
            (high.font_size, high.tab_size, high.auto_save_delay_ms),
            (40.0, 16, 60_000)
        );
        assert_eq!(editor(r#"{"font_size":1e300}"#).font_size, 40.0);
        assert_eq!(editor(r#"{"font_size":-1e300}"#).font_size, 8.0);
        let nan = EditorConfig {
            font_size: f32::NAN,
            ..EditorConfig::default()
        };
        assert_eq!(nan.clamped(), EditorConfig::default());
    }

    /// Loads this as `editor` beside a provider, and saves it twice. What was read, and what the
    /// file says then.
    fn load_and_save(editor: Value) -> (Config, Value) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let all = serde_json::json!({
            "providers": [{"name": "A"}], "active": {"provider": "A", "model": "m"},
            "dark": true, "editor": editor,
        });
        fs::write(&path, all.to_string()).unwrap();
        let config = Config::load(&path).unwrap();
        assert_eq!(config.providers[0].name, "A");
        assert!(config.active.is_some() && config.dark == Some(true));
        assert_eq!(fs::read_to_string(&path).unwrap(), all.to_string());
        config.save(&path).unwrap();
        Config::load(&path).unwrap().save(&path).unwrap();
        let mut json: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        (config, json["editor"].take())
    }

    #[test]
    fn a_bad_editor_value_spoils_nothing_and_stays_in_the_file() {
        use serde_json::json;
        let default = EditorConfig::default();
        for (value, tab, delay) in [
            (json!(-1), 1, 200),
            (json!(2.5), 3, 200),
            (json!(4.0), 4, 200),
            (json!(null), 4, 1000),
            (json!("4"), 4, 1000),
            (json!([4]), 4, 1000),
            (json!(1e300), 16, 60_000),
        ] {
            let bad = json!({"tab_size": value, "auto_save_delay_ms": value, "word_wrap": true});
            let (config, file) = load_and_save(bad);
            let got = config.editor;
            assert_eq!(
                (got.tab_size, got.auto_save_delay_ms),
                (tab, delay),
                "{value}"
            );
            assert!(got.word_wrap);
            assert_eq!(file["tab_size"], value);
            assert_eq!(file["auto_save_delay_ms"], value);
        }
        for value in [json!("yes"), json!(null), json!(0)] {
            let (config, file) = load_and_save(json!({
                "insert_spaces": value, "word_wrap": value, "font_size": value,
                "trim_trailing_whitespace": value, "insert_final_newline": value,
            }));
            let font_size = if value == 0 { 8.0 } else { 12.0 };
            assert_eq!(
                config.editor,
                EditorConfig {
                    font_size,
                    ..default
                }
            );
            for key in [
                "insert_spaces",
                "word_wrap",
                "font_size",
                "insert_final_newline",
            ] {
                assert_eq!(file[key], value, "{key}");
            }
        }
        for value in [json!(null), json!(5), json!([])] {
            assert_eq!(load_and_save(value).0.editor, default);
        }
        let (_, file) = load_and_save(json!({"font_size": 13.7, "tab_size": 0}));
        assert_eq!(file["font_size"], 13.7);
    }

    #[test]
    fn a_kept_value_goes_once_its_setting_is_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{"editor":{"font_size":500,"tab_size":0}}"#).unwrap();
        let mut config = Config::load(&path).unwrap();
        let mut set = |size| {
            let changed = config.change_editor(|e| e.font_size = size);
            config.save(&path).unwrap();
            let json: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(json["editor"]["tab_size"], 0);
            (changed, json["editor"]["font_size"].as_f64().unwrap())
        };
        // It counts as 40 already.
        assert_eq!(set(40.0), (false, 500.0));
        assert_eq!(set(14.0), (true, 14.0));
        assert_eq!(set(40.0), (true, 40.0));
    }

    #[test]
    fn an_unknown_auto_save_reads_as_off_and_stays_in_the_file() {
        for value in ["sometimes", "OFF", ""] {
            let (mut config, file) = load_and_save(serde_json::json!({"auto_save": value}));
            assert_eq!(config.editor, EditorConfig::default());
            assert_eq!(file["auto_save"], value);
            assert!(config.change_editor(|e| e.auto_save = AutoSave::AfterDelay));
            assert!(config.editor_kept.is_empty());
        }
    }

    #[test]
    fn only_changes_are_saved() {
        use serde_json::json;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let file = |json: &Value| fs::write(&path, json.to_string()).unwrap();
        let read = || -> Value { serde_json::from_slice(&fs::read(&path).unwrap()).unwrap() };
        let p = |name: &str, url: &str, models: &[&str]| json!({"name": name, "base_url": url, "models": models, "note": "mine"});

        file(
            &json!({"providers": [p("A", "a", &["1"]), p("B", "b", &[]), p("C", "c", &[])],
            "editor": {"font_size": 12}, "myOwnKey": [1]}),
        );
        let was = Config::load(&path).unwrap();
        // Another program: a new provider, one that goes, another address, a model, two settings.
        file(
            &json!({"providers": [p("A", "z", &["1", "2"]), p("B", "b", &[]), p("D", "d", &[])],
            "editor": {"font_size": 12, "tab_size": 2, "own": 1}, "dark": true, "myOwnKey": [2]}),
        );
        let mut is = was.clone();
        assert!(is.change_editor(|e| e.font_size = 20.0));
        is.providers[0].models.push("3".into());
        is.providers.remove(1);
        is.save_changes(&was, &path).unwrap();
        let want = json!({"providers": [p("A", "z", &["1", "3", "2"]), p("D", "d", &[])],
            "editor": {"font_size": 20.0, "tab_size": 2, "own": 1}, "dark": true, "myOwnKey": [2]});
        assert_eq!(read(), want);
        // Nothing new: nothing changes, and what the other took out does not come back.
        is.save_changes(&is, &path).unwrap();
        assert_eq!(read(), want);

        // The tabs go with their folder.
        file(&json!({"last_folder": "theirs", "open_files": ["x"], "active_file": "x"}));
        let mut other = is.clone();
        other.last_folder = Some("ours".into());
        other.save_changes(&is, &path).unwrap();
        assert_eq!(
            read(),
            json!({"last_folder": "ours", "open_files": [], "active_file": null})
        );
    }

    #[test]
    fn an_answer_taken_from_the_file_does_not_come_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let was = Config {
            extension_folders: [("a".into(), true), ("b".into(), true)].into(),
            ..Config::default()
        };
        was.save(&path).unwrap();
        let mut disk = was.clone();
        disk.extension_folders.remove("a");
        disk.extension_folders.insert("theirs".into(), false);
        disk.save(&path).unwrap();
        let mut is = was.clone();
        is.dark = Some(true);
        is.extension_folders.insert("ours".into(), true);
        is.save_changes(&was, &path).unwrap();
        let want = [("b", true), ("ours", true), ("theirs", false)];
        let want = want.map(|(folder, allow)| (folder.to_owned(), allow));
        assert_eq!(Config::load(&path).unwrap().extension_folders, want.into());
    }

    #[test]
    fn a_disable_of_another_window_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let disabled = |ids: &[&str]| Config {
            disabled_extensions: ids.iter().map(|id| (*id).to_owned()).collect(),
            ..Config::default()
        };
        // This window enables one and disables one, the other did so with others.
        let was = disabled(&["me.a", "me.b", "me.c"]);
        disabled(&["me.a", "me.b", "me.theirs"])
            .save(&path)
            .unwrap();
        let is = disabled(&["me.b", "me.c", "me.ours"]);
        is.save_changes(&was, &path).unwrap();
        assert_eq!(
            Config::load(&path).unwrap().disabled_extensions,
            ["me.b", "me.ours", "me.theirs"]
        );
    }

    /// With serde_json's `preserve_order`, which the `extensions` feature of the app turns on, and without.
    #[test]
    fn settings_keep_a_steady_order() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let lines = || -> Vec<String> {
            let text = fs::read_to_string(&path).unwrap();
            text.lines().map(str::to_owned).collect()
        };
        let mut was = sample();
        was.language_server_folders
            .extend([("c".into(), true), ("d".into(), true)]);
        was.save(&path).unwrap();
        let first = lines();

        let was = Config::load(&path).unwrap();
        let mut is = was.clone();
        is.dark = Some(false);
        is.save_changes(&was, &path).unwrap();
        let mut want = first;
        let dark = want.iter_mut().find(|l| l.contains("\"dark\"")).unwrap();
        *dark = dark.replace("true", "false");
        assert_eq!(lines(), want);

        // A key that goes leaves the others where they are.
        let was = is.clone();
        is.language_server_folders.remove("b");
        is.save_changes(&was, &path).unwrap();
        want.retain(|l| l.trim() != "\"b\": false,");
        assert_eq!(lines(), want);
    }

    #[test]
    fn provider_by_name() {
        let config = sample();
        assert_eq!(config.provider("Ollama (local)"), config.providers.get(1));
        assert_eq!(config.provider("nope"), None);
    }

    #[test]
    fn config_path_override() {
        assert_eq!(
            config_path_from(Some("dir".into())),
            Path::new("dir").join("config.json")
        );
        let default = config_path_from(None);
        assert!(default.ends_with("openide/config.json"));
        assert_eq!(config_path_from(Some(String::new())), default);
    }
}
