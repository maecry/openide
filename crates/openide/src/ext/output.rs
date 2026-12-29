//! What the extension host has for the Output panel: its log, and the channels that extensions make. The text of those
//! is in files, which the host writes.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use openide_agent::workspace::valid_name;
use serde_json::{Value, json};

use super::services::Missing;
use crate::agent_panel::visible;
use crate::app::{EDITOR, Ide, Panel};
use crate::bulk::is_behind_link;
use crate::lsp::Room;
use crate::lsp::transport::short;
use crate::output::{self, EXTENSIONS};
use crate::problems::below;
use crate::save::same_file;

/// What is shown of a channel's file, from its end, in bytes.
const MAX_FILE: u64 = 256 * 1024;
const MAX_CHANNELS: usize = 100;
/// Of the path of a channel's file, in bytes, and of its parts below the folder for logs.
const MAX_PATH: usize = 1024;
const MAX_PARTS: usize = 32;
/// How many extensions that did not start one notice names.
const MAX_NAMED: usize = 3;
/// What is compared of an error, in bytes.
const MAX_ERROR: usize = 4 * 1024;
/// Begins the id of each channel, before its number.
const ID: &str = "ext-output-";
/// Of a text for the log, in bytes: with what a terminal would take for colours.
/// More than twice what the room takes of one.
const MAX_SEEN: usize = 32 * 1024;
/// Characters of a channel's name.
const MAX_NAME: usize = 100;
/// From the news of a text until it is read: more may follow, and it may not be in the file yet.
const SOON: Duration = Duration::from_millis(100);
/// If there was nothing new by then, it is looked at once more.
const LATER: Duration = Duration::from_secs(1);

/// A read that takes longer does not come back, or too late.
const STUCK: Duration = Duration::from_secs(10);
/// So many of them, and then no other starts: each holds a thread.
const MAX_STUCK: usize = 3;

/// All but `failed` belongs to one host.
pub struct Channels {
    all: Vec<Source>,
    /// How many there ever were.
    made: u64,
    /// The channel that the host takes for the visible one, by its name for it. It tells of new text only for that.
    told: Option<String>,
    /// How much of the log a pump still takes.
    pub room: Room,
    missing: Missing,
    /// The last failure of an extension that runs: the host tells it again, without the extension.
    told_error: Option<String>,
    /// The id and version of the extensions whose failure the user was told.
    pub failed: HashSet<(String, String)>,
    /// The lines of the notice about them, more than it shows.
    failures: Vec<String>,
    /// The number and the start of the reads that have not ended. One file at a time, for all channels: each read lays
    /// out up to 256 kB. Only one that is stuck does not hold up the next.
    reading: Vec<(u64, Instant)>,
    /// The number of the last one.
    last_read: u64,
    reads: (Sender<Found>, Receiver<Found>),
}

/// Where the text of a channel comes from.
struct Source {
    /// Of the channel in `Output`.
    id: String,
    /// What the host calls it.
    named: String,
    file: PathBuf,
    /// A log has a time before each entry, which the places that the host counts leave out, and starts a new file
    /// when it is full.
    is_log: bool,
    /// The text begins here in the file.
    from: u64,
    /// It begins where the file ends at the next read.
    skip: bool,
    /// Where the file ended when it was read last.
    end: Option<u64>,
    due: Option<Instant>,
    /// Whether to look once more if a read finds nothing new.
    again: bool,
    /// Goes up as `from` or `skip` change: a read from before does not count.
    changes: u32,
}

struct Found {
    number: u64,
    id: String,
    changes: u32,
    lines: Vec<String>,
    from: u64,
    /// `None` if it could not be read.
    end: Option<u64>,
}

impl Default for Channels {
    fn default() -> Channels {
        Channels {
            all: Vec::new(),
            made: 0,
            told: None,
            room: Room::new(),
            missing: Missing::default(),
            told_error: None,
            failed: HashSet::new(),
            failures: Vec::new(),
            reading: Vec::new(),
            last_read: 0,
            reads: channel(),
        }
    }
}

impl Channels {
    fn named(&mut self, name: &Value) -> Option<&mut Source> {
        let name = name.as_str()?;
        self.all.iter_mut().find(|s| s.named == name)
    }
}

impl Source {
    fn read_at(&mut self, at: Instant) {
        self.due = Some(self.due.map_or(at, |due| due.min(at)));
        self.again = true;
    }
}

impl Ide {
    /// For the click on what the status bar says of extensions.
    pub fn show_extension_log(&mut self) {
        self.show_output(Some(EXTENSIONS));
    }

    // ---- The log ----

    /// Adds to the channel of the extension host, as long as this pump has room. `who` begins the first line and is
    /// fit to be shown.
    pub fn log_host(&mut self, who: &str, said: &str, error: bool) {
        // Once it is full it only counts them.
        let full = self.ext.channels.room.left_out() > 0;
        let said = if full { "" } else { said };
        let start = &said[..said.floor_char_boundary(MAX_SEEN)];
        let mut text = output::without_codes(start);
        self.ext.channels.room.charge(start.len() - text.len());
        if start.len() < said.len() && text.len() < MAX_SEEN / 2 {
            // Else the room would not see that it was cut, maybe in a login.
            let words = text.rfind(char::is_whitespace).unwrap_or(0);
            text.to_mut().truncate(words);
        }
        if let Some(said) = self.ext.channels.room.take("", &text) {
            let log = self.output.log(EXTENSIONS);
            log.push_clean(who, &said, error);
        }
    }

    /// The end of a pump.
    pub fn close_host_log(&mut self) {
        let room = std::mem::replace(&mut self.ext.channels.room, Room::new());
        if room.left_out() > 0 {
            let said = format!("{} messages of extensions were left out.", room.left_out());
            self.output.log(EXTENSIONS).push(&said, false);
        }
    }

    /// A call that the app should answer and cannot yet.
    pub fn log_missing(&mut self, service: &str, method: &str) {
        if let Some(said) = self.ext.channels.missing.note(service, method) {
            self.log_host("", &said, false);
        }
    }

    /// `entry` is what `native::console` made.
    pub fn log_console(&mut self, entry: &Value) {
        let who = match self.ext.channels.room.left_out() {
            0 => self.who_wrote(entry["stack"].as_str().unwrap_or_default()),
            _ => None,
        };
        // Never without a name: it could look like a line of ours.
        let who = format!("[{}] ", who.unwrap_or("extension"));
        let text = entry["text"].as_str().unwrap_or_default();
        self.log_host(&who, text, entry["severity"] == "error");
    }

    /// The host does not say which extension it was, but adds where the call came from.
    fn who_wrote(&self, stack: &str) -> Option<&str> {
        let all = self.ext.installed.iter();
        let names = all.filter_map(|e| Some((e.folder.file_name()?.to_str()?, &*e.name)));
        let names: HashMap<_, _> = names.collect();
        // A folder has a separator at both ends.
        let ends = ['/', '\\'];
        let (folders, _) = stack.rsplit_once(ends)?;
        let mut parts = folders.split(ends).skip(1);
        parts.find_map(|part| names.get(part).copied())
    }

    pub fn log_error(&mut self, error: &Value) {
        let text = error_text(error);
        if self.ext.channels.told_error.take().as_deref() != Some(start_of(text)) {
            self.log_host("Unexpected error: ", text, true);
        }
    }

    /// What the session answered itself and the app is told.
    pub fn take_seen(&mut self, service: &str, method: &str, args: &[Value]) {
        if service != "MainThreadExtensionService" {
            return;
        }
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let id = arg(0)["value"].as_str().unwrap_or_default().to_lowercase();
        let known = self.ext.installed.iter().find(|e| e.id == id);
        let name = known.map_or_else(
            || visible(&id.chars().take(MAX_NAME).collect::<String>()),
            |e| e.name.clone(),
        );
        match method {
            "$onDidActivateExtension" => {
                let times = (1..=3).filter_map(|i| arg(i).as_f64());
                let ms = times.sum::<f64>().round();
                self.log_host(&name, &format!(" activated in {ms} ms"), false);
            }
            "$onExtensionActivationError" => {
                let error = arg(1);
                let key = known.map(|e| (e.id.clone(), e.version.clone()));
                let who = format!("{name} did not start: ");
                self.log_host(&who, error_text(error), true);
                if key.is_some_and(|key| self.ext.channels.failed.insert(key)) {
                    let why = error["message"].as_str().or(error.as_str());
                    let why = why.unwrap_or("it did not say why");
                    // The host's own words for what we have just said.
                    let own = why.strip_prefix("Activating extension '");
                    let own = own.and_then(|rest| rest.split_once("' failed: "));
                    let why = short(own.map_or(why, |(_, why)| why));
                    self.tell_failure(format!("{who}{}.", why.trim_end_matches('.')));
                }
            }
            _ => {
                let text = error_text(arg(1));
                self.log_host(&format!("[{name}] "), text, true);
                self.ext.channels.told_error = Some(start_of(text).to_owned());
            }
        }
    }

    /// One notice for all, as long as it is there.
    fn tell_failure(&mut self, line: String) {
        let failures = &mut self.ext.channels.failures;
        let was = failures_text(failures);
        let shows = self.notice.as_ref().filter(|n| n.contains(&was));
        match shows.filter(|_| !was.is_empty()) {
            Some(notice) => {
                failures.push(line);
                self.notice = Some(notice.replacen(&was, &failures_text(failures), 1));
            }
            None => {
                *failures = vec![line.clone()];
                self.add_notice(line);
            }
        }
    }

    // ---- Channels ----

    /// `MainThreadOutputService`
    pub fn take_output_call(&mut self, method: &str, args: &[Value]) -> Result<Value, String> {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        match method {
            "$register" => {
                let name = arg(0).as_str().unwrap_or_default();
                return self.add_channel(None, name, arg(1)).map(Value::String);
            }
            "$update" => self.update_channel(arg(0), arg(1), arg(2)),
            "$reveal" => self.reveal_channel(arg(0)),
            "$close" => {
                let source = self.ext.channels.named(arg(0)).map(|s| s.id.clone());
                if source.is_some_and(|id| self.shows_output() && self.output.chosen() == id) {
                    self.panel_open = false;
                    if self.back == output::VIEW {
                        self.back = EDITOR;
                        if !self.has_overlay() {
                            self.focus_editor();
                        }
                    }
                }
            }
            "$dispose" => {
                if let Some(source) = self.ext.channels.named(arg(0)) {
                    let id = source.id.clone();
                    self.remove_channel(&id);
                }
            }
            _ => self.log_missing("MainThreadOutputService", method),
        }
        Ok(Value::Null)
    }

    /// `MainThreadLogger`. A log that an extension made to be seen is a channel. What others log is in their files.
    pub fn take_logger_call(&mut self, method: &str, args: &[Value]) -> Result<Value, String> {
        let arg = args.first().unwrap_or(&Value::Null);
        match method {
            "$registerLogger" if arg["extensionId"].is_string() && arg["hidden"] != true => {
                let id = arg["id"].as_str().filter(|id| id.len() <= 1024);
                // One of ours would stand for another channel.
                let id = id.filter(|id| !id.starts_with(ID));
                let id = id.ok_or("A log needs an id of its own")?;
                if self.ext.channels.named(&arg["id"]).is_none() {
                    let name = arg["name"].as_str().unwrap_or(id);
                    self.add_channel(Some(id), name, &arg["resource"])?;
                }
            }
            "$deregisterLogger" => {
                let file = path_of(arg).unwrap_or_default();
                let mut all = self.ext.channels.all.iter();
                let source = all.find(|s| s.is_log && same_file(&s.file, &file));
                if let Some(id) = source.map(|s| s.id.clone()) {
                    self.remove_channel(&id);
                }
            }
            _ => {}
        }
        Ok(Value::Null)
    }

    /// `log`: what the host calls it, if it is one. Gives the id.
    fn add_channel(
        &mut self,
        log: Option<&str>,
        name: &str,
        file: &Value,
    ) -> Result<String, String> {
        if self.ext.channels.all.len() >= MAX_CHANNELS {
            return Err(format!(
                "OpenIDE has no room for more than {MAX_CHANNELS} output channels"
            ));
        }
        let file = path_of(file).and_then(|file| in_logs(&self.extension_logs(), &file));
        let file = file.ok_or("The file of an output channel must be below the folder for logs")?;
        let channels = &mut self.ext.channels;
        channels.made += 1;
        let id = format!("{ID}{}", channels.made);
        channels.all.push(Source {
            named: log.unwrap_or(&id).to_owned(),
            id: id.clone(),
            file,
            is_log: log.is_some(),
            from: 0,
            skip: false,
            end: None,
            due: None,
            again: false,
            changes: 0,
        });
        let name: String = name.chars().take(MAX_NAME).collect();
        let name: Vec<_> = name.split_whitespace().collect();
        self.output.add(&id, &name.join(" "));
        Ok(id)
    }

    fn remove_channel(&mut self, id: &str) {
        self.ext.channels.all.retain(|s| s.id != id);
        self.output.remove(id);
    }

    /// The host that made them is gone. Its log stays.
    pub fn forget_channels(&mut self) {
        for source in std::mem::take(&mut self.ext.channels.all) {
            self.output.remove(&source.id);
        }
        self.ext.channels.told = None;
        self.ext.channels.missing = Missing::default();
        self.ext.channels.told_error = None;
    }

    /// `mode`: 1 there is more, 2 what is before `till` was replaced, 3 cleared. The place may be past the end of the
    /// file, which stops at 30 MB.
    fn update_channel(&mut self, named: &Value, mode: &Value, till: &Value) {
        let Some(source) = self.ext.channels.named(named) else {
            return;
        };
        let cleared = mode == 3;
        // What a log gets before that is skipped too.
        let wait = if cleared { Duration::ZERO } else { SOON };
        source.read_at(Instant::now() + wait);
        if !cleared && mode != 2 {
            return;
        }
        source.changes = source.changes.wrapping_add(1);
        if source.is_log {
            source.skip |= cleared;
        } else if let Some(till) = till.as_u64() {
            // Never back: the user may have emptied it since.
            source.from = source.from.max(till);
            source.skip = false;
        }
        if cleared {
            let id = source.id.clone();
            self.output.log(&id).clear();
        }
    }

    /// The user emptied the channel that shows.
    pub fn skip_channel_file(&mut self) {
        let shown = self.output.chosen();
        let mut all = self.ext.channels.all.iter_mut();
        if let Some(source) = all.find(|s| s.id == shown) {
            source.changes = source.changes.wrapping_add(1);
            // Not what came since: nobody has seen it yet.
            match source.end {
                Some(end) if source.is_log => source.from = end,
                Some(end) => source.from = source.from.max(end),
                None => source.skip = true,
            }
            source.read_at(Instant::now());
        }
    }

    /// Shows it without the keyboard, whatever the extension asked for.
    fn reveal_channel(&mut self, named: &Value) {
        let Some(id) = self.ext.channels.named(named).map(|s| s.id.clone()) else {
            return;
        };
        // The user is looking at a question, or chooses from a list.
        if self.has_overlay() {
            return;
        }
        self.output.choose(&id);
        // The keyboard would go with the view that it is in.
        let elsewhere = self.panel_open && self.panel != Panel::Output;
        if !(elsewhere && crate::terminal_view::in_panel(self.back)) && !self.shows_output() {
            self.open_output();
        }
    }

    /// Tells the host which channel shows, and reads the file of that one if it is time. When to call it again.
    pub fn tick_channels(&mut self, now: Instant) -> Option<Instant> {
        let shown = self.shows_output().then(|| self.output.chosen().to_owned());
        let all = &mut self.ext.channels.all;
        let place = all.iter().position(|s| Some(&s.id) == shown.as_ref());
        let named = place.map(|i| all[i].named.clone());
        if named != self.ext.channels.told {
            let args = vec![json!(named)];
            let service = "ExtHostOutputService";
            if self.call_host(service, "$setVisibleChannel", args, Box::new(|_, _| ())) {
                self.ext.channels.told = named;
                if let Some(i) = place {
                    self.ext.channels.all[i].read_at(now);
                }
            }
        }
        // The call may have ended the host, and its channels.
        let logs = self.extension_logs();
        let wake = self.wake_handle();
        let channels = &mut self.ext.channels;
        // As it ends, this runs again.
        let source = channels.all.get_mut(place?)?;
        if source.due? > now {
            return source.due;
        }
        if channels.reading.len() >= MAX_STUCK {
            return None;
        }
        let free = channels.reading.last().map(|(_, start)| *start + STUCK);
        if free.is_some_and(|at| at > now) {
            return free;
        }
        channels.last_read += 1;
        let number = channels.last_read;
        source.due = None;
        let (file, from) = (source.file.clone(), source.from);
        let (skip, is_log) = (source.skip, source.is_log);
        let (id, changes) = (source.id.clone(), source.changes);
        let found = channels.reads.0.clone();
        let work = move || {
            let (lines, from, end) = match read(&logs, &file, from, skip, is_log) {
                Ok((text, from, end)) => (output::prepare(&text), from, Some(end)),
                Err(e) => {
                    let said = format!("OpenIDE could not read the file of this channel: {e}");
                    (vec![said], from, None)
                }
            };
            let read = Found {
                number,
                id,
                changes,
                lines,
                from,
                end,
            };
            found.send(read).ok();
            wake();
        };
        match rune::task::spawn("ext-output", work) {
            Ok(()) => channels.reading.push((number, now)),
            Err(_) => source.due = Some(now + LATER),
        }
        source.due
    }

    /// Takes in what was read. Whether that shows.
    pub fn pump_channels(&mut self) -> bool {
        let mut hit = false;
        while let Ok(found) = self.ext.channels.reads.1.try_recv() {
            let channels = &mut self.ext.channels;
            channels.reading.retain(|(n, _)| *n != found.number);
            if found.number != channels.last_read {
                // Another began since.
                continue;
            }
            let mut all = self.ext.channels.all.iter_mut();
            let Some(source) = all.find(|s| s.id == found.id) else {
                continue;
            };
            if source.changes != found.changes {
                // What changed it asked for another read.
                continue;
            }
            if source.end == found.end && source.again && source.due.is_none() {
                source.due = Some(Instant::now() + LATER);
                source.again = false;
            }
            if found.end.is_some() {
                (source.from, source.skip) = (found.from, false);
                source.end = found.end;
            }
            self.output.log(&found.id).show(found.lines);
            hit |= self.shows_output() && self.output.chosen() == found.id;
        }
        hit
    }
}

/// Its stack, which begins with its message, or whatever there is.
fn error_text(error: &Value) -> &str {
    let text = error["stack"].as_str().filter(|text| !text.is_empty());
    let text = text.or(error["message"].as_str()).or(error.as_str());
    text.unwrap_or("it did not say why")
}

fn start_of(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_ERROR)]
}

fn failures_text(all: &[String]) -> String {
    let more = all.len().saturating_sub(MAX_NAMED);
    let named = all.iter().take(MAX_NAMED).cloned();
    let more = (more > 0).then(|| format!("and {more} more"));
    named.chain(more).collect::<Vec<_>>().join("\n")
}

/// Of a `file:` address as VS Code sends it, taken apart. Looks at no disk.
fn path_of(uri: &Value) -> Option<PathBuf> {
    if uri["scheme"] != "file" {
        return None;
    }
    let path = uri["path"].as_str()?;
    let host = uri["authority"].as_str().unwrap_or_default();
    if path.len() + host.len() > MAX_PATH {
        return None;
    }
    let path = match (cfg!(windows), host) {
        (true, "") => path.strip_prefix('/')?.replace('/', r"\"),
        (true, host) => format!(r"\\{host}{}", path.replace('/', r"\")),
        (false, "") => path.to_owned(),
        (false, _) => return None,
    };
    Some(path.into())
}

/// The folder of the settings: `logs` is two below it, and neither of the two may be a link.
fn home_of(logs: &Path) -> Option<&Path> {
    logs.parent()?.parent()
}

/// The file, if it is below the folder and no link is on the way to it. It need not be there yet.
fn in_logs(logs: &Path, file: &Path) -> Option<PathBuf> {
    let file = below(logs, file)?;
    let rest = file.strip_prefix(logs).ok()?;
    let plain = |part| matches!(part, Component::Normal(name) if valid_name(name));
    let few = rest.components().nth(MAX_PARTS).is_none();
    (few && rest.components().all(plain) && !is_behind_link(home_of(logs)?, &file)).then_some(file)
}

/// The end of the text that begins at `from`, or with `skip` at the end of the file: then also where that is. And where
/// the file ends.
fn read(
    logs: &Path,
    file: &Path,
    from: u64,
    skip: bool,
    is_log: bool,
) -> io::Result<(String, u64, u64)> {
    // It may have come since.
    if home_of(logs).is_none_or(|home| is_behind_link(home, file)) {
        return Err(behind_link());
    }
    let mut open = match File::open(file) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((String::new(), from, 0)),
        open => open?,
    };
    is_real(logs, file, &open)?;
    let about = open.metadata()?;
    if !about.is_file() {
        return Err(io::Error::other("it is no file"));
    }
    let end = about.len();
    let from = match skip {
        true => end,
        // The log went on in a new file.
        false if is_log && from > end => 0,
        false => from,
    };
    let start = from.max(end.saturating_sub(MAX_FILE));
    let mut bytes = Vec::new();
    if start < end {
        open.seek(SeekFrom::Start(start))?;
        open.take(end - start).read_to_end(&mut bytes)?;
    }
    Ok((whole(&bytes, start > from), from, end))
}

fn behind_link() -> io::Error {
    io::Error::other("it is behind a link")
}

/// Whether `open` is that file and no other: a link may have come between the look at them and the opening.
fn is_real(logs: &Path, file: &Path, open: &File) -> io::Result<()> {
    let home = home_of(logs).ok_or_else(behind_link)?;
    let rest = file.strip_prefix(home).map_err(io::Error::other)?;
    let real = home.canonicalize()?.join(rest);
    match same_file(&real, &path_of_open(open, file)?) {
        true => Ok(()),
        false => Err(behind_link()),
    }
}

/// In the form that `canonicalize` gives.
#[cfg(windows)]
fn path_of_open(open: &File, _: &Path) -> io::Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut std::ffi::c_void,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }
    let mut path = vec![0; 32 * 1024];
    let room = path.len() as u32;
    // SAFETY: the handle is open during the call, and `path` has `room` characters.
    let len =
        unsafe { GetFinalPathNameByHandleW(open.as_raw_handle(), path.as_mut_ptr(), room, 0) };
    match len {
        0 => Err(io::Error::last_os_error()),
        len => {
            let path = path.get(..len as usize).ok_or_else(behind_link)?;
            Ok(std::ffi::OsString::from_wide(path).into())
        }
    }
}

// shortcut: this looks at the name again and not at the open file, so a swap in between is not seen. Ask the system
// for the path of the handle once these systems are supported.
#[cfg(not(windows))]
fn path_of_open(_: &File, file: &Path) -> io::Result<PathBuf> {
    file.canonicalize()
}

/// The text without the parts of characters at its ends, and if its start was `cut` off from the first new line on, or
/// else from the first space on: half a login does not look like one.
fn whole(bytes: &[u8], cut: bool) -> String {
    let is_rest = |b: &&u8| **b & 0xc0 == 0x80;
    let mut bytes = &bytes[bytes.iter().take(3).take_while(is_rest).count()..];
    if cut {
        let after = |found: fn(&u8) -> bool| {
            let at = bytes.iter().position(found)? + 1;
            (at < bytes.len()).then_some(at)
        };
        let start = after(|b| *b == b'\n').or_else(|| after(u8::is_ascii_whitespace));
        bytes = &bytes[start.unwrap_or(bytes.len())..];
    }
    if let Err(e) = std::str::from_utf8(bytes)
        && e.error_len().is_none()
    {
        bytes = &bytes[..e.valid_up_to()];
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::sync::Arc;

    use rune::{Key, KeyEvent, Mods, Runtime};

    use super::*;
    use crate::app::{Confirm, Overlay, on_key};
    use crate::ext::host::{Fake, FromHost, ToHost};
    use crate::ext::{Installed, State};
    use crate::testing::{Fixture, live_window, poll_until};

    fn extension(id: &str, name: &str) -> Installed {
        Installed {
            id: id.into(),
            name: name.into(),
            version: "1.0.0".into(),
            publisher: "me".into(),
            about: String::new(),
            folder: format!("C:/x/{id}-1.0.0").into(),
            manifest: Arc::new(json!({})),
            has_code: true,
            needs: Vec::new(),
            commands: Vec::new(),
        }
    }

    struct Host {
        fake: Fake,
        logs: PathBuf,
        req: Cell<u32>,
    }

    /// Two extensions run.
    fn running(ide: &mut Ide) -> Host {
        let all = vec![
            extension("me.first", "First"),
            extension("me.second", "Second"),
        ];
        let fake = ide.attach_fake_host(all);
        fake.say.send(FromHost::Ready).unwrap();
        ide.pump_ext();
        assert_eq!(ide.ext.state, State::Running);
        let logs = ide.extension_logs().join("now").join("exthost");
        fs::create_dir_all(&logs).unwrap();
        let req = Cell::new(0);
        Host { fake, logs, req }
    }

    fn uri(path: &Path) -> Value {
        let path = path.to_str().unwrap().replace('\\', "/");
        json!({ "$mid": 1, "scheme": "file", "path": format!("/{}", path.trim_start_matches('/')) })
    }

    impl Host {
        /// The answer, and what else it was told.
        fn call(
            &self,
            ide: &mut Ide,
            service: &'static str,
            method: &str,
            args: Value,
        ) -> Result<Value, String> {
            let (number, method) = (self.req.get() + 1, method.to_owned());
            self.req.set(number);
            let Value::Array(args) = args else { panic!() };
            let call = FromHost::Call {
                req: number,
                service,
                method,
                args,
            };
            self.fake.say.send(call).unwrap();
            ide.pump_ext();
            let mut sent = self.fake.sent.try_iter();
            sent.find_map(|m| match m {
                ToHost::Answer { req, result } if req == number => Some(result),
                _ => None,
            })
            .expect("an answer")
        }

        fn output(&self, ide: &mut Ide, method: &str, args: Value) -> Result<Value, String> {
            self.call(ide, "MainThreadOutputService", method, args)
        }

        /// A channel with this text in its file.
        fn channel(&self, ide: &mut Ide, name: &str, text: &str) -> (String, PathBuf) {
            let file = self.logs.join(format!("{}.log", self.req.get()));
            fs::write(&file, text).unwrap();
            let args = json!([name, uri(&file), null, "me.first"]);
            let id = self.output(ide, "$register", args).unwrap();
            (id.as_str().unwrap().to_owned(), file)
        }

        fn saw(&self, ide: &mut Ide, method: &str, args: Value) {
            let Value::Array(args) = args else { panic!() };
            let service = "MainThreadExtensionService";
            let method = method.to_owned();
            let saw = FromHost::Saw {
                service,
                method,
                args,
            };
            self.fake.say.send(saw).unwrap();
            ide.pump_ext();
        }

        /// What it was told of the visible channel since the last call.
        fn told(&self, ide: &mut Ide) -> Vec<Value> {
            ide.tick_channels(Instant::now());
            let sent = self.fake.sent.try_iter().filter_map(|m| match m {
                ToHost::Call {
                    method: "$setVisibleChannel",
                    args,
                    ..
                } => Some(args[0].clone()),
                _ => None,
            });
            sent.collect()
        }
    }

    fn shows(ide: &mut Ide, id: &str, wanted: &str) {
        let start = Instant::now();
        loop {
            // As if the time that it waits had passed.
            ide.tick_channels(start + Duration::from_secs(3));
            ide.pump_ext();
            let said = ide.output.log(id).text();
            if said == wanted {
                return;
            }
            let late = start.elapsed().as_secs() >= 10;
            assert!(!late, "{said:?} for {wanted:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Without the times.
    fn host_log(ide: &mut Ide) -> Vec<String> {
        let text = ide.output.log(EXTENSIONS).text();
        let lines = text.lines().map(|l| match l.starts_with(' ') {
            true => l,
            false => &l[9..],
        });
        lines.map(str::to_owned).collect()
    }

    #[test]
    fn a_channel_shows_its_file() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, file) = host.channel(&mut f.ide, " My\nchannel ", "one\n");
        f.ide.show_output(Some(&id));
        shows(&mut f.ide, &id, "one");
        let update = |ide: &mut Ide, args: Value| host.output(ide, "$update", args).unwrap();

        // Text of anybody: no escape codes, no logins, and a character that is not all there yet.
        let text = "one\n\u{1b}[31mzwei \u{fc}\nhttps://me:pw@h/\n";
        fs::write(&file, [text.as_bytes(), b"x\xc3"].concat()).unwrap();
        update(&mut f.ide, json!([id, 1]));
        shows(&mut f.ide, &id, "one\nzwei \u{fc}\nhttps://h/\nx");

        // Cleared up to the middle of the character.
        let inside = text.find('\u{fc}').unwrap() + 1;
        update(&mut f.ide, json!([id, 3, inside]));
        assert_eq!(f.ide.output.log(&id).text(), "");
        shows(&mut f.ide, &id, "\nhttps://h/\nx");
        // Replaced: only what comes after.
        fs::write(&file, format!("{text}new\n")).unwrap();
        update(&mut f.ide, json!([id, 2, text.len()]));
        shows(&mut f.ide, &id, "new");
        // Past the end, where the writer stopped.
        let past = text.len() + 1000;
        update(&mut f.ide, json!([id, 2, past]));
        shows(&mut f.ide, &id, "");
        // Never back to what is gone.
        update(&mut f.ide, json!([id, 3, 0]));
        read_all(&mut f.ide);
        assert_eq!(f.ide.output.log(&id).text(), "");
        let long = format!("{text}{}", "x".repeat(1000));
        fs::write(&file, format!("{long}more\n")).unwrap();
        update(&mut f.ide, json!([id, 1]));
        shows(&mut f.ide, &id, "more");
        // The user empties it, and it goes on from there.
        f.ide.clear_output();
        shows(&mut f.ide, &id, "");
        fs::write(&file, format!("{long}more\nlast\n")).unwrap();
        update(&mut f.ide, json!([id, 1]));
        shows(&mut f.ide, &id, "last");
        // Gone, and there again.
        fs::remove_file(&file).unwrap();
        update(&mut f.ide, json!([id, 1]));
        shows(&mut f.ide, &id, "");

        host.output(&mut f.ide, "$dispose", json!([id])).unwrap();
        // Without the feature there is no such channel to go to.
        assert_eq!(
            f.ide.output.chosen() == EXTENSIONS,
            cfg!(feature = "extensions")
        );
        assert!(f.ide.ext.channels.all.is_empty());
    }

    #[test]
    fn only_the_end_of_a_long_file_shows() {
        let line = "a line of twenty-one\n";
        let text = line.repeat(100_000);
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("data").join("logs");
        fs::create_dir_all(&logs).unwrap();
        let file = logs.join("a");
        fs::write(&file, &text).unwrap();
        let get = |from| read(&logs, &file, from, false, false).unwrap();
        let (got, from, end) = get(0);
        assert!(got.len() as u64 <= MAX_FILE && got.len() as u64 > MAX_FILE - 100);
        assert!(got.starts_with(line) && (from, end) == (0, text.len() as u64));
        assert_eq!(get(end - 21).0, line);
        assert!(output::prepare(&got).len() == 5_000);

        // One line without an end: a login that is cut in two does not show.
        let long = format!("https://me:{}@h/ and\n", "s".repeat(MAX_FILE as usize));
        fs::write(&file, &long).unwrap();
        assert_eq!(get(0).0, "and\n");
        fs::write(&file, "x".repeat(MAX_FILE as usize + 1)).unwrap();
        assert_eq!(get(0).0, "");
    }

    #[test]
    fn a_text_that_is_not_there_yet_is_looked_for_again() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, file) = host.channel(&mut f.ide, "C", "one\n");
        f.ide.show_output(Some(&id));
        shows(&mut f.ide, &id, "one");
        host.output(&mut f.ide, "$update", json!([id, 1])).unwrap();
        // It reads what was there already.
        let now = Instant::now() + SOON;
        f.ide.tick_channels(now);
        poll_until(&mut f.ide, |s| s.ext.channels.reading.is_empty());
        fs::write(&file, "one\ntwo\n").unwrap();
        shows(&mut f.ide, &id, "one\ntwo");
    }

    #[test]
    fn a_file_elsewhere_is_refused() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let logs = f.ide.extension_logs();
        let mut bad = vec![
            uri(&f.path("a.rs")),
            uri(&f.ide.cfg_path.clone()),
            uri(&logs),
            uri(&logs.join("..").join("..").join("config.json")),
            uri(&logs.join("now").join("..").join("a.log")),
            json!({ "scheme": "http", "path": uri(&logs.join("a.log"))["path"] }),
            json!({ "scheme": "file", "authority": "server", "path": "/x/a.log" }),
            json!("C:/a.log"),
            json!(null),
        ];
        if cfg!(windows) {
            bad.extend([
                json!({ "scheme": "file", "path": "/C:/Windows/win.ini" }),
                json!({ "scheme": "file", "path": "//server/x" }),
                json!({ "scheme": "file", "path": "///server/x" }),
                json!({ "scheme": "file", "path": "//./pipe/x" }),
                uri(&logs.join("now").join("a.log:stream")),
                uri(&logs.join("now").join("nul")),
            ]);
            let link = logs.join("junction");
            let mut make = std::process::Command::new("cmd");
            let make = make.args(["/c", "mklink", "/J"]).arg(&link);
            let out = make.arg(f.dir.path()).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            bad.push(uri(&link.join("a.rs")));
        }
        for file in bad {
            let args = json!(["C", file, null, "me.first"]);
            let got = host.output(&mut f.ide, "$register", args);
            assert!(got.is_err(), "{file}");
        }
        assert!(f.ide.ext.channels.all.is_empty());
        // One that a link takes the place of later is not read.
        #[cfg(windows)]
        {
            let (id, file) = host.channel(&mut f.ide, "C", "one");
            f.ide.show_output(Some(&id));
            fs::remove_file(&file).unwrap();
            let mut make = std::process::Command::new("cmd");
            let make = make.args(["/c", "mklink", "/J"]).arg(&file);
            assert!(make.arg(f.dir.path()).output().unwrap().status.success());
            let said = "OpenIDE could not read the file of this channel: it is behind a link";
            shows(&mut f.ide, &id, said);
        }
    }

    #[test]
    fn a_log_channel_comes_from_its_logger() {
        const LOGGER: &str = "MainThreadLogger";
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let folder = host.logs.join("me.first");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("Log.log");
        let logger = |more: Value| {
            let mut all =
                json!({ "resource": uri(&file), "id": "me.first.Log.log", "name": "Log" });
            all.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            json!([all])
        };
        for other in [
            json!({}),
            json!({ "extensionId": "me.first", "hidden": true }),
        ] {
            let got = host.call(&mut f.ide, LOGGER, "$registerLogger", logger(other));
            assert_eq!(got, Ok(Value::Null));
        }
        assert!(f.ide.ext.channels.all.is_empty());
        for _ in 0..2 {
            let own = logger(json!({ "extensionId": "me.first" }));
            host.call(&mut f.ide, LOGGER, "$registerLogger", own)
                .unwrap();
        }
        assert_eq!(f.ide.ext.channels.all.len(), 1);
        let id = f.ide.ext.channels.all[0].id.clone();
        f.ide.show_output(Some(&id));
        // The host has another name for it.
        assert_eq!(host.told(&mut f.ide), [json!("me.first.Log.log")]);
        fs::write(&file, "12:00 [info] one\n12:01 [info] two\n").unwrap();
        let update = |ide: &mut Ide, args: Value| host.output(ide, "$update", args).unwrap();
        update(&mut f.ide, json!(["me.first.Log.log", 1]));
        shows(&mut f.ide, &id, "12:00 [info] one\n12:01 [info] two");
        // The host counts without the times: what is there goes.
        update(&mut f.ide, json!(["me.first.Log.log", 3, 6]));
        shows(&mut f.ide, &id, "");
        while f.ide.ext.channels.all[0].skip {
            f.ide.tick_channels(Instant::now() + LATER);
            f.ide.pump_ext();
        }
        assert_eq!(f.ide.output.log(&id).text(), "");
        // It goes on in a new file.
        fs::write(&file, "new\n").unwrap();
        update(&mut f.ide, json!(["me.first.Log.log", 1]));
        shows(&mut f.ide, &id, "new");
        let gone = json!([uri(&file)]);
        host.call(&mut f.ide, LOGGER, "$deregisterLogger", gone)
            .unwrap();
        assert!(f.ide.ext.channels.all.is_empty());
    }

    #[test]
    fn the_host_knows_what_shows() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (a, _) = host.channel(&mut f.ide, "Same", "a");
        let (b, _) = host.channel(&mut f.ide, "Same", "b");
        assert!(a != b);
        f.ide.show_output(Some(EXTENSIONS));
        assert!(host.told(&mut f.ide).is_empty());
        f.ide.show_output(Some(&a));
        assert_eq!(host.told(&mut f.ide), [json!(a)]);
        assert!(host.told(&mut f.ide).is_empty());
        f.ide.show_output(Some(&b));
        assert_eq!(host.told(&mut f.ide), [json!(b)]);
        shows(&mut f.ide, &b, "b");
        f.ide.close_panel();
        assert_eq!(host.told(&mut f.ide), [json!(null)]);
        f.ide.show_output(None);
        assert_eq!(host.told(&mut f.ide), [json!(b)]);
        // Of itself.
        host.output(&mut f.ide, "$close", json!([a])).unwrap();
        assert!(f.ide.shows_output());
        host.output(&mut f.ide, "$close", json!([b])).unwrap();
        assert!(!f.ide.shows_output());
        assert_eq!(host.told(&mut f.ide), [json!(null)]);
    }

    #[test]
    fn channels_are_limited() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        for i in 0..MAX_CHANNELS + 1 {
            let args = json!(["x".repeat(1000), uri(&host.logs.join(format!("{i}.log")))]);
            let got = host.output(&mut f.ide, "$register", args);
            assert_eq!(got.is_ok(), i < MAX_CHANNELS, "{got:?}");
        }
        // What nobody has, or knows.
        for args in [json!([]), json!(["ext-output-0", 3, 1]), json!([1, "x"])] {
            for method in ["$update", "$reveal", "$close", "$dispose", "$other"] {
                let got = host.output(&mut f.ide, method, args.clone());
                assert_eq!(got, Ok(Value::Null));
            }
        }
        assert_eq!(f.ide.ext.channels.all.len(), MAX_CHANNELS);
    }

    fn within(rt: &mut Runtime<Ide>, key: &'static str) -> bool {
        rt.frame(0.3);
        let hit = Cell::new(false);
        rt.update(|_, tx| hit.set(tx.focus_within(key)));
        hit.get()
    }

    #[test]
    fn reveal_leaves_the_keyboard() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let host = running(&mut f.ide);
        let (id, _) = host.channel(&mut f.ide, "C", "one");
        let mut rt = live_window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|_, tx| tx.focus(EDITOR, false));
        assert!(within(&mut rt, EDITOR));
        let call = |rt: &mut Runtime<Ide>, method: &str| {
            rt.update(|s, _| {
                host.output(s, method, json!([id, false])).unwrap();
            });
            rt.frame(0.3);
        };
        call(&mut rt, "$reveal");
        assert!(rt.state.shows_output() && rt.state.output.chosen() == id);
        assert!(within(&mut rt, EDITOR));
        rt.key(KeyEvent {
            key: Key::Text("q".into()),
            mods: Mods::NONE,
        });
        rt.frame(0.3);
        assert!(rt.state.docs[0].text.text.contains('q'));
        call(&mut rt, "$close");
        assert!(!rt.state.panel_open && within(&mut rt, EDITOR));

        // Not over a question.
        rt.state.overlay = Overlay::Confirm(Confirm {
            message: "?".into(),
            buttons: vec![("Cancel", "openide.confirm.cancel")],
            focus: EDITOR,
        });
        rt.frame(0.3);
        call(&mut rt, "$reveal");
        assert!(!rt.state.panel_open);
        rt.state.overlay = Overlay::None;
        rt.frame(0.3);

        // Nor in the place of the view that has the keyboard.
        rt.update(|s, tx| {
            s.show_problems();
            s.run_effects(tx);
        });
        assert!(within(&mut rt, crate::problems::NONE));
        rt.frame(0.3);
        assert_eq!(rt.state.back, crate::problems::NONE);
        call(&mut rt, "$reveal");
        assert!(rt.state.panel == Panel::Problems);

        // The view that goes had it: the editor gets it.
        rt.update(|s, tx| {
            s.show_output(Some(&id));
            s.run_effects(tx);
        });
        assert!(within(&mut rt, output::VIEW));
        call(&mut rt, "$close");
        rt.update(|s, tx| s.run_effects(tx));
        assert!(!rt.state.panel_open && within(&mut rt, EDITOR));
    }

    #[test]
    fn the_log_says_what_extensions_do() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let id = json!({ "value": "Me.First", "_lower": "me.first" });
        host.saw(
            &mut f.ide,
            "$onDidActivateExtension",
            json!([id, 1, 1.6, 0, {}]),
        );
        let error = json!({ "$isError": true, "message": "Activating extension 'me.first' failed: no \u{1b}[31m port.\nat all", "stack": "\u{1b}[31mError: no port\u{1b}[39m\n  at x" });
        for _ in 0..2 {
            let failed = json!([id, error, null]);
            host.saw(&mut f.ide, "$onExtensionActivationError", failed);
        }
        let notice = f.ide.notice.clone().unwrap();
        assert_eq!(notice, "First did not start: no \u{241b}[31m port. at all.");
        host.saw(&mut f.ide, "$onExtensionRuntimeError", json!([id, error]));
        // The host says it twice.
        host.call(
            &mut f.ide,
            "MainThreadErrors",
            "$onUnexpectedError",
            json!([error]),
        )
        .unwrap();
        // Of one that is not installed there is no notice.
        let other = json!([{ "value": "a\u{1b}b" }, null]);
        host.saw(&mut f.ide, "$onExtensionActivationError", other);
        assert_eq!(f.ide.notice.as_ref(), Some(&notice));
        host.call(
            &mut f.ide,
            "MainThreadErrors",
            "$onUnexpectedError",
            json!([{}]),
        )
        .unwrap();
        let log = FromHost::Log("a line".into());
        host.fake.say.send(log).unwrap();
        f.ide.pump_ext();
        for _ in 0..10 {
            host.call(&mut f.ide, "MainThreadCommands", "$x", json!([]))
                .unwrap();
        }
        let failed = ["First did not start: Error: no port", "    at x"];
        let mut wanted = vec!["First activated in 3 ms"];
        wanted.extend(failed);
        wanted.extend(failed);
        wanted.extend([
            "[First] Error: no port",
            "    at x",
            "a\u{241b}b did not start: it did not say why",
            "Unexpected error: it did not say why",
            "a line",
            "Not implemented in OpenIDE: MainThreadCommands.$x",
            "Not implemented in OpenIDE: MainThreadCommands.$x (10 times)",
        ]);
        assert_eq!(host_log(&mut f.ide), wanted);
    }

    /// As `forward` hands it on.
    #[cfg(feature = "extensions")]
    fn console_call(severity: &str, arguments: String) -> FromHost {
        let entry = json!({ "type": "__$console", "severity": severity, "arguments": arguments });
        FromHost::Call {
            req: 0,
            service: "MainThreadConsole",
            method: "$logExtensionHostMessage".into(),
            args: vec![crate::ext::native::console(&entry)],
        }
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn console_calls_that_show_nothing_take_no_time() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let much = |n: usize| format!("[\"%c\",[{}0]]", "[0],".repeat(n));
        for n in [24_000, 200_000] {
            for _ in 0..200 {
                host.fake.say.send(console_call("log", much(n))).unwrap();
            }
            let start = Instant::now();
            f.ide.pump_ext();
            assert!(start.elapsed().as_millis() < 500, "{:?}", start.elapsed());
        }
        let said = host_log(&mut f.ide);
        assert!(said.iter().any(|l| l.contains("100,000 characters")));
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn a_burst_of_console_lines_is_all_there() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let stack = "at f (C:\\x\\me.first-1.0.0\\a.js:1:2)\n".repeat(100);
        for i in 0..200 {
            let line = json!([format!("line {i}"), { "__$stack": stack }]).to_string();
            host.fake.say.send(console_call("log", line)).unwrap();
        }
        f.ide.pump_ext();
        let said = host_log(&mut f.ide);
        assert_eq!((said.len(), &*said[199]), (200, "[First] line 199"));
        // Nor does it take long to find out who wrote them.
        let many = (0..200).map(|i| extension(&format!("me.x{i}"), "X"));
        f.ide.ext.installed = many.collect();
        for stack in ["/a".repeat(4_000), "/me.x".repeat(1_600)] {
            for _ in 0..200 {
                let line = json!(["", { "__$stack": stack }]).to_string();
                host.fake.say.send(console_call("log", line)).unwrap();
            }
            let start = Instant::now();
            f.ide.pump_ext();
            assert!(start.elapsed().as_millis() < 1500, "{:?}", start.elapsed());
        }
    }

    #[test]
    fn a_replace_after_a_clear_shows_its_text() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, _) = host.channel(&mut f.ide, "C", "one\ntwo\n");
        f.ide.show_output(Some(&id));
        // Before it was ever read.
        f.ide.clear_output();
        host.output(&mut f.ide, "$update", json!([id, 2, 4]))
            .unwrap();
        shows(&mut f.ide, &id, "two");
    }

    #[test]
    fn a_stuck_read_does_not_hold_up_the_others() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, _) = host.channel(&mut f.ide, "C", "one");
        f.ide.show_output(Some(&id));
        let start = Instant::now();
        // As if one had begun and does not come back.
        let hang = |ide: &mut Ide, at| {
            ide.ext.channels.last_read += 1;
            let n = ide.ext.channels.last_read;
            ide.ext.channels.reading.push((n, at));
            n
        };
        let first = hang(&mut f.ide, start);
        assert_eq!(f.ide.tick_channels(start), Some(start + STUCK));
        assert_eq!(f.ide.ext.channels.reading.len(), 1);
        f.ide.tick_channels(start + STUCK);
        assert_eq!(f.ide.ext.channels.reading.len(), 2);
        poll_until(&mut f.ide, |s| s.ext.channels.reading.len() == 1);
        assert_eq!(f.ide.output.log(&id).text(), "one");

        // The late answer changes nothing but the count.
        let late = Found {
            number: first,
            id: id.clone(),
            changes: 0,
            lines: vec!["old".into()],
            from: 0,
            end: Some(3),
        };
        f.ide.ext.channels.reads.0.send(late).unwrap();
        f.ide.pump_ext();
        assert_eq!(f.ide.output.log(&id).text(), "one");
        assert!(f.ide.ext.channels.reading.is_empty());

        // Three at most, however long ago.
        for _ in 0..3 {
            hang(&mut f.ide, start);
        }
        host.output(&mut f.ide, "$update", json!([id, 1])).unwrap();
        assert_eq!(f.ide.tick_channels(start + 9 * STUCK), None);
        assert_eq!(f.ide.ext.channels.reading.len(), 3);
        // Not for ever for another host, if one comes back.
        let number = f.ide.ext.channels.reading[0].0;
        let back = Found {
            number,
            id: "gone".into(),
            changes: 0,
            lines: Vec::new(),
            from: 0,
            end: None,
        };
        f.ide.ext.channels.reads.0.send(back).unwrap();
        f.ide.pump_ext();
        f.ide.tick_channels(start + 9 * STUCK);
        assert_eq!(f.ide.ext.channels.reading.len(), 3);
    }

    #[test]
    fn a_long_path_is_refused_at_once() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let logs = f.ide.extension_logs();
        let deep = |n: usize| uri(&logs.join("a/".repeat(n)).join("b.log"));
        let start = Instant::now();
        for file in [
            deep(20_000),
            deep(400),
            deep(32),
            uri(&logs.join("a".repeat(1_100))),
        ] {
            let got = host.output(&mut f.ide, "$register", json!(["C", file]));
            assert!(got.is_err());
            let logger = json!([{ "resource": file, "id": "x", "extensionId": "me.first" }]);
            let got = host.call(&mut f.ide, "MainThreadLogger", "$registerLogger", logger);
            assert!(got.is_err());
        }
        assert!(start.elapsed().as_millis() < 500, "{:?}", start.elapsed());
        let got = host.output(&mut f.ide, "$register", json!(["C", deep(31)]));
        assert!(got.is_ok());
    }

    #[test]
    fn what_was_cleared_does_not_come_back() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, file) = host.channel(&mut f.ide, "C", "one\ntwo\n");
        f.ide.show_output(Some(&id));
        shows(&mut f.ide, &id, "one\ntwo");
        let update = |ide: &mut Ide, args: Value| host.output(ide, "$update", args).unwrap();
        f.ide.clear_output();
        // A place from before.
        update(&mut f.ide, json!([id, 2, 4]));
        fs::write(&file, "one\ntwo\nthree\n").unwrap();
        shows(&mut f.ide, &id, "three");
        // The writer stopped before the place that it counts.
        update(&mut f.ide, json!([id, 3, 50]));
        read_all(&mut f.ide);
        f.ide.clear_output();
        read_all(&mut f.ide);
        assert_eq!(f.ide.ext.channels.all[0].from, 50);

        // Nor if a read failed before.
        let (id, file) = host.channel(&mut f.ide, "D", "one\n");
        f.ide.show_output(Some(&id));
        shows(&mut f.ide, &id, "one");
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        update(&mut f.ide, json!([id, 1]));
        read_all(&mut f.ide);
        assert!(f.ide.output.log(&id).text().contains("could not read"));
        f.ide.clear_output();
        fs::remove_dir(&file).unwrap();
        fs::write(&file, "one\ntwo\n").unwrap();
        shows(&mut f.ide, &id, "two");
    }

    /// Until nothing is due any more.
    fn read_all(ide: &mut Ide) {
        while !ide.ext.channels.reading.is_empty()
            || ide
                .tick_channels(Instant::now() + Duration::from_secs(3))
                .is_some()
            || !ide.ext.channels.reading.is_empty()
        {
            ide.pump_ext();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn one_file_is_read_at_a_time() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (a, _) = host.channel(&mut f.ide, "A", "a");
        let (b, _) = host.channel(&mut f.ide, "B", "b");
        let now = Instant::now();
        f.ide.show_output(Some(&a));
        f.ide.tick_channels(now);
        assert_eq!(f.ide.ext.channels.reading.len(), 1);
        // Also if the one that is read is gone. Only a poll takes in that it is done.
        f.ide.show_output(Some(&b));
        f.ide.tick_channels(now);
        assert_eq!(f.ide.ext.channels.reading.len(), 1);
        assert!(f.ide.ext.channels.all[1].due.is_some());
        host.output(&mut f.ide, "$dispose", json!([a])).unwrap();
        shows(&mut f.ide, &b, "b");
    }

    #[test]
    fn a_log_cannot_take_the_name_of_a_channel() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let file = host.logs.join("Log.log");
        let logger =
            |id: &str| json!([{ "resource": uri(&file), "id": id, "extensionId": "me.first" }]);
        let service = "MainThreadLogger";
        let got = host.call(
            &mut f.ide,
            service,
            "$registerLogger",
            logger("ext-output-2"),
        );
        assert!(got.is_err());
        host.call(&mut f.ide, service, "$registerLogger", logger("me.log"))
            .unwrap();
        assert_eq!(f.ide.ext.channels.all.len(), 1);
        // Windows does not care for the case, nor does the host for ours.
        let gone = match cfg!(windows) {
            true => json!([uri(&host.logs.join("LOG.log"))]),
            false => json!([uri(&file)]),
        };
        host.call(&mut f.ide, service, "$deregisterLogger", gone)
            .unwrap();
        assert!(f.ide.ext.channels.all.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_linked_log_folder_is_refused() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (logs, away) = (f.ide.extension_logs(), f.dir.path().join("away"));
        crate::testing::move_folder(&logs, &away);
        let mut make = std::process::Command::new("cmd");
        let make = make.args(["/c", "mklink", "/J"]).arg(&logs).arg(&away);
        assert!(make.output().unwrap().status.success());
        let file = host.logs.join("a.log");
        fs::write(&file, "one").unwrap();
        let got = host.output(&mut f.ide, "$register", json!(["C", uri(&file)]));
        assert!(got.is_err());
        // Swapped after the look at the links: the open file tells.
        assert!(is_real(&logs, &file, &File::open(&file).unwrap()).is_err());
        fs::remove_dir(&logs).unwrap();
        crate::testing::move_folder(&away, &logs);
        assert!(is_real(&logs, &file, &File::open(&file).unwrap()).is_ok());
    }

    #[test]
    fn only_what_shows_draws_again() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let hits = |ide: &mut Ide, service, method: &str| {
            let id = json!({ "value": "me.first" });
            let (method, args) = (method.to_owned(), vec![id, json!(1)]);
            let said = match service {
                "MainThreadExtensionService" => FromHost::Saw {
                    service,
                    method,
                    args,
                },
                _ => FromHost::Call {
                    req: 1,
                    service,
                    method,
                    args,
                },
            };
            host.fake.say.send(said).unwrap();
            ide.pump_ext()
        };
        let quiet = [
            ("MainThreadConsole", "$logExtensionHostMessage"),
            ("MainThreadErrors", "$onUnexpectedError"),
            ("MainThreadExtensionService", "$onExtensionRuntimeError"),
        ];
        for (service, method) in quiet {
            assert!(!hits(&mut f.ide, service, method), "{method}");
        }
        // It makes a notice.
        assert!(hits(
            &mut f.ide,
            "MainThreadExtensionService",
            "$onExtensionActivationError"
        ));
        f.ide.show_output(Some(EXTENSIONS));
        for (service, method) in quiet {
            assert!(hits(&mut f.ide, service, method), "{method}");
        }
    }

    #[test]
    fn a_notice_names_three_that_failed() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        f.ide.ext.installed = (0..200)
            .map(|i| extension(&format!("me.x{i}"), &format!("X{i}")))
            .collect();
        f.ide.notice = Some("Before".into());
        let fail = |ide: &mut Ide, i: usize| {
            let error = json!([{ "value": format!("me.x{i}") }, { "message": "no" }]);
            host.saw(ide, "$onExtensionActivationError", error);
        };
        let line = |i: usize| format!("X{i} did not start: no.");
        fail(&mut f.ide, 0);
        assert_eq!(f.ide.notice, Some(format!("Before\n{}", line(0))));
        (1..199).for_each(|i| fail(&mut f.ide, i));
        let three = [line(0), line(1), line(2)].join("\n");
        assert_eq!(f.ide.notice, Some(format!("Before\n{three}\nand 196 more")));
        // The user closed it.
        f.ide.notice = None;
        fail(&mut f.ide, 199);
        assert_eq!(f.ide.notice, Some(line(199)));
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn a_console_line_names_its_extension() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let at = |id: &str| json!({ "__$stack": format!("at f (C:\\x\\{id}-1.0.0\\a.js:1:2)\nat C:/x/me.first-1.0.0/b.js") });
        f.ide.ext.installed[1].name = "Second<U+202E>".into();
        let mut console = |severity: &str, args: Value| {
            let entry = json!({ "type": "__$console", "severity": severity, "arguments": args.to_string() });
            let args = json!([crate::ext::native::console(&entry)]);
            let service = "MainThreadConsole";
            host.call(&mut f.ide, service, "$logExtensionHostMessage", args)
                .unwrap();
        };
        console("log", json!(["%d of me.first-1.0.0", 3, at("me.second")]));
        console("error", json!(["broken", at("me.first")]));
        console("log", json!(["nobody", at("me.second-1.0.0-old")]));
        console("log", json!(["Second activated in 3 ms"]));
        assert_eq!(
            host_log(&mut f.ide),
            [
                // Spelled out when it was installed, and not once more.
                "[Second<U+202E>] 3 of me.first-1.0.0",
                "[First] broken",
                "[First] nobody",
                "[extension] Second activated in 3 ms"
            ]
        );
        assert_eq!(f.ide.output.log(EXTENSIONS).errors(), [1]);
    }

    #[test]
    fn a_flood_of_lines_is_cut() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        for _ in 0..200 {
            let text = "x\n".repeat(100_000);
            host.fake.say.send(FromHost::Log(text)).unwrap();
        }
        let start = Instant::now();
        f.ide.pump_ext();
        assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
        let said = host_log(&mut f.ide);
        assert!(said.len() < 1_010);
        let last = said.last().unwrap();
        assert!(last.ends_with(" messages of extensions were left out."));
        // The next pump has room again.
        host.fake.say.send(FromHost::Log("next".into())).unwrap();
        f.ide.pump_ext();
        assert_eq!(host_log(&mut f.ide).last().unwrap(), "next");
    }

    #[test]
    fn a_flood_of_codes_takes_no_time() {
        let mut f = Fixture::new(&["a.rs"]);
        running(&mut f.ide);
        let error = json!({ "stack": "\u{1b}[31mx".repeat(100_000) });
        // Also the codes take room.
        for _ in 0..200 {
            f.ide.log_error(&error);
        }
        let before = f.ide.ext.channels.room.left_out();
        assert!(before > 150, "{before}");
        // What is only counted is not looked at.
        let start = Instant::now();
        for _ in 0..1000 {
            f.ide.log_error(&error);
        }
        assert!(start.elapsed().as_secs() < 2, "{:?}", start.elapsed());
        assert_eq!(f.ide.ext.channels.room.left_out(), before + 1000);
    }

    #[test]
    fn a_new_host_starts_without_channels() {
        let mut f = Fixture::new(&["a.rs"]);
        let host = running(&mut f.ide);
        let (id, _) = host.channel(&mut f.ide, "C", "one");
        f.ide.show_output(Some(&id));
        shows(&mut f.ide, &id, "one");
        host.fake.say.send(FromHost::Log("kept".into())).unwrap();
        let closed = FromHost::Closed("it ended by itself".into());
        host.fake.say.send(closed).unwrap();
        f.ide.pump_ext();
        assert!(f.ide.ext.channels.all.is_empty() && f.ide.shows_output());
        assert_eq!(f.ide.output.chosen(), EXTENSIONS);
        let said = ["kept", "Extension host stopped: it ended by itself"];
        assert_eq!(host_log(&mut f.ide), said);
        // The new one is told what shows, and no name comes twice.
        let host = running(&mut f.ide);
        assert!(host.told(&mut f.ide).is_empty());
        let (new, _) = host.channel(&mut f.ide, "C", "two");
        assert!(new != id);
        f.ide.show_output(Some(&new));
        assert_eq!(host.told(&mut f.ide), [json!(new)]);
    }

    /// With `bun.exe` and VS Code's own JavaScript, if they are there.
    #[cfg(feature = "extensions")]
    #[test]
    fn the_real_host_writes_a_log_and_a_channel() {
        if crate::testing::exthost().is_none() {
            return;
        }
        let mut f = Fixture::new(&[]);
        f.ide.close_folder();
        f.ide.ext.find = || Ok(crate::testing::exthost().unwrap());
        let installed = crate::testing::install_hello(&f.ide.cfg_path.with_file_name("extensions"));
        f.ide.ext.installed = installed;
        f.ide.check_extensions();
        let wait = |ide: &mut Ide, what: &str, done: &dyn Fn(&mut Ide) -> bool| {
            let start = Instant::now();
            while !done(ide) {
                assert!(
                    start.elapsed().as_secs() < 30,
                    "{what}: {:?}",
                    host_log(ide)
                );
                ide.pump_ext();
                ide.tick(Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut f.ide, "ready", &|s| s.ext.state == State::Running);
        let call = |ide: &mut Ide, service, method, args| {
            assert!(ide.call_host(service, method, args, Box::new(|_, got| drop(got.unwrap()))));
        };
        let event = vec![json!("onCommand:hello.ping"), json!(0)];
        call(
            &mut f.ide,
            "ExtHostExtensionService",
            "$activateByEvent",
            event,
        );
        wait(&mut f.ide, "the channel", &|s| {
            !s.ext.channels.all.is_empty()
        });
        let id = f.ide.ext.channels.all[0].id.clone();
        f.ide.show_output(Some(&id));
        let ping = vec![json!("hello.ping")];
        call(
            &mut f.ide,
            "ExtHostCommands",
            "$executeContributedCommand",
            ping,
        );
        wait(&mut f.ide, "its text", &|s| {
            s.dismiss_messages();
            s.output.log(&id).text() == "picked=undefined"
        });
        let said = host_log(&mut f.ide);
        println!("{said:#?}");
        assert!(said.iter().any(|l| l.starts_with("Hello activated in ")));
        assert!(said.contains(&"[Hello] picked=undefined".to_owned()));
        // It is told places in the file, and goes on after them.
        f.ide.clear_output();
        let ping = vec![json!("hello.ping")];
        call(
            &mut f.ide,
            "ExtHostCommands",
            "$executeContributedCommand",
            ping,
        );
        wait(&mut f.ide, "more", &|s| {
            s.dismiss_messages();
            s.output.log(&id).text() == "picked=undefined"
        });
        f.ide.end_extensions();
        for thread in std::mem::take(&mut f.ide.ext.ending) {
            thread.join().unwrap();
        }
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn the_status_bar_opens_the_log() {
        let mut f = Fixture::new(&["a.rs"]);
        running(&mut f.ide);
        let mut rt = live_window(f.ide);
        crate::testing::click(&mut rt, "status/extensions");
        assert!(rt.state.shows_output() && within(&mut rt, output::VIEW));
        assert_eq!(rt.state.output.chosen(), EXTENSIONS);
    }
}
