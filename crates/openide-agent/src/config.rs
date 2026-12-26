//! The provider configuration file. API keys are never stored in it.

use std::fs;
use std::io::{self, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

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
#[serde(default)]
pub struct EditorConfig {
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

    /// For the file: the numbers that were `read` out of range stay there until they are changed.
    fn with_unchanged(mut self, read: EditorConfig) -> EditorConfig {
        let used = read.clamped();
        if self.font_size == used.font_size {
            // JSON has no infinity, which a number too large for an `f32` becomes.
            self.font_size = read.font_size.clamp(f32::MIN, f32::MAX);
        }
        if self.tab_size == used.tab_size {
            self.tab_size = read.tab_size;
        }
        if self.auto_save_delay_ms == used.auto_save_delay_ms {
            self.auto_save_delay_ms = read.auto_save_delay_ms;
        }
        self
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub providers: Vec<Provider>,
    pub active: Option<ActiveModel>,
    pub dark: Option<bool>,
    pub last_folder: Option<PathBuf>,
    /// The tabs of `last_folder` when the window was last closed. Empty while it is open.
    pub open_files: Vec<PathBuf>,
    pub active_file: Option<PathBuf>,
    pub editor: EditorConfig,
    /// `editor` as the file had it, if a number there was out of range.
    #[serde(skip)]
    pub editor_read: Option<EditorConfig>,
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
        let read = config.editor;
        config.editor = read.clamped();
        config.editor_read = (config.editor != read).then_some(read);
        Ok(config)
    }

    /// Writes pretty JSON to a temp file, then renames it over `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)?;
        let json = match self.editor_read {
            Some(read) => serde_json::to_vec_pretty(&Config {
                editor: self.editor.with_unchanged(read),
                ..self.clone()
            }),
            None => serde_json::to_vec_pretty(self),
        };
        file.write_all(&json?)?;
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

    #[test]
    fn a_value_out_of_range_stays_in_the_file_until_it_is_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{"editor":{"font_size":500,"tab_size":0}}"#).unwrap();
        let on_disk = || {
            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            json["editor"].clone()
        };
        let mut config = Config::load(&path).unwrap();
        config.save(&path).unwrap();
        assert_eq!(on_disk()["font_size"], 500.0);
        assert_eq!(on_disk()["tab_size"], 0);
        config.editor.font_size = 14.0;
        config.save(&path).unwrap();
        assert_eq!(on_disk()["font_size"], 14.0);
        assert_eq!(on_disk()["tab_size"], 0);
        assert_eq!(Config::load(&path).unwrap().editor.tab_size, 1);
        // Too large even for an `f32`: what is written must be a number that can be read again.
        fs::write(&path, r#"{"editor":{"font_size":1e300}}"#).unwrap();
        Config::load(&path).unwrap().save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().editor.font_size, 40.0);
    }

    #[test]
    fn an_unknown_auto_save_is_an_error_and_keeps_the_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let text = r#"{"editor":{"auto_save":"sometimes"}}"#;
        fs::write(&path, text).unwrap();
        assert!(Config::load(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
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
