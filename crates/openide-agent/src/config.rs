//! The provider configuration file. API keys are never stored in it.

use std::fs;
use std::io::{self, Write};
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
        serde_json::from_slice(json).map_err(|e| {
            // Not serde's own words: they can quote a value, and a key may have been put there.
            let at = format!("not valid at line {}, column {}", e.line(), e.column());
            io::Error::new(io::ErrorKind::InvalidData, at)
        })
    }

    /// Writes pretty JSON to a temp file, then renames it over `path`.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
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
