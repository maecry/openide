//! The provider configuration file. API keys are never stored in it.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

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
}

impl Config {
    /// A missing file gives the default. After an error the caller must not `save` over the file,
    /// which is still there with everything in it.
    pub fn load(path: &Path) -> io::Result<Config> {
        let bytes = match fs::read(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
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
        if let Ok(Value::Object(mut all)) = serde_json::from_slice(json)
            && let Some(Value::Object(read)) = all.remove("editor")
        {
            let odd = |(key, v): &(String, Value)| used.get(key).is_some_and(|used| used != v);
            config.editor_kept = read.into_iter().filter(odd).collect();
        }
        Ok(config)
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

    /// Writes pretty JSON to a temp file, then renames it over `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = Config::temp(path);
        let mut file = fs::File::create(&tmp)?;
        let json = if self.editor_kept.is_empty() {
            serde_json::to_vec_pretty(self)?
        } else {
            let mut json = serde_json::to_value(self)?;
            for (key, value) in &self.editor_kept {
                json["editor"][key] = value.clone();
            }
            serde_json::to_vec_pretty(&json)?
        };
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, path)
    }

    pub fn provider(&self, name: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.name == name)
    }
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
