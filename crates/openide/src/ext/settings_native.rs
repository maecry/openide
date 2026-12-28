//! The settings that extensions see: the defaults of VS Code and of the extensions, over them those of our own
//! editor, and over all what is in `User/settings.json`. Nothing of a folder counts yet, and nothing is written there.
//!
//! The crate would read and write that file itself, but without a limit, and with one name for the temporary file of
//! all windows. So it is told that there are no files, and gets what is in this one.

use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use config::json::{ParseOptions, Segment, parse};
use config::json_edit::{apply_edits, set_property};
use config::model::{ParseFilter, is_override_key, merge_changes, parse_raw};
use config::registry::{Registry, Scope};
use config::service::{Settings, UserFiles, formatting_options};
use exthost::extension_management::write_whole;
use exthost::main_thread_configuration::{MainThreadConfiguration, changed_args};
use exthost::rpc::Arg;
use exthost::scan::ScannedExtension;
use openide_agent::config::{AutoSave, EditorConfig};
use serde_json::{Map, Value, json};

/// Of the file, in bytes.
const MAX_FILE: usize = 4 * 1024 * 1024;
/// The crate compares each name with each other.
const MAX_NAMES: usize = 10_000;
/// Of the name of a setting, in bytes. Each `.` in it is an object in another, and what goes through them calls itself.
pub const MAX_NAME: usize = 1000;
const NO_WORKSPACE: &str = "OpenIDE does not keep settings for a workspace yet.";

pub struct UserSettings {
    all: MainThreadConfiguration,
    file: PathBuf,
    extensions: Vec<(String, Arc<Value>)>,
    /// What was wrong with the file as it was last read.
    wrong: Option<String>,
}

impl UserSettings {
    /// `data` is the folder `extensions-data`. Nothing is in it before `read`.
    pub fn new(data: &Path, extensions: &[ScannedExtension]) -> UserSettings {
        let none = UserFiles {
            settings: PathBuf::new(),
            tasks: PathBuf::new(),
            mcp: PathBuf::new(),
            default_settings: None,
        };
        let all = Settings::load_with_profile(Registry::default(), PathBuf::new(), none, None);
        let extensions = extensions.iter();
        UserSettings {
            all: MainThreadConfiguration::new(Arc::new(Mutex::new(all)), false),
            file: data.join("User").join("settings.json"),
            extensions: extensions
                .map(|e| (e.id.clone(), e.description.clone()))
                .collect(),
            wrong: None,
        }
    }

    /// The same settings, for the session to tell them at the start.
    pub fn shared(&self) -> MainThreadConfiguration {
        MainThreadConfiguration::new(self.all.settings.clone(), false)
    }

    /// Reads the file again. What the host is to be told, if anything changed, and what is wrong with the file, if
    /// that is new.
    pub fn read(&mut self, editor: &EditorConfig) -> (Option<Vec<Value>>, Option<String>) {
        let own = json!({ "contributes": { "configurationDefaults": editor_defaults(editor) } });
        let extensions = self.extensions.iter();
        let mut described: Vec<_> = extensions.map(|(id, m)| (id.as_str(), &**m)).collect();
        // The last one counts.
        described.push(("openide.settings", &own));
        let registry = Registry::with_extensions(&described);

        let (user, wrong) = match read_file(&self.file).and_then(|text| check(&text)) {
            Ok(user) => (user, None),
            Err(why) => (Map::new(), Some(why)),
        };
        let mut all = self.all.settings.lock().unwrap();
        let defaults = all.set_registry(registry);
        let user = parse_raw(user, None, &ParseFilter::default()).0;
        let user = all.configuration.compare_and_update_local_user(user);
        let change = merge_changes(&[defaults, user]);
        let told = (!change.keys.is_empty()).then(|| changed_args(&all, false, &change));
        let new = wrong.as_ref().filter(|_| wrong != self.wrong);
        let line = new.map(|why| format!("{} counts as empty: {why}", self.file.display()));
        self.wrong = wrong;
        (told, line)
    }

    /// What `$updateConfigurationOption` and `$removeConfigurationOption` ask for. Gives what the host is to be told
    /// before the answer.
    pub fn update(&mut self, method: &str, args: &[Arg]) -> Result<Option<Vec<Value>>, String> {
        let request = self.all.write_request(method, args);
        // All three are this file.
        if !matches!(request["target"].as_u64(), Some(1..=3)) {
            return Err(NO_WORKSPACE.into());
        }
        let key = request["key"].as_str().unwrap_or_default();
        let value = request.get("value");
        let languages = request["overrideIdentifiers"].as_array();
        let languages = languages.into_iter().flatten().filter_map(Value::as_str);
        let language: String = languages.map(|id| format!("[{id}]")).collect();
        let mut all = self.all.settings.lock().unwrap();
        let scope = all.registry.property(key).map(|p| p.scope);
        if value.is_some() && scope.is_none() && !is_override_key(key) {
            return Err(format!(
                "Unable to write to User Settings because {key} is not a registered configuration."
            ));
        }
        if !language.is_empty() && scope != Some(Scope::LanguageOverridable) {
            return Err(format!(
                "Unable to write to Language Settings because {key} is not a resource language setting."
            ));
        }

        let failed = |why: String| format!("Unable to write the settings of extensions: {why}");
        // Another window may have written there.
        let text = read_file(&self.file).map_err(failed)?;
        check(&text).map_err(failed)?;
        let path = [language, key.to_owned()].into_iter();
        let path: Vec<_> = path.filter(|p| !p.is_empty()).map(Segment::Key).collect();
        let options = formatting_options(&text, &all.configuration, &self.file);
        let new = apply_edits(&text, &set_property(&text, &path, value, &options));
        let user = check(&new).map_err(failed)?;
        if new != text {
            // The file itself, if this is a link.
            let real = self.file.canonicalize();
            let real = real.unwrap_or_else(|_| self.file.clone());
            let folder = real.parent().unwrap_or(Path::new(""));
            fs::create_dir_all(folder).map_err(|e| failed(e.to_string()))?;
            write_whole(&real, &new).map_err(|e| failed(format!("{e:#}")))?;
        }
        self.wrong = None;
        let user = parse_raw(user, None, &ParseFilter::default()).0;
        let change = all.configuration.compare_and_update_local_user(user);
        Ok((!change.keys.is_empty()).then(|| changed_args(&all, false, &change)))
    }
}

/// What the user chose for our editor, by VS Code's names. Nothing else of `config.json` goes to an extension.
fn editor_defaults(e: &EditorConfig) -> Value {
    json!({
        // As the settings file has it: an `f32` would become 13.699999809.
        "editor.fontSize": json!(e)["font_size"],
        "editor.tabSize": e.tab_size,
        "editor.insertSpaces": e.insert_spaces,
        "editor.wordWrap": if e.word_wrap { "on" } else { "off" },
        "files.autoSave": match e.auto_save {
            AutoSave::Off => "off",
            AutoSave::AfterDelay => "afterDelay",
            AutoSave::OnFocusChange => "onFocusChange",
        },
        "files.autoSaveDelay": e.auto_save_delay_ms,
        "files.trimTrailingWhitespace": e.trim_trailing_whitespace,
        "files.insertFinalNewline": e.insert_final_newline,
    })
}

/// Empty if there is none.
fn read_file(file: &Path) -> Result<String, String> {
    let mut bytes = Vec::new();
    // One more than `check` takes.
    let most = MAX_FILE as u64 + 1;
    match File::open(file).and_then(|file| file.take(most).read_to_end(&mut bytes)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(format!("it cannot be read: {e}")),
        Ok(_) if bytes.len() > MAX_FILE => Err(too_large()),
        Ok(_) => String::from_utf8(bytes).map_err(|_| "it is not UTF-8 text".into()),
    }
}

fn too_large() -> String {
    format!("it is larger than {} MB", MAX_FILE / 1024 / 1024)
}

/// The settings in a text that the crates can take. Comments are allowed, and an empty one.
fn check(text: &str) -> Result<Map<String, Value>, String> {
    if text.len() > MAX_FILE {
        return Err(too_large());
    }
    let mut errors = Vec::new();
    let options = ParseOptions {
        allow_empty_content: true,
        ..ParseOptions::default()
    };
    // It stops at 128 values in each other.
    let all = parse(text, &mut errors, options);
    if let Some(error) = errors.first() {
        let before = &text.as_bytes()[..error.offset.min(text.len())];
        let line = before.iter().filter(|b| **b == b'\n').count() + 1;
        return Err(format!("line {line} is not valid JSON"));
    }
    let all = match all {
        None => Map::new(),
        Some(Value::Object(all)) => all,
        Some(_) => return Err("it holds no JSON object".into()),
    };
    let blocks = all.iter().filter(|(key, _)| is_override_key(key));
    let blocks = blocks.filter_map(|(_, block)| block.as_object());
    let names = all.keys().chain(blocks.flat_map(Map::keys));
    if names.clone().count() > MAX_NAMES {
        return Err(format!("it holds more than {MAX_NAMES} settings"));
    }
    if names.clone().any(|name| name.len() > MAX_NAME) {
        return Err("the name of a setting is too long".into());
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const UPDATE: &str = "$updateConfigurationOption";
    const REMOVE: &str = "$removeConfigurationOption";

    /// With one extension that has the setting `a.b`.
    fn settings() -> (TempDir, UserSettings) {
        config::registry::use_stable_quality();
        let dir = tempfile::tempdir().unwrap();
        let properties = json!({ "a.b": { "type": "number", "default": 1 } });
        let one = ScannedExtension {
            id: "me.first".into(),
            location: dir.path().into(),
            description: Arc::new(
                json!({ "contributes": { "configuration": { "properties": properties } } }),
            ),
        };
        let mut s = UserSettings::new(dir.path(), &[one]);
        assert_eq!(s.read(&EditorConfig::default()).1, None);
        (dir, s)
    }

    fn put(s: &UserSettings, text: impl AsRef<[u8]>) {
        fs::create_dir_all(s.file.parent().unwrap()).unwrap();
        fs::write(&s.file, text).unwrap();
    }

    fn on_disk(s: &UserSettings) -> String {
        fs::read_to_string(&s.file).unwrap()
    }

    fn update(s: &mut UserSettings, key: &str, value: Value) -> Result<Option<Vec<Value>>, String> {
        s.update(UPDATE, &[json!(2), json!(key), value].map(Arg::Json))
    }

    fn user(s: &UserSettings) -> Value {
        s.all.configuration_data()["userLocal"]["contents"].take()
    }

    #[test]
    fn the_editors_settings_by_their_names() {
        let editor = EditorConfig {
            font_size: 13.7,
            tab_size: 2,
            insert_spaces: false,
            word_wrap: true,
            auto_save: AutoSave::OnFocusChange,
            auto_save_delay_ms: 500,
            trim_trailing_whitespace: true,
            insert_final_newline: true,
        };
        let wanted = json!({
            "editor.fontSize": 13.7,
            "editor.tabSize": 2,
            "editor.insertSpaces": false,
            "editor.wordWrap": "on",
            "files.autoSave": "onFocusChange",
            "files.autoSaveDelay": 500,
            "files.trimTrailingWhitespace": true,
            "files.insertFinalNewline": true,
        });
        assert_eq!(editor_defaults(&editor), wanted);
        // The registry lets each of them through.
        let (_dir, mut s) = settings();
        let (told, _) = s.read(&editor);
        let mut changed: Vec<_> = told.unwrap()[1]["keys"].as_array().unwrap().clone();
        changed.sort_by_key(Value::to_string);
        let mut keys: Vec<_> = wanted.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(json!(changed), json!(keys));
        let all = s.all.settings.lock().unwrap();
        for (key, value) in wanted.as_object().unwrap() {
            let now = all.get_value(Some(key), &Default::default());
            assert_eq!(now.as_ref(), Some(value), "{key}");
        }
    }

    #[test]
    fn what_no_text_may_hold() {
        let deep = "[".repeat(100_000);
        let long = format!("{{\"{}\": 1}}", "a.".repeat(1_000_000));
        let in_block = format!("{{\"[x]\": {{\"{}\": 1}}}}", "a.".repeat(1000));
        let names: Vec<_> = (0..=MAX_NAMES).map(|i| format!("\"n{i}\":1")).collect();
        let many = format!("{{{}}}", names.join(","));
        let large = format!("{{}}{}", " ".repeat(MAX_FILE));
        let (_dir, mut s) = settings();
        for (bad, why) in [
            ("{\"a.b\": 5,\n\"c\": ", "line 2 is not valid JSON"),
            (&deep, "line 1 is not valid JSON"),
            ("[1]", "no JSON object"),
            (&long, "too long"),
            (&in_block, "too long"),
            (&many, "more than 10000"),
            (&large, "larger than 4 MB"),
        ] {
            put(&s, "{\"a.b\": 5}");
            s.read(&EditorConfig::default());
            assert_eq!(user(&s), json!({ "a": { "b": 5 } }));
            put(&s, bad);
            let (told, line) = s.read(&EditorConfig::default());
            assert_eq!(told.unwrap()[1]["keys"], json!(["a.b"]));
            assert!(line.as_ref().unwrap().contains(why), "{line:?}");
            assert_eq!(user(&s), json!({}));
            // It is said once, and nobody writes over it.
            assert_eq!(s.read(&EditorConfig::default()), (None, None));
            assert!(update(&mut s, "a.b", json!(2)).unwrap_err().contains(why));
            assert!(on_disk(&s) == bad);
        }
        put(&s, b"\xff\xfe{}");
        let (_, line) = s.read(&EditorConfig::default());
        assert!(line.unwrap().contains("UTF-8"));
        // The longest name there may be, which is 500 objects in each other, with the deepest value.
        let name = "a.".repeat(MAX_NAME / 2);
        put(
            &s,
            format!("{{\"{name}\": {}{}}}", "[".repeat(120), "]".repeat(120)),
        );
        let (told, line) = s.read(&EditorConfig::default());
        assert_eq!(
            (told.unwrap()[1]["keys"][0].as_str(), line),
            (Some(&name[..]), None)
        );
    }

    #[test]
    fn an_update_leaves_the_rest_of_the_file() {
        let (_dir, mut s) = settings();
        let told = update(&mut s, "a.b", json!(2)).unwrap().unwrap();
        assert_eq!(told[1]["keys"], json!(["a.b"]));
        assert_eq!(told[0]["userLocal"]["contents"], json!({ "a": { "b": 2 } }));
        assert_eq!(
            serde_json::from_str::<Value>(&on_disk(&s)).unwrap(),
            json!({ "a.b": 2 })
        );
        assert!(update(&mut s, "a.b", json!(2)).unwrap().is_none());
        // Another window wrote there since: that stays, and counts here from now on.
        put(
            &s,
            "{\n  // mine\n  \"editor.tabSize\": 3,\n  \"a.b\": 4,\n}\n",
        );
        let told = update(&mut s, "a.b", json!(5)).unwrap().unwrap();
        assert_eq!(told[1]["keys"].as_array().unwrap().len(), 2);
        assert_eq!(
            on_disk(&s),
            "{\n  // mine\n  \"editor.tabSize\": 3,\n  \"a.b\": 5,\n}\n"
        );
        let remove = [json!(2), json!("a.b")].map(Arg::Json);
        s.update(REMOVE, &remove).unwrap().unwrap();
        assert_eq!(user(&s), json!({ "editor": { "tabSize": 3 } }));
        assert!(on_disk(&s).contains("// mine"));
        // For one language.
        let language = json!({ "overrideIdentifier": "python" });
        let of = |key: &str| {
            [
                json!(2),
                json!(key),
                json!(8),
                language.clone(),
                json!(true),
            ]
            .map(Arg::Json)
        };
        s.update(UPDATE, &of("editor.tabSize")).unwrap().unwrap();
        assert_eq!(user(&s)["[python]"], json!({ "editor.tabSize": 8 }));
        assert!(
            s.update(UPDATE, &of("a.b"))
                .unwrap_err()
                .contains("not a resource language")
        );
        // Nothing else is beside the file.
        let beside = fs::read_dir(s.file.parent().unwrap()).unwrap();
        assert_eq!(beside.count(), 1);
    }

    #[test]
    fn what_an_update_may_not_do() {
        let (_dir, mut s) = settings();
        assert!(
            update(&mut s, "no.such", json!(1))
                .unwrap_err()
                .contains("not a registered")
        );
        // Also what the crate would write into files of their own, and what names no setting.
        for key in ["tasks", "tasks.x", "mcp.x", "launch.x", ""] {
            assert!(update(&mut s, key, json!(1)).is_err(), "{key}");
        }
        assert!(s.update(UPDATE, &[]).is_err());
        for target in [
            json!(null),
            json!(4),
            json!(5),
            json!(6),
            json!(7),
            json!(8),
            json!(9),
            json!("x"),
        ] {
            let args = [target, json!("a.b"), json!(1)].map(Arg::Json);
            assert_eq!(s.update(UPDATE, &args).unwrap_err(), NO_WORKSPACE);
        }
        assert!(!s.file.exists());
        // Together they would be more than what can be read again.
        put(&s, format!("{{}}//{}", "x".repeat(MAX_FILE - 12)));
        let why = update(&mut s, "a.b", json!("x".repeat(100))).unwrap_err();
        assert!(why.contains("larger than 4 MB"), "{why}");
        assert_eq!(on_disk(&s).len(), MAX_FILE - 8);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_stays_one() {
        let (dir, mut s) = settings();
        let real = dir.path().join("real.json");
        fs::write(&real, "{}").unwrap();
        fs::create_dir_all(s.file.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &s.file).unwrap();
        update(&mut s, "a.b", json!(2)).unwrap();
        assert!(s.file.is_symlink() && fs::read_to_string(&real).unwrap().contains("a.b"));
    }
}
