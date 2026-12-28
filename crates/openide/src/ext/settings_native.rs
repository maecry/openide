//! The settings that extensions see: the defaults of VS Code and of the extensions, over them those of our own
//! editor, and over all what is in `User/settings.json`. Nothing of a folder counts yet, and nothing is written there.
//!
//! The crate would read and write that file itself, but without a limit, and with one name for the temporary file of
//! all windows. So it is told that there are no files, and gets what is in this one.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use config::configuration::Configuration;
use config::json::{NodeType, ParseOptions, Segment, parse, parse_tree};
use config::json_edit::{apply_edits, set_property};
use config::model::{
    Change, ConfigurationModel, ParseFilter, get_configuration_value, is_override_key, parse_raw,
};
use config::registry::{Registry, Scope};
use config::service::{Settings, UserFiles, formatting_options};
use exthost::main_thread_configuration::{MainThreadConfiguration, changed_args};
use exthost::rpc::Arg;
use exthost::scan::ScannedExtension;
use openide_agent::config::{AutoSave, EditorConfig};
use serde_json::{Map, Value, json};

use crate::bulk::{SYSTEM, System, damage, stamp_of, write_doc};

/// Of the file, in bytes.
const MAX_FILE: usize = 4 * 1024 * 1024;
/// Of the name of a setting, in bytes.
const MAX_NAME: usize = 1000;
/// Dots in such a name: each part is an object in another, which takes some 500 bytes.
const MAX_DOTS: usize = 32;
const NO_WORKSPACE: &str = "OpenIDE does not keep settings for a workspace yet.";

/// How many names of settings there may still be. The crate compares some of them with each other.
#[derive(Clone, Copy)]
struct Room {
    names: usize,
    /// What is between the dots of all names, for each language that a block is for.
    parts: usize,
    /// In names such as `[python]`.
    languages: usize,
}

const IN_FILE: Room = Room {
    names: 10_000,
    parts: 50_000,
    languages: 2000,
};
/// Of one extension.
const IN_MANIFEST: Room = Room {
    names: 1000,
    parts: 5000,
    languages: 2000,
};
/// What all extensions together set of the settings of others.
const IN_DEFAULTS: Room = Room {
    names: 5000,
    parts: 50_000,
    languages: 2000,
};

impl Room {
    fn take(&mut self, name: &str, times: usize) -> Result<(), String> {
        let dots = name.matches('.').count();
        if name.len() > MAX_NAME || dots > MAX_DOTS {
            return Err("the name of a setting is too long".into());
        }
        let left = |has: usize, takes: usize| {
            let left = has.checked_sub(takes);
            left.ok_or("it holds more settings than OpenIDE takes")
        };
        *self = Room {
            names: left(self.names, 1)?,
            parts: left(self.parts, (dots + 1) * times)?,
            languages: left(self.languages, languages(name))?,
        };
        Ok(())
    }

    /// A setting, or a block of them for languages.
    fn take_with(&mut self, name: &str, value: &Value) -> Result<(), String> {
        self.take(name, 1)?;
        let block = value.as_object().filter(|_| is_override_key(name));
        let mut inner = block.into_iter().flat_map(Map::keys);
        inner.try_for_each(|inner| self.take(inner, languages(name)))
    }
}

fn languages(name: &str) -> usize {
    match is_override_key(name) {
        true => name.matches('[').count(),
        false => 0,
    }
}

pub struct UserSettings {
    all: MainThreadConfiguration,
    file: PathBuf,
    /// What was wrong with the file as it was last read.
    wrong: Option<String>,
    /// What a write left beside the file, or did to it, for the user.
    pub kept: Vec<String>,
    system: System,
}

impl UserSettings {
    /// `data` is the folder `extensions-data`. Also gives lines for the log.
    pub fn new(
        data: &Path,
        extensions: &[ScannedExtension],
        editor: &EditorConfig,
    ) -> (UserSettings, Vec<String>) {
        let mut lines = Vec::new();
        let mut room = IN_DEFAULTS;
        let mut described = Vec::new();
        for e in extensions {
            let (manifest, left) = settings_of(&e.description, &mut room);
            if left > 0 {
                let id = &e.id;
                lines.push(format!(
                    "{id}: {left} of its settings are left out, as they are too many or their names too long"
                ));
            }
            described.push((e.id.as_str(), manifest));
        }
        let described: Vec<_> = described.iter().map(|(id, m)| (*id, m)).collect();
        let none = UserFiles {
            settings: PathBuf::new(),
            tasks: PathBuf::new(),
            mcp: PathBuf::new(),
            default_settings: None,
        };
        let registry = Registry::with_extensions(&described);
        let all = Settings::load_with_profile(registry, PathBuf::new(), none, None);
        let mut settings = UserSettings {
            all: MainThreadConfiguration::new(Arc::new(Mutex::new(all)), false),
            file: data.join("User").join("settings.json"),
            wrong: None,
            kept: Vec::new(),
            system: SYSTEM,
        };
        lines.extend(settings.read(editor).1);
        (settings, lines)
    }

    /// The same settings, for the session to tell them at the start.
    pub fn shared(&self) -> MainThreadConfiguration {
        MainThreadConfiguration::new(self.all.settings.clone(), false)
    }

    /// Reads the file again. What the host is to be told, if anything changed, and what is wrong with the file, if
    /// that is new.
    pub fn read(&mut self, editor: &EditorConfig) -> (Option<Vec<Value>>, Option<String>) {
        let (user, wrong) = match read_file(&self.file).and_then(|text| check(&text)) {
            Ok(user) => (user, None),
            Err(why) => (Map::new(), Some(why)),
        };
        let mut all = self.all.settings.lock().unwrap();
        let mut change = set_editor(&mut all.configuration, editor);
        let user = set_user(&mut all.configuration, user);
        let new = user.keys.into_iter().filter(|k| !change.keys.contains(k));
        let new: Vec<_> = new.collect();
        change.keys.extend(new);
        change.overrides = user.overrides;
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
        if is_override_key(key) && value.is_some_and(|v| !v.is_object()) {
            return Err(format!(
                "Unable to write to User Settings because {key} takes an object of settings."
            ));
        }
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
        let path: Vec<_> = match language.is_empty() {
            true => vec![key],
            false => vec![&language, key],
        };
        let (mut tries, mut is_made) = (0, false);
        let user = loop {
            tries += 1;
            // Before the reading: what another window writes after this must not be lost.
            let stamp = stamp_of(&self.file).ok();
            let text = read_file(&self.file).map_err(failed)?;
            let edited = edit(&text, &path, value, &all.configuration, &self.file);
            let (new, user) = edited.map_err(failed)?;
            if new == text {
                break user;
            }
            let written = match stamp {
                Some(_) => write_doc(
                    &self.system,
                    &self.file,
                    new.as_bytes(),
                    stamp,
                    &mut self.kept,
                ),
                // An empty one is as good as none, and has a stamp.
                None if is_made => Err(std::io::Error::other("it is gone again")),
                None => {
                    let folder = self.file.parent().unwrap_or(Path::new(""));
                    let made = fs::create_dir_all(folder);
                    match made.and_then(|()| File::create_new(&self.file)) {
                        Ok(_) => {
                            is_made = true;
                            tries -= 1;
                            continue;
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match written {
                Ok(()) => break user,
                // Once more, over what another window wrote.
                Err(e)
                    if tries == 1 && damage(&e).is_none() && stamp_of(&self.file).ok() != stamp => {
                }
                Err(e) => {
                    if damage(&e).is_some() {
                        let file = self.file.display();
                        self.kept.push(format!("Could not write {file}: {e}."));
                    }
                    return Err(failed(e.to_string()));
                }
            }
        };
        self.wrong = None;
        let change = set_user(&mut all.configuration, user);
        Ok((!change.keys.is_empty()).then(|| changed_args(&all, false, &change)))
    }
}

/// The text with the setting written or, without a value, taken out, and what is in it then. A removal can take the
/// comments beside the setting along: the crate cuts from the setting before it, or up to the one after it.
fn edit(
    text: &str,
    path: &[&str],
    value: Option<&Value>,
    configuration: &Configuration,
    file: &Path,
) -> Result<(String, Map<String, Value>), String> {
    check(text)?;
    let at: Vec<_> = path.iter().map(|p| Segment::Key((*p).into())).collect();
    if let [language, _] = &at[..] {
        // In the tree, as the crate looks for it, and panics at anything else.
        let tree = parse_tree(text, &mut Vec::new(), ParseOptions::default());
        let block = tree.find(tree.root, std::slice::from_ref(language));
        if block.is_some_and(|block| tree.node(block).kind != NodeType::Object) {
            return Err(format!("{} is not an object", path[0]));
        }
    }
    let options = formatting_options(text, configuration, file);
    let new = apply_edits(text, &set_property(text, &at, value, &options));
    let user = check(&new)?;
    // The first one was changed, and the last one counts. The value goes through the same reading, which may round.
    let wanted =
        value.and_then(|v| parse(&v.to_string(), &mut Vec::new(), ParseOptions::default()));
    let now = match path {
        [language, key] => user.get(*language).and_then(|block| block.get(key)),
        _ => user.get(path[0]),
    };
    if now != wanted.as_ref() {
        return Err(format!("{} is in it twice", path.join(" or ")));
    }
    Ok((new, user))
}

/// Our own values take the place of those defaults, whatever an extension says of them.
fn set_editor(configuration: &mut Configuration, editor: &EditorConfig) -> Change {
    let mut change = Change::default();
    let own = editor_defaults(editor);
    for (key, value) in own.as_object().into_iter().flatten() {
        if configuration.defaults.get_value(Some(key)).as_ref() != Some(value) {
            configuration.defaults.set_value(key, value.clone());
            change.keys.push(key.clone());
        }
    }
    configuration.layers_changed();
    change
}

fn set_user(configuration: &mut Configuration, user: Map<String, Value>) -> Change {
    let user = parse_raw(user, None, &ParseFilter::default()).0;
    let change = changed(&configuration.local_user, &user);
    configuration.local_user = user;
    configuration.layers_changed();
    change
}

/// As the crate's `compare`, which looks each name up in a list.
fn changed(from: &ConfigurationModel, to: &ConfigurationModel) -> Change {
    type Names<'a> = (Vec<&'a String>, &'a Map<String, Value>);
    fn names((old, was): Names, (new, is): Names) -> Vec<String> {
        let had: HashSet<_> = old.iter().copied().collect();
        let mut seen = HashSet::new();
        let added = new.into_iter().filter(|name| !had.contains(name));
        let value = get_configuration_value;
        let other = old.iter().copied();
        let other = other.filter(|name| value(was, name) != value(is, name));
        let all = added.chain(other).filter(|name| seen.insert(*name));
        all.cloned().collect()
    }
    let mut overrides = Vec::new();
    let mut languages = from.all_override_identifiers();
    languages.extend(to.all_override_identifiers());
    let mut seen = HashSet::new();
    languages.retain(|id| seen.insert(id.clone()));
    for id in languages {
        let [old, new] = [from, to].map(|model| {
            let blocks = model.overrides.iter();
            let blocks = blocks.filter(|o| o.identifiers.contains(&id));
            let keys: Vec<_> = blocks.flat_map(|o| &o.keys).collect();
            let contents = model.get_override_value(None, &id);
            (keys, contents.unwrap_or_else(|| json!({})))
        });
        let none = Map::new();
        let [old, new] = [&old, &new].map(|(k, c)| (k.clone(), c.as_object().unwrap_or(&none)));
        let keys = names(old, new);
        if !keys.is_empty() {
            overrides.push((id, keys));
        }
    }
    let [from, to] = [from, to].map(|m| (m.keys.iter().collect(), &m.contents));
    Change {
        keys: names(from, to),
        overrides,
    }
}

/// What the registry has to know of a manifest, and how many settings are left out. `room` is for what it sets of
/// the settings of others.
fn settings_of(manifest: &Value, room: &mut Room) -> (Value, usize) {
    // All else in a schema is for a page of settings, and can be long.
    const PARTS: [&str; 5] = [
        "type",
        "default",
        "scope",
        "included",
        "disallowConfigurationDefault",
    ];
    let (mut own, mut left) = (IN_MANIFEST, 0);
    let contributes = &manifest["contributes"];
    let mut properties = Map::new();
    // In their order: the first of one name counts.
    let mut nodes = vec![&contributes["configuration"]];
    while let Some(node) = nodes.pop() {
        if let Some(all) = node.as_array().or(node["allOf"].as_array()) {
            nodes.extend(all.iter().rev());
        }
        for (name, schema) in node["properties"].as_object().into_iter().flatten() {
            let Some(schema) = schema.as_object() else {
                continue;
            };
            if properties.contains_key(name) {
                continue;
            }
            if own.take(name, 1).is_err() {
                left += 1;
                continue;
            }
            let parts = PARTS.iter();
            let parts = parts.filter_map(|p| Some(((*p).to_owned(), schema.get(*p)?.clone())));
            properties.insert(name.clone(), Value::Object(parts.collect()));
        }
    }
    let mut defaults = Map::new();
    let all = contributes["configurationDefaults"].as_object();
    for (name, value) in all.into_iter().flatten() {
        let mut after = (own, *room);
        let taken = after.0.take_with(name, value);
        if taken.and_then(|()| after.1.take_with(name, value)).is_ok() {
            (own, *room) = after;
            defaults.insert(name.clone(), value.clone());
        } else {
            left += 1;
        }
    }
    let settings =
        json!({ "configuration": { "properties": properties }, "configurationDefaults": defaults });
    (json!({ "contributes": settings }), left)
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

/// The settings in a text, if they are ones that the crate can take. Comments are allowed, and an empty one.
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
    let mut room = IN_FILE;
    all.iter()
        .try_for_each(|(name, value)| room.take_with(name, value))?;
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
        let (s, lines) = UserSettings::new(dir.path(), &[one], &EditorConfig::default());
        assert!(lines.is_empty(), "{lines:?}");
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
        let names: Vec<_> = (0..=IN_FILE.names).map(|i| format!("\"n{i}\":1")).collect();
        let many = format!("{{{}}}", names.join(","));
        let large = format!("{{}}{}", " ".repeat(MAX_FILE));
        let (_dir, mut s) = settings();
        for (bad, why) in [
            ("{\"a.b\": 5,\n\"c\": ", "line 2 is not valid JSON"),
            (&deep, "line 1 is not valid JSON"),
            ("[1]", "no JSON object"),
            (&long, "too long"),
            (&in_block, "too long"),
            (&many, "more settings than"),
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
        // The longest name there may be, with the deepest value.
        let name = format!("a{}", ".a".repeat(MAX_DOTS));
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

    #[test]
    fn what_another_window_writes_meanwhile_stays() {
        thread_local! {
            static LEFT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        /// Another window is faster, so often.
        fn faster(path: &Path, _: &Path) -> std::io::Result<()> {
            let left = LEFT.get();
            if left > 0 {
                LEFT.set(left - 1);
                fs::write(path, format!("{{\"editor.tabSize\": {}}}", left * 100))?;
            }
            Ok(())
        }
        for (times, is_written) in [(1, true), (2, false)] {
            let (_dir, mut s) = settings();
            s.system = System {
                copy_rights: faster,
                ..SYSTEM
            };
            put(&s, "{}");
            LEFT.set(times);
            let done = update(&mut s, "a.b", json!(2));
            assert_eq!(done.is_ok(), is_written, "{done:?}");
            let mut wanted = json!({ "editor.tabSize": 100 });
            if is_written {
                wanted["a.b"] = json!(2);
            }
            assert_eq!(check(&on_disk(&s)), Ok(wanted.as_object().unwrap().clone()));
            assert_eq!(fs::read_dir(s.file.parent().unwrap()).unwrap().count(), 1);
        }
    }

    #[test]
    fn the_user_hears_of_a_damaged_file() {
        let (_dir, mut s) = settings();
        put(&s, "{}");
        s.system = System {
            copy_rights: |_, _| Err(ErrorKind::PermissionDenied.into()),
            fill: |file, bytes| {
                std::io::Write::write_all(file, &bytes[..1])?;
                Err(ErrorKind::StorageFull.into())
            },
            ..SYSTEM
        };
        let why = update(&mut s, "a.b", json!(2)).unwrap_err();
        assert!(why.contains("may be damaged now"), "{why}");
        assert_eq!(on_disk(&s), "{");
        assert_eq!(s.kept.len(), 1);
        let file = s.file.display().to_string();
        assert!(s.kept[0].contains(&file) && s.kept[0].ends_with("may be damaged now."));
    }

    #[test]
    fn a_manifest_gives_no_more_than_a_thousand() {
        let set = |n: usize| json!({ "type": "number", "default": n, "description": "x" });
        let some = |from: usize, to: usize| {
            let all = (from..to).map(|i| (format!("s.n{i}"), set(i)));
            json!({ "properties": all.collect::<Map<_, _>>() })
        };
        let long = format!("a{}", ".a".repeat(MAX_DOTS + 1));
        let mut first = some(0, 600);
        first["properties"][&long] = set(1);
        first["allOf"] = json!([some(600, 700)]);
        let one =
            json!({ "contributes": { "configuration": [first, some(700, 1100), some(0, 3)] } });
        let (taken, left) = settings_of(&one, &mut IN_DEFAULTS.clone());
        let taken = taken["contributes"]["configuration"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!((taken.len(), left), (1000, 101));
        assert_eq!(taken["s.n999"], json!({ "type": "number", "default": 999 }));
        // Of what they set of others there is a limit for all together, and a block is taken whole or not.
        let block: Map<_, _> = (0..900).map(|i| (format!("n{i}"), json!(i))).collect();
        let one = json!({ "contributes": { "configurationDefaults": { "[a]": block, "b": 1 } } });
        let mut room = IN_DEFAULTS;
        let left: Vec<_> = (0..7).map(|_| settings_of(&one, &mut room).1).collect();
        assert_eq!(left, [0, 0, 0, 0, 0, 1, 1]);

        let (dir, _) = settings();
        let odd = ScannedExtension {
            id: "me.odd".into(),
            location: dir.path().into(),
            description: Arc::new(json!({ "contributes": { "configuration": some(0, 1003) } })),
        };
        let (_, lines) = UserSettings::new(dir.path(), &[odd], &EditorConfig::default());
        assert!(
            lines.len() == 1 && lines[0].starts_with("me.odd: 3 of its settings"),
            "{lines:?}"
        );
    }

    /// The most there may be: 200 extensions with 1,000 settings each. `--nocapture` tells the times. Fewer in a debug
    /// build, where it would take the time of tests that have a limit.
    #[test]
    fn many_settings_take_little_time() {
        let (dir, _) = settings();
        let count = if cfg!(debug_assertions) { 20 } else { 200 };
        let one = |e: usize| {
            let all =
                (0..1000).map(|i| (format!("e{e}.group{}.n{i}", i % 9), json!({ "default": i })));
            let all: Map<_, _> = all.collect();
            ScannedExtension {
                id: format!("me.e{e}"),
                location: dir.path().into(),
                description: Arc::new(
                    json!({ "contributes": { "configuration": { "properties": all } } }),
                ),
            }
        };
        let all: Vec<_> = (0..count).map(one).collect();
        let begin = std::time::Instant::now();
        let (mut s, lines) = UserSettings::new(dir.path(), &all, &EditorConfig::default());
        let told = s.shared().configuration_data();
        println!("start: {} ms", begin.elapsed().as_millis());
        let last = &told["defaults"]["contents"][format!("e{}", count - 1)];
        assert!(lines.is_empty() && last["group0"]["n999"] == 999);
        let editor = EditorConfig {
            tab_size: 7,
            ..EditorConfig::default()
        };
        let change = std::time::Instant::now();
        assert_eq!(
            s.read(&editor).0.unwrap()[1]["keys"],
            json!(["editor.tabSize"])
        );
        println!(
            "a change of the editor: {} ms",
            change.elapsed().as_millis()
        );
        let change = std::time::Instant::now();
        update(&mut s, "e7.group0.n0", json!(1)).unwrap().unwrap();
        println!("an update: {} ms", change.elapsed().as_millis());
        // A full file, each of whose settings changes.
        for n in [1, 2] {
            let all = (0..IN_FILE.names).map(|i| format!("\"x.n{i}\": {n}"));
            put(&s, format!("{{{}}}", all.collect::<Vec<_>>().join(",")));
            let change = std::time::Instant::now();
            let told = s.read(&editor).0.unwrap();
            println!("a full file: {} ms", change.elapsed().as_millis());
            assert!(told[1]["keys"].as_array().unwrap().len() >= IN_FILE.names);
        }
        assert!(begin.elapsed().as_secs() < 40, "{:?}", begin.elapsed());
    }

    #[test]
    fn a_language_takes_only_an_object() {
        let (_dir, mut s) = settings();
        let language = json!({ "overrideIdentifier": "python" });
        let of = [
            json!(2),
            json!("editor.tabSize"),
            json!(8),
            language,
            json!(true),
        ]
        .map(Arg::Json);
        // The first one is edited, and the last one counts.
        for bad in ["{\"[python]\": 5}", "{\"[python]\": [], \"[python]\": {}}"] {
            put(&s, bad);
            let why = s.update(UPDATE, &of).unwrap_err();
            assert!(why.contains("[python] is not an object"), "{why}");
            let remove = [&of[..2], &of[3..]].concat();
            assert!(s.update(REMOVE, &remove).is_err());
            assert_eq!(on_disk(&s), bad);
        }
        put(&s, "{}");
        for bad in [json!(5), json!([]), Value::Null] {
            assert!(update(&mut s, "[python]", bad).is_err());
        }
        assert_eq!(on_disk(&s), "{}");
        update(&mut s, "[python]", json!({ "editor.tabSize": 2 })).unwrap();
        s.update(UPDATE, &of).unwrap();
        assert_eq!(user(&s)["[python]"], json!({ "editor.tabSize": 8 }));
    }

    #[test]
    fn a_name_that_is_there_twice() {
        let (_dir, mut s) = settings();
        let twice = "{\"a.b\": 1, \"a.b\": 2}";
        put(&s, twice);
        let why = update(&mut s, "a.b", json!(3)).unwrap_err();
        assert!(why.contains("a.b is in it twice"), "{why}");
        let remove = [json!(2), json!("a.b")].map(Arg::Json);
        assert!(s.update(REMOVE, &remove).is_err());
        assert_eq!(on_disk(&s), twice);
        // A number that has no exact form is no other one.
        put(&s, "{}");
        for n in [
            0.1 + 0.2,
            1e300,
            1.0,
            f64::MIN_POSITIVE,
            123_456_789.123_456_79,
        ] {
            update(&mut s, "a.b", json!(n)).unwrap();
        }
    }

    #[test]
    fn dots_do_not_fill_the_memory() {
        let (_dir, mut s) = settings();
        let most = format!("a{}", ".a".repeat(MAX_DOTS));
        put(&s, format!("{{\"{most}\": 1}}"));
        assert_eq!(s.read(&EditorConfig::default()).1, None);
        put(&s, format!("{{\"{most}.a\": 1}}"));
        assert!(
            s.read(&EditorConfig::default())
                .1
                .unwrap()
                .contains("too long")
        );
        put(&s, "{}");
        s.read(&EditorConfig::default());
        let block = json!({ format!("{most}.a"): 1 });
        assert!(
            update(&mut s, "[x]", block)
                .unwrap_err()
                .contains("too long")
        );
        // Each may be there, but not all of them, and a block counts for each of its languages.
        let names = |n: usize| {
            let names = (0..n).map(|i| format!("\"{i}{}\": 1", ".a".repeat(MAX_DOTS)));
            names.collect::<Vec<_>>().join(",")
        };
        let languages = "[a]".repeat(100);
        for (text, fits) in [
            (format!("{{{}}}", names(1000)), true),
            (format!("{{{}}}", names(2000)), false),
            (format!("{{\"[a]\": {{{}}}}}", names(20)), true),
            (format!("{{\"{languages}\": {{{}}}}}", names(20)), false),
        ] {
            put(&s, text);
            let (_, wrong) = s.read(&EditorConfig::default());
            assert_eq!(wrong.is_none(), fits, "{wrong:?}");
            put(&s, "{}");
            s.read(&EditorConfig::default());
        }
    }

    #[cfg(windows)]
    #[test]
    fn an_update_keeps_the_rights_and_the_streams() {
        use std::os::windows::fs::OpenOptionsExt;
        let icacls = |path: &Path, change: &[&str]| {
            let out = std::process::Command::new("icacls")
                .arg(path)
                .args(change)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let (_dir, mut s) = settings();
        put(&s, "{}");
        let grant = format!("{}:F", std::env::var("USERNAME").unwrap());
        icacls(&s.file, &["/inheritance:r", "/grant:r", &grant]);
        let mut note = s.file.clone().into_os_string();
        note.push(":note");
        fs::write(&note, "mine").unwrap();
        let before = icacls(&s.file, &[]);
        update(&mut s, "a.b", json!(2)).unwrap();
        assert_eq!(icacls(&s.file, &[]), before);
        assert_eq!(fs::read_to_string(&note).unwrap(), "mine");
        // A program that lets nobody replace it.
        let mut options = File::options();
        let held = options.read(true).share_mode(1 | 2).open(&s.file).unwrap();
        update(&mut s, "a.b", json!(3)).unwrap();
        drop(held);
        assert!(on_disk(&s).contains('3'));
        assert_eq!(icacls(&s.file, &[]), before);
        let beside = fs::read_dir(s.file.parent().unwrap()).unwrap();
        assert_eq!(beside.count(), 1);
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
