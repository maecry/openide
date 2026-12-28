//! Reads, unpacks and removes extensions with RSCode's crates. A package is what somebody else made, and
//! other programs can write in the folder: nothing here is taken as it is.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::Arc;

use exthost::extension_management::{UserExtensions, write_whole};
use exthost::extension_validator::{is_engine_valid, validate_extension_manifest};
use exthost::scan::scan_extension;
use exthost::zip::{Archive, Entry, MAX_ENTRIES};
use openide_agent::workspace::valid_name;
use serde_json::{Map, Value, json};

use super::DATA;
use super::runtime::VSCODE;
use super::settings_native::MAX_NAME as MAX_SETTING;
use super::store::{Contributed, Done, Installed, Job, Package};
use crate::agent_panel::visible;

const MB: u64 = 1024 * 1024;
const MAX_PACKAGE: u64 = 200 * MB;
const MAX_UNPACKED: u64 = 1024 * MB;
/// Of folders in each other, with the file.
const MAX_DEPTH: usize = 64;
/// Of each JSON file, and of what translating puts into a manifest.
const MAX_JSON: u64 = 4 * MB;
const MAX_INSTALLED: usize = 200;
const MAX_COMMANDS: usize = 1000;
/// Of the extensions that one names as needed.
const MAX_NEEDS: usize = 100;
/// Of the id of a command, in bytes.
const MAX_ID: usize = 256;
/// Of a publisher, a name or a version.
const MAX_PART: usize = 128;
/// Characters shown of a name or a title, and of a longer text.
const MAX_NAME: usize = 200;
const MAX_TEXT: usize = 500;

/// The crate ends the name of a folder like this before it deletes it.
const DELETED: &str = ".vsctmp";
/// Logs of so many runs of the app stay.
const KEPT_LOGS: usize = 10;
/// In the folder with the logs of one run. Locked while a host writes there.
const IN_USE: &str = ".in-use";
const DAMAGED: &str = "The package is damaged.";

/// `dir` is the folder `extensions`.
pub fn run(dir: &Path, job: Job) -> Done {
    match job {
        Job::List => Done::Listed(guarded(|| list(dir))),
        Job::Check(file) => Done::Checked(guarded(|| check(&file).map(Box::new))),
        Job::Install(package) => Done::Changed(guarded(|| install(dir, *package))),
        Job::Uninstall(id) => Done::Changed(guarded(|| uninstall(dir, &id))),
    }
}

/// Deletes the folders of what was uninstalled or replaced, and what an install left that did not
/// come to its end. For the start of the app, before it runs a host. The host of another window may
/// still run what goes here.
pub fn clean_up(dir: &Path) {
    guarded(|| clear(dir)).ok();
    clear_logs(&dir.with_file_name(DATA).join("logs"));
}

/// Deletes the logs of earlier runs but the newest, and none that a host still writes.
fn clear_logs(logs: &Path) {
    let children = fs::read_dir(logs).into_iter().flatten().flatten();
    // Named by the crate: 20261229T004700. Not through a link.
    let is_run = |name: &str| {
        let mut time = name.bytes().enumerate();
        name.len() == 15
            && time.all(|(i, b)| {
                if i == 8 {
                    b == b'T'
                } else {
                    b.is_ascii_digit()
                }
            })
    };
    let runs = children.filter(|c| c.file_type().is_ok_and(|t| t.is_dir()));
    let runs = runs.filter(|c| c.file_name().to_str().is_some_and(is_run));
    let mut runs: Vec<PathBuf> = runs.map(|c| c.path()).collect();
    runs.sort();
    runs.truncate(runs.len().saturating_sub(KEPT_LOGS));
    for run in runs {
        // One that cannot be opened may be in use.
        let free = match File::open(run.join(IN_USE)) {
            Ok(file) => file.try_lock().is_ok(),
            Err(e) => e.kind() == ErrorKind::NotFound,
        };
        if free {
            fs::remove_dir_all(run).ok(); // the next start tries again
        }
    }
}

/// Keeps `clear_logs` of another window from this folder while the file is open. Two windows of one second share it.
pub fn hold_logs(run: &Path) -> Option<File> {
    fs::create_dir_all(run).ok()?;
    let file = File::create(run.join(IN_USE)).ok()?;
    file.try_lock_shared().ok()?;
    Some(file)
}

/// Not the crate's own: that one deletes what a mark names although it is listed, if only in other
/// letters.
fn clear(dir: &Path) -> Result<(), String> {
    // With it nobody is unpacking now.
    let _lock = lock(dir)?;
    // While nobody knows what is listed, nothing goes.
    let entries = entries(dir)?;
    let listed = entries
        .iter()
        .filter_map(|e| e["relativeLocation"].as_str());
    let listed: HashSet<_> = listed.map(str::to_lowercase).collect();
    let listed = |name: &str| listed.contains(&name.to_lowercase());

    let file = dir.join(".obsolete");
    let marks = read(&file, MAX_JSON)?.unwrap_or_default();
    let mut marks: Map<String, Value> = serde_json::from_slice(&marks).unwrap_or_default();
    let count = marks.len();
    marks.retain(|name, _| {
        let folder = dir.join(name);
        // First another name: that fails, and leaves all of it, while a program in there runs.
        let goes = is_name(name) && !listed(name) && folder.is_dir();
        goes && fs::rename(&folder, dir.join(format!("{name}{DELETED}"))).is_err()
    });
    if marks.len() != count {
        write_whole(&file, &Value::Object(marks).to_string()).map_err(why)?;
    }

    for child in fs::read_dir(dir).map_err(|e| e.to_string())?.flatten() {
        let name = child.file_name().to_string_lossy().into_owned();
        if (name.ends_with(DELETED) || is_half_done(&name)) && !listed(&name) {
            let path = child.path();
            // Not through a link.
            let gone = match path.is_dir() {
                true => fs::remove_dir_all(path),
                false => fs::remove_file(path),
            };
            gone.ok(); // the next start tries again
        }
    }
    Ok(())
}

/// Whether the crate names what it is writing like this: the process and the time, 16 digits, in hex.
fn is_half_done(name: &str) -> bool {
    let digits = name.strip_prefix('.').unwrap_or_default();
    digits.len() > 16 && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Held while something is changed. It ends with the file, also if the app is stopped.
fn lock(dir: &Path) -> Result<File, String> {
    // Windows locks no file that is open only to append.
    let mut open = File::options();
    let file = open
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(".lock"));
    let failed = |e| format!("The extensions cannot be locked: {e}");
    let file = file.map_err(failed)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err("Another window is changing the extensions. Try again.".into())
        }
        Err(TryLockError::Error(e)) => Err(failed(e)),
    }
}

/// The crates index and `expect` in places. The error is one line, fit to be shown.
fn guarded<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let done = catch_unwind(AssertUnwindSafe(work));
    done.unwrap_or_else(|_| Err(DAMAGED.into()))
        .map_err(|why| line(&why, MAX_TEXT))
}

fn why(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// The first `max` characters as one line.
fn line(text: &str, max: usize) -> String {
    let start: String = text.chars().take(max).collect();
    let words: Vec<_> = start.split_whitespace().collect();
    visible(&words.join(" ")).chars().take(max).collect()
}

fn user(dir: &Path) -> UserExtensions {
    UserExtensions::new(dir.to_owned(), VSCODE)
}

/// `None` if there is no such file.
fn read(path: &Path, max: u64) -> Result<Option<Vec<u8>>, String> {
    let mut bytes = Vec::new();
    let read = File::open(path).and_then(|file| file.take(max + 1).read_to_end(&mut bytes));
    match read {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{} cannot be read: {e}", path.display())),
        Ok(_) if bytes.len() as u64 > max => Err(too_large(&path.display().to_string(), max)),
        Ok(_) => Ok(Some(bytes)),
    }
}

fn too_large(name: &str, max: u64) -> String {
    format!("{name} is larger than {} MB.", max / MB)
}

/// Whether this is the name of one thing in a folder, and of nothing elsewhere.
fn is_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['/', '\\']) && valid_name(OsStr::new(name))
}

// ---- What is installed ----

/// The crate's own `scan` takes every folder for installed if there is no `extensions.json`, and
/// follows an entry anywhere on the disk.
fn entries(dir: &Path) -> Result<Vec<Value>, String> {
    // An empty file is a broken one: we write `[]`.
    let Some(text) = read(&dir.join("extensions.json"), MAX_JSON)? else {
        return Ok(Vec::new());
    };
    let list = serde_json::from_slice(&text);
    list.map_err(|_| "The list of extensions, extensions.json, cannot be read.".into())
}

/// The folder of an entry, if it is one in `extensions`.
fn place(entry: &Value) -> Option<&str> {
    let name = entry["relativeLocation"].as_str();
    name.filter(|name| is_name(name))
}

fn list(dir: &Path) -> Result<(Vec<Installed>, Vec<String>), String> {
    let (mut all, mut left_out) = (Vec::<Installed>::new(), Vec::new());
    let entries = entries(dir)?;
    for entry in entries.iter().take(MAX_INSTALLED) {
        match guarded(|| installed(dir, entry)) {
            Ok(one) if all.iter().any(|other| other.id == one.id) => {
                left_out.push(format!("{}: It is in extensions.json twice.", one.id));
            }
            Ok(one) => all.push(one),
            Err(why) => {
                let id = entry["identifier"]["id"].as_str().unwrap_or("An entry");
                left_out.push(format!("{}: {why}", line(id, MAX_NAME)));
            }
        }
    }
    if let more @ 1.. = entries.len().saturating_sub(MAX_INSTALLED) {
        left_out.push(format!("{more} more than {MAX_INSTALLED} are left out."));
    }
    Ok((all, left_out))
}

fn installed(dir: &Path, entry: &Value) -> Result<Installed, String> {
    let name = place(entry).ok_or("It does not name a folder in extensions.")?;
    let folder = dir.join(name);
    let real = |path: &Path| path.canonicalize().map_err(|e| format!("{name}: {e}"));
    if real(&folder)?.parent() != Some(&real(dir)?) {
        return Err(format!("{name} leads out of the folder extensions."));
    }
    // Before the crate reads them without a limit.
    manifest(|file| read(&folder.join(file), MAX_JSON))?;
    let mut scanned = scan_extension(&folder, false).map_err(why)?;
    let id = scanned.id.to_lowercase();
    if entry["identifier"]["id"].as_str().map(str::to_lowercase) != Some(id.clone()) {
        return Err(format!("{name} holds {id}."));
    }
    if let Some(all) = Arc::make_mut(&mut scanned.description).as_object_mut() {
        all.remove("__metadata");
        // Not through the crate's `ProposedApi`, which leaves all of it to an extension that has the
        // name of one of Microsoft's.
        if all.contains_key("enabledApiProposals") {
            all.insert("enabledApiProposals".into(), json!([]));
        }
    }
    let manifest = scanned.description.clone();
    let text = |key: &str, max| line(manifest[key].as_str().unwrap_or_default(), max);
    Ok(Installed {
        id,
        name: shown_name(&manifest),
        version: text("version", MAX_PART),
        publisher: text("publisher", MAX_PART),
        about: text("description", MAX_TEXT),
        folder,
        has_code: scanned.has_code(),
        needs: needs(&manifest),
        commands: commands(&manifest),
        manifest,
    })
}

fn shown_name(manifest: &Value) -> String {
    let name = |key: &str| line(manifest[key].as_str().unwrap_or_default(), MAX_NAME);
    Some(name("displayName"))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| name("name"))
}

fn needs(manifest: &Value) -> Vec<String> {
    let all = manifest["extensionDependencies"].as_array();
    let ids = all.into_iter().flatten().filter_map(Value::as_str);
    let ids = ids.map(|id| line(id, MAX_NAME).to_lowercase());
    ids.filter(|id| !id.is_empty()).take(MAX_NEEDS).collect()
}

fn commands(manifest: &Value) -> Vec<Contributed> {
    let all = &manifest["contributes"]["commands"];
    // One alone needs no list.
    let all = all.as_array().map_or(slice::from_ref(all), Vec::as_slice);
    let text = |v: &Value| line(v.as_str().or(v["value"].as_str()).unwrap_or(""), MAX_NAME);
    let command = |c: &Value| {
        let id = c["command"].as_str();
        let id = id.filter(|id| !id.is_empty() && id.len() <= MAX_ID)?;
        let (category, mut title) = (text(&c["category"]), text(&c["title"]));
        if title.is_empty() {
            return None;
        }
        if !category.is_empty() {
            title = line(&format!("{category}: {title}"), MAX_NAME);
        }
        let id = id.to_owned();
        Some(Contributed { id, title })
    };
    all.iter().take(MAX_COMMANDS).filter_map(command).collect()
}

// ---- A manifest ----

/// As it is in the file, and translated. `read` gives a file beside it, within `MAX_JSON`.
fn manifest(
    read: impl Fn(&str) -> Result<Option<Vec<u8>>, String>,
) -> Result<(Value, Value), String> {
    let text = read("package.json")?.ok_or("It has no package.json.")?;
    let raw = serde_json::from_slice(&text).map_err(|_| "Its package.json is not valid JSON.")?;
    sound(&raw)?;
    // The files that the crate takes for English, which is what it is told.
    let mut words = Map::new();
    for file in ["package.nls.json", "package.nls.en.json"] {
        let more = read(file)?.and_then(|text| serde_json::from_slice(&text).ok());
        let Some(Value::Object(more)) = more else {
            break;
        };
        words.extend(more);
    }
    let mut shown = raw.clone();
    if !translate(&mut shown, &words, &mut (MAX_JSON as usize)) {
        return Err("Its translations are too long.".into());
    }
    // The crate translates every text, also the name of the program.
    sound(&shown)?;
    Ok((raw, shown))
}

/// Puts the words in as the crate does, which has no limit. False once they are longer than `room`.
fn translate(value: &mut Value, words: &Map<String, Value>, room: &mut usize) -> bool {
    match value {
        Value::String(text) => {
            let key = text.strip_prefix('%').and_then(|t| t.strip_suffix('%'));
            let word = key.and_then(|key| words.get(key));
            let word = word.and_then(|word| word.as_str().or(word["message"].as_str()));
            if let Some(word) = word {
                let Some(left) = room.checked_sub(word.len()) else {
                    return false;
                };
                *room = left;
                *text = word.to_owned();
            }
            true
        }
        Value::Array(all) => all.iter_mut().all(|v| translate(v, words, room)),
        Value::Object(all) => all.values_mut().all(|v| translate(v, words, room)),
        _ => true,
    }
}

/// Whether a key anywhere in it is longer than a setting's may be.
fn has_long_name(value: &Value) -> bool {
    match value {
        Value::Array(all) => all.iter().any(has_long_name),
        Value::Object(all) => all
            .iter()
            .any(|(key, value)| key.len() > MAX_SETTING || has_long_name(value)),
        _ => false,
    }
}

/// Whether we take an extension with this manifest.
fn sound(manifest: &Value) -> Result<(), String> {
    let part = |key: &str| {
        let text = manifest[key].as_str().unwrap_or_default();
        let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        let good = !text.is_empty() && text.len() <= MAX_PART && text.chars().all(fits);
        let wrong = || format!("Its {key} is missing or not one that can be used.");
        good.then_some(text).ok_or_else(wrong)
    };
    let id = format!("{}.{}", part("publisher")?, part("name")?);
    if let Some(engine) = manifest["engines"]["vscode"].as_str()
        && !is_engine_valid(engine, VSCODE, None)
    {
        let engine = line(engine, 50);
        return Err(format!(
            "It needs VS Code {engine}. OpenIDE runs extensions for {VSCODE}."
        ));
    }
    validate_extension_manifest(VSCODE, None, manifest, false)?;
    let contributes = &manifest["contributes"];
    if ["configuration", "configurationDefaults"].map(|part| has_long_name(&contributes[part]))
        != [false; 2]
    {
        return Err("The name of a setting is too long.".into());
    }
    let version = manifest["version"].as_str().unwrap_or_default();
    // The name of its folder. The crate has rules of its own for that too.
    let folder = format!("{id}-{version}");
    let odd = folder.starts_with('.') || folder.contains("..");
    if odd || version.len() > MAX_PART || version.contains(char::is_whitespace) || !is_name(&folder)
    {
        return Err("Its version or name is not one that can be used.".into());
    }
    if let Some(main) = manifest["main"].as_str()
        && (main.contains(':')
            || main.starts_with(['/', '\\'])
            || main.split(['/', '\\']).any(|part| part == ".."))
    {
        return Err("Its program is outside its folder.".into());
    }
    if manifest.get("rscodeWasm").is_some() {
        return Err("It is made for RSCode.".into());
    }
    // The crate writes into it.
    if manifest.get("__metadata").is_some_and(|v| !v.is_object()) {
        return Err(DAMAGED.into());
    }
    Ok(())
}

// ---- Packages ----

fn check(file: &Path) -> Result<Package, String> {
    let bytes = read(file, MAX_PACKAGE)?.ok_or("The file is not there.")?;
    let archive = Archive::open(bytes).map_err(|e| format!("Not a VSIX file: {e:#}"))?;
    names_and_sizes(&archive.entries)?;
    let (raw, shown) = manifest(|name| {
        // In other letters it would be the same file once unpacked.
        let name = format!("extension/{name}");
        let same = |e: &&Entry| e.name.eq_ignore_ascii_case(&name);
        let Some(entry) = archive.entries.iter().find(same) else {
            return Ok(None);
        };
        if entry.size() as u64 > MAX_JSON {
            return Err(too_large(&name, MAX_JSON));
        }
        archive.read(entry).map(Some).map_err(why)
    })?;
    let text = |key: &str| shown[key].as_str().unwrap_or_default().to_owned();
    // As the crate makes it, which does not translate it.
    let id = |key: &str| raw[key].as_str().unwrap_or_default().to_lowercase();
    Ok(Package {
        id: format!("{}.{}", id("publisher"), id("name")),
        name: shown_name(&shown),
        version: line(&text("version"), MAX_PART),
        publisher: text("publisher"),
        is_pack: (raw["extensionPack"].as_array()).is_some_and(|all| !all.is_empty()),
        archive: Box::new((archive, raw)),
    })
}

/// Looks at all of it before a byte is written.
fn names_and_sizes(entries: &[Entry]) -> Result<(), String> {
    let sum = |size: fn(&Entry) -> usize| {
        let sizes = entries.iter().map(|e| size(e) as u64);
        sizes.fold(0, u64::saturating_add)
    };
    if sum(Entry::size) > MAX_UNPACKED {
        return Err("The package is larger than 1 GB once unpacked.".into());
    }
    // More than the file has: many entries that share their data, each of which takes its time.
    if sum(Entry::compressed_size) > MAX_PACKAGE {
        return Err("The package holds more than 200 MB of packed files.".into());
    }
    let mut seen = HashSet::with_capacity(entries.len());
    for entry in entries {
        let name = entry.name.strip_suffix('/').unwrap_or(&entry.name);
        if name.contains(':') || !name.split('/').all(is_name) {
            return Err(format!("The package holds a file with a bad name: {name}"));
        }
        let small = name.to_lowercase();
        if small == "extension/extension.toml" {
            return Err("The package is one for Zed.".into());
        }
        // Whatever calls itself for each level must not come to the end of the stack.
        if name.split('/').count() > MAX_DEPTH {
            return Err("The package holds folders too deep in each other.".into());
        }
        if !seen.insert(small) {
            return Err(format!("The package holds a file twice: {name}"));
        }
    }
    // With the folders that are only in the name of a file.
    let mut all: HashSet<&str> = seen.iter().map(String::as_str).collect();
    for mut name in seen.iter().map(String::as_str) {
        while let Some((folder, _)) = name.rsplit_once('/')
            && all.insert(folder)
        {
            name = folder;
        }
        if all.len() > MAX_ENTRIES {
            return Err("The package holds more than 50,000 files and folders.".into());
        }
    }
    Ok(())
}

// ---- Changes ----

fn install(dir: &Path, package: Package) -> Result<Vec<Installed>, String> {
    let archive = package.archive.downcast::<(Archive, Value)>();
    let (archive, manifest) = *archive.map_err(|_| DAMAGED)?;
    let (_lock, others) = before_change(dir, &package.id)?;
    if others >= MAX_INSTALLED {
        return Err(format!(
            "{MAX_INSTALLED} extensions are installed. Uninstall one first."
        ));
    }
    let done = user(dir).install_archive(&archive, &manifest);
    done.map_err(why)?;
    Ok(list(dir)?.0)
}

fn uninstall(dir: &Path, id: &str) -> Result<Vec<Installed>, String> {
    let _lock = before_change(dir, id)?;
    user(dir).uninstall(id).map_err(why)?;
    Ok(list(dir)?.0)
}

/// Makes the list ready for the crate. Gives the lock, to be held until all is done, and how many
/// others are in the list.
fn before_change(dir: &Path, id: &str) -> Result<(File, usize), String> {
    fs::create_dir_all(dir).map_err(|e| format!("{} cannot be made: {e}", dir.display()))?;
    let lock = lock(dir)?;
    let file = dir.join("extensions.json");
    // Without a list the crate would take in every folder that is there.
    let there = file.try_exists();
    if !there.map_err(|e| format!("{} cannot be read: {e}", file.display()))? {
        write_whole(&file, "[]").map_err(why)?;
    }
    let entries = entries(dir)?;
    let same = |entry: &&Value| {
        let other = entry["identifier"]["id"].as_str();
        other.is_some_and(|other| other.eq_ignore_ascii_case(id))
    };
    // The crate looks at what the old entry names, and a look at a path of another computer sends
    // the user's credentials there.
    if entries.iter().filter(same).any(|e| place(e).is_none()) {
        return Err(format!(
            "extensions.json names a folder elsewhere for {id}."
        ));
    }
    Ok((lock, entries.iter().filter(|e| !same(e)).count()))
}
