//! VS Code's extensions: which are installed, whether they may run in the open folder, and when their host
//! starts, starts again and ends.

pub mod commands;
#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
mod host;
pub mod messages;
#[cfg(feature = "extensions")]
mod native;
#[cfg(not(feature = "extensions"))]
mod off;
mod output;
mod runtime;
mod services;
#[cfg(feature = "extensions")]
mod settings_native;
pub mod status_bar;
#[cfg_attr(not(feature = "extensions"), allow(dead_code))]
mod store;
#[cfg(feature = "extensions")]
mod store_native;
pub mod view;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openide_agent::config::{Config, EditorConfig};
use rune::Tx;
use serde_json::Value;

use crate::app::{Confirm, Effect, Ide, Overlay, Wake, is_on_network};
use crate::bulk::count;
use crate::lsp::transport::short;
use commands::ExtCommands;
use host::{FromHost, Host, Launch, ToHost};
use messages::Messages;
use output::Channels;
pub use runtime::RuntimeDir;
use status_bar::StatusItems;
pub use store::Installed;
use store::{Job, Package, Store};

#[cfg(feature = "extensions")]
use native::start;
#[cfg(not(feature = "extensions"))]
use off::{clean_up, run, start};
#[cfg(feature = "extensions")]
use store_native::{clean_up, run};

#[cfg(all(test, feature = "extensions"))]
pub(crate) use runtime::find;

/// Beside the settings: what extensions store, and their logs.
const DATA: &str = "extensions-data";
/// From the start of a host until it is ready.
const START_TIME: Duration = Duration::from_secs(60);
/// How long a host that stopped waits for its next start, the first time, the second and the third in
/// `RESTART_TIME`. After that it stays stopped.
const RESTARTS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];
const RESTART_TIME: Duration = Duration::from_secs(180);
/// How often a start looks whether the host before it is gone.
const LOOK: Duration = Duration::from_millis(100);
/// What is taken from the host in one poll.
const MOST: usize = 200;
/// Of the lines in `Ide::kept`, from the host.
const MOST_KEPT: usize = 20;
/// The question takes no answer before it was on screen for so long, nor so soon after a key: the user was typing.
const CALM: Duration = Duration::from_millis(500);
const ALLOW: &str = "openide.extensions.allow";
const DENY: &str = "openide.extensions.deny";

/// For a build without the feature `extensions`.
const NO_SUPPORT: &str = "This build of OpenIDE has no extension support.";

/// Gets the answer to a call. Dropped if the host ends before.
pub type Then = Box<dyn FnOnce(&mut Ide, Result<Value, String>)>;

pub struct Ext {
    pub installed: Vec<Installed>,
    pub host: Option<Host>,
    pub state: State,
    /// What the host was started with. Stays while it is to start again and once it stays stopped, so that
    /// nothing but a change tries again.
    runs: Option<Runs>,
    store: Option<Store>,
    /// What the store does for the user now. Until it is done nothing else is asked of it.
    pub busy: Option<&'static str>,
    /// The next list is the end of that. One that was asked for before a change is not.
    list_ends: bool,
    /// Since when it is to change what is installed. Until the list is read again after that, no host starts.
    changing: Option<Instant>,
    /// The change, until the hosts in `ending` are gone: Windows renames no folder that they have files of open.
    job: Option<Job>,
    /// The package that the user is asked about, or will be once no overlay is open.
    package: Option<Box<Package>>,
    /// The open question is about that package.
    asks_install: bool,
    /// The extension that a button, and then the question, is about.
    target: Option<String>,
    /// Why others in the list are left out.
    left_out: Vec<String>,
    /// Why there is no list.
    no_list: Option<String>,
    /// The folder that the open question is about.
    asked: Option<PathBuf>,
    /// The question is to come once no overlay is open. Until it is answered nothing runs.
    ask_due: bool,
    /// Folders whose question was closed without an answer.
    dismissed: HashSet<PathBuf>,
    /// Answers that could not be saved, and what the file said of the folder then. They hold until it says
    /// something else, or the app ends.
    unsaved: HashMap<PathBuf, (bool, Option<bool>)>,
    pub care: Care,
    /// The user ran Restart Extension Host, and the list for that is on its way.
    restarting: bool,
    /// When a host stopped by itself.
    restarts: Vec<Instant>,
    /// With `State::Waiting`. `None` while the store lists what is installed.
    next_start: Option<Instant>,
    /// What the host knows of our own settings.
    editor: EditorConfig,
    /// How many hosts there were.
    number: u64,
    /// When the host was started.
    since: Instant,
    /// Threads that end a host. Each new one waits for them: both would use the same stored state.
    pub ending: Vec<JoinHandle<()>>,
    /// See `Launch::kept`. One for all hosts.
    kept: (Sender<String>, Receiver<String>),
    /// The number of the last call.
    last_id: u64,
    waiting: HashMap<u64, Then>,
    channels: Channels,
    commands: ExtCommands,
    messages: Messages,
    items: StatusItems,
    /// The last press of the user on something of this host, if nothing was pressed or typed since and no command
    /// of ours ran for it. Set it with `note_press`.
    pub pressed: Option<Instant>,
    /// Whether the user knows that there is no runtime.
    no_runtime: bool,
    /// Why they are off, as the log said it last.
    logged_off: Option<String>,
    /// Others in a test, so that nothing runs, and nothing depends on what this machine has.
    start: fn(Launch, Wake) -> Host,
    find: fn() -> Result<RuntimeDir, String>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub enum State {
    #[default]
    Off,
    Starting,
    Running,
    /// For the next start.
    Waiting,
    /// For good. Why.
    Stopped(String),
}

/// What tells an answer to our question, or to a dialog of an extension, from a key or a click that was meant for
/// something else.
#[derive(Default)]
pub struct Care {
    /// When the question was first drawn.
    shown: Cell<Option<Instant>>,
    /// The last key.
    key: Option<Instant>,
    /// Whether that key itself may answer.
    counts: bool,
    /// It was Escape, while the question was open.
    escape: bool,
}

impl Care {
    /// For a new question.
    fn start(&mut self) {
        self.shown.set(None);
        self.escape = false;
    }

    /// Each key, before anything else sees it. One that is held down gives no answer.
    pub fn note_key(&mut self, escape: bool, repeat: bool, now: Instant) {
        self.counts = !repeat && self.is_calm(now);
        self.escape = escape && !repeat;
        self.key = Some(now);
    }

    pub fn note_shown(&self, now: Instant) {
        self.shown.set(self.shown.get().or(Some(now)));
    }

    fn is_calm(&self, now: Instant) -> bool {
        let long_ago = |at: Instant| now.saturating_duration_since(at) >= CALM;
        self.shown.get().is_some_and(long_ago) && self.key.is_none_or(long_ago)
    }

    /// Whether a press counts. `clicks` is 0 for one by a key. Escape closes the question at any time.
    pub fn takes(&self, closes: bool, clicks: u32, now: Instant) -> bool {
        self.is_calm(now) || clicks == 0 && (self.counts || closes && self.escape)
    }
}

/// The button of the folder's question that has the keyboard: a Space that was meant for something else must
/// not allow it.
const SAFE: &str = "confirm/openide.extensions.deny";

fn has_button(c: &Confirm, id: &str) -> bool {
    c.buttons.iter().any(|button| button.1 == id)
}

/// Whether this is the question about the folder.
fn is_question(c: &Confirm) -> bool {
    has_button(c, ALLOW)
}

/// Whether a press on a question or a dialog comes too soon to be meant for it, see `Care`. `safe` keeps the keyboard.
pub fn too_soon(s: &Ide, closes: bool, safe: &str, tx: &mut Tx) -> bool {
    let clicks = tx.press_clicks();
    let too_soon = !s.ext.care.takes(closes, clicks, Instant::now());
    // The press has moved it.
    if too_soon && clicks > 0 {
        tx.focus(safe, false);
    }
    too_soon
}

/// For a question that takes no answer at once, see `Care`: the button that has the keyboard.
pub fn safe_button(c: &Confirm) -> Option<&'static str> {
    if is_question(c) {
        Some(SAFE)
    } else {
        let ours = [view::INSTALL_IT, view::UNINSTALL_IT];
        let ours = ours.iter().any(|id| has_button(c, id));
        ours.then_some(view::KEEP_ALL)
    }
}

#[derive(PartialEq)]
struct Runs {
    folder: Option<PathBuf>,
    /// The id, version and folder of each.
    extensions: Vec<(String, String, PathBuf)>,
}

/// About how many bytes the values take in memory. Stops counting after `most`. It goes by the lengths and not by the
/// room that was set aside, so it can be up to twice as much.
fn weight(values: &[Value], most: usize) -> usize {
    let mut held = size_of_val(values);
    let mut todo: Vec<&Value> = values.iter().collect();
    while held <= most
        && let Some(value) = todo.pop()
    {
        // What an array and an object take beside their values was measured.
        match value {
            Value::String(text) => held += text.len(),
            Value::Array(all) if !all.is_empty() => {
                held += 220 + size_of_val(&all[..]);
                todo.extend(all);
            }
            Value::Object(all) if !all.is_empty() => {
                let keys = all.keys().map(|key| key.len() + size_of::<Value>());
                held += 500 + keys.sum::<usize>();
                todo.extend(all.values());
            }
            _ => {}
        }
    }
    held
}

/// As `State::Stopped` has it.
fn reason(why: &str) -> String {
    short(why).trim_end_matches('.').into()
}

fn find_runtime() -> Result<RuntimeDir, String> {
    let exe = std::env::current_exe().unwrap_or_default();
    runtime::find(std::env::var_os("OPENIDE_EXTHOST_DIR"), &exe)
}

impl Ext {
    pub fn new() -> Ext {
        Ext {
            installed: Vec::new(),
            host: None,
            state: State::Off,
            runs: None,
            store: None,
            busy: None,
            list_ends: false,
            changing: None,
            job: None,
            package: None,
            asks_install: false,
            target: None,
            left_out: Vec::new(),
            no_list: None,
            asked: None,
            ask_due: false,
            dismissed: HashSet::new(),
            unsaved: HashMap::new(),
            care: Care::default(),
            restarting: false,
            restarts: Vec::new(),
            next_start: None,
            editor: EditorConfig::default(),
            number: 0,
            since: Instant::now(),
            ending: Vec::new(),
            kept: channel(),
            last_id: 0,
            waiting: HashMap::new(),
            channels: Channels::default(),
            commands: ExtCommands::default(),
            messages: Messages::default(),
            items: StatusItems::default(),
            pressed: None,
            no_runtime: false,
            logged_off: None,
            start,
            find: match cfg!(test) {
                true => || Err("There is none in a test.".into()),
                false => find_runtime,
            },
        }
    }

    /// The user pressed something of an extension: a row, a button, an item.
    pub fn note_press(&mut self) {
        self.pressed = Some(Instant::now());
        self.messages.unasked = 0;
    }

    /// Whether the keyboard is in the column.
    pub fn note_keyboard(&mut self, inside: bool) {
        self.messages.has_keyboard = inside;
    }

    /// Whether the column still has the element with this key.
    pub fn has_message(&self, key: &str) -> bool {
        self.messages.has(key)
    }

    /// Whether the status bar shows the item with this number.
    pub fn has_item(&self, n: &str) -> bool {
        n.parse().is_ok_and(|n| self.items.shows(n))
    }

    /// Another question took the place of ours.
    pub fn ask_again(&mut self) {
        self.ask_due |= self.asked.take().is_some();
    }

    /// What the settings file says now. If that is something else than as an answer was given, it is newer.
    pub fn file_says(&mut self, folders: &BTreeMap<String, bool>) {
        self.unsaved.retain(|f, (_, was)| says(folders, f) == *was);
    }

    /// The same as the user saved the file as a text: a yes that is not in it was seen not to be.
    pub fn user_says(&mut self, folders: &BTreeMap<String, bool>) {
        self.unsaved.retain(|_, (allowed, _)| !*allowed);
        self.file_says(folders);
    }
}

fn says(folders: &BTreeMap<String, bool>, folder: &Path) -> Option<bool> {
    folder.to_str().and_then(|f| folders.get(f)).copied()
}

impl Ide {
    /// Reads what is installed, for the start of the app.
    pub fn list_extensions(&mut self) {
        let dir = self.cfg_path.parent().unwrap_or(Path::new(""));
        let store = Store::new(dir.to_owned(), self.wake_handle());
        self.ext.store = Some(store);
        self.ask_store("Reading", Job::List);
    }

    /// Starts the host, stops it, or sees to it that the user is asked: whatever fits now. Nothing else starts one.
    /// Never call it for what an agent, a search or a language server did.
    pub fn check_extensions(&mut self) {
        self.check_extensions_at(Instant::now(), false);
    }

    /// `listed`: the store has just read what is installed.
    fn check_extensions_at(&mut self, now: Instant, listed: bool) {
        // Without the settings nobody knows which extensions are disabled.
        if self.cfg_error.is_some() || !self.ext.installed.iter().any(|e| e.has_code) {
            self.stop_host();
            self.ext.ask_due = false;
            return;
        }
        let mut runs = self.may_run();
        let due = self.ext.state == State::Waiting && self.ext.next_start.is_none();
        if runs.is_some() && runs == self.ext.runs && !due {
            return;
        }
        let was = self.ext.runs.take();
        self.stop_host();
        self.ext.ending.retain(|t| !t.is_finished());
        // Not each time that it looks whether the old host is gone.
        if runs.is_none() || self.ext.ending.is_empty() {
            if !self.read_extension_settings() {
                return;
            }
            runs = self.may_run();
            self.ext.ask_due = self.must_ask();
        }
        if runs.is_none() || runs != was {
            self.ext.restarts.clear();
        }
        if self.folder.as_deref().is_some_and(is_on_network) {
            self.log_off("they do not run in a network folder");
        }
        // Before the question: a yes would do nothing.
        let runtime = (self.ext.ask_due || runs.is_some()).then(self.ext.find);
        if let Some(Err(why)) = &runtime {
            self.ext.ask_due = false;
            self.log_off(why);
            if !std::mem::replace(&mut self.ext.no_runtime, true) {
                let why = why.trim_end_matches('.');
                self.add_notice(format!("Extensions are off: {why}."));
            }
            return;
        }
        // The list that comes after a change calls this again.
        if runs.is_none() || self.ext.changing.is_some() {
            return;
        }
        if !self.ext.ending.is_empty() {
            self.ext.runs = runs;
            self.ext.state = State::Waiting;
            self.ext.next_start = Some(now + LOOK);
            return;
        }
        let Some(Ok(runtime)) = runtime else {
            return;
        };
        // Another window may have uninstalled one. `pump_ext` goes on from here.
        if let Some(store) = self.ext.store.as_ref().filter(|_| !listed) {
            store.send(Job::List);
            self.ext.runs = runs;
            self.ext.state = State::Waiting;
            return;
        }
        let launch = Launch {
            runtime,
            data: self.extension_data(),
            folder: self.folder.clone(),
            extensions: self.extensions_with_code().cloned().collect(),
            editor: self.cfg.editor,
            scrub_env: self.key_envs(),
            kept: self.ext.kept.0.clone(),
        };
        self.ext.editor = launch.editor;
        self.ext.host = Some((self.ext.start)(launch, self.wake_handle()));
        self.ext.no_runtime = false;
        self.ext.logged_off = None;
        self.ext.number += 1;
        self.ext.runs = runs;
        self.ext.state = State::Starting;
        self.ext.since = now;
    }

    /// For the click on `Extensions off`.
    fn log_off(&mut self, why: &str) {
        if self.ext.logged_off.as_deref() != Some(why) {
            self.ext.logged_off = Some(why.to_owned());
            let said = format!("Extensions are off: {why}");
            self.output.log(crate::output::EXTENSIONS).push(&said, true);
        }
    }

    fn extension_data(&self) -> PathBuf {
        let data = self.cfg_path.with_file_name(DATA);
        // The host gets another working directory than ours.
        std::path::absolute(&data).unwrap_or(data)
    }

    /// What the user, and extensions themselves, set for extensions.
    pub fn extension_settings_path(&self) -> PathBuf {
        self.extension_data().join("User").join("settings.json")
    }

    pub fn open_extension_settings(&mut self) {
        self.open_own_file(&self.extension_settings_path(), "{}\n");
    }

    /// Has the host read that file again, and tells it our own settings.
    pub fn tell_extension_settings(&mut self) {
        self.ext.editor = self.cfg.editor;
        self.send_host(ToHost::ReadSettings(self.cfg.editor));
    }

    /// The files of output channels are below it.
    fn extension_logs(&self) -> PathBuf {
        self.extension_data().join("logs")
    }

    /// Another window may have disabled an extension or changed an answer. False if the settings cannot be read,
    /// and then all that follows from that is done.
    fn read_extension_settings(&mut self) -> bool {
        let Ok(disk) = Config::load(&self.cfg_path) else {
            self.load_cfg();
            return false;
        };
        let mut disabled = disk.disabled_extensions.clone();
        // One that was disabled here and could not be saved stays so.
        let was = &self.cfg_was.disabled_extensions;
        let ours = self.cfg.disabled_extensions.iter();
        let ours = ours.filter(|id| !was.contains(id) && !disk.disabled_extensions.contains(id));
        disabled.extend(ours.cloned());
        self.cfg.disabled_extensions = disabled;
        self.cfg_was.disabled_extensions = disk.disabled_extensions;
        self.cfg_was.extension_folders = disk.extension_folders.clone();
        self.cfg.extension_folders = disk.extension_folders;
        self.ext.file_says(&self.cfg.extension_folders);
        true
    }

    /// Those that are not disabled and have something to run.
    fn extensions_with_code(&self) -> impl Iterator<Item = &Installed> {
        let all = self.ext.installed.iter();
        all.filter(|e| e.has_code && !self.is_disabled(&e.id))
    }

    fn is_disabled(&self, id: &str) -> bool {
        let mut off = self.cfg.disabled_extensions.iter();
        off.any(|other| other.to_lowercase() == id)
    }

    /// `None` if nothing may run, or there is nothing to.
    fn may_run(&self) -> Option<Runs> {
        if let Some(folder) = &self.folder {
            let asking = self.ext.ask_due || self.ext.asked.is_some();
            let allowed = self.extensions_allowed(folder) == Some(true);
            if asking || !allowed || is_on_network(folder) {
                return None;
            }
        }
        let all = self.extensions_with_code();
        let all = all.map(|e| (e.id.clone(), e.version.clone(), e.folder.clone()));
        let extensions: Vec<_> = all.collect();
        let folder = self.folder.clone();
        (!extensions.is_empty()).then_some(Runs { folder, extensions })
    }

    /// Whether the question is still to come. Without a folder there is nothing foreign to protect from.
    fn must_ask(&self) -> bool {
        let Some(folder) = self.folder.as_ref().filter(|f| !is_on_network(f)) else {
            return false;
        };
        let new =
            || self.extensions_allowed(folder).is_none() && !self.ext.dismissed.contains(folder);
        self.ext.asked.is_none()
            && self.extensions_with_code().next().is_some()
            && (self.ext.ask_due || new())
    }

    /// `None` if the user was not asked, or did not answer. `folder` is the real path.
    fn extensions_allowed(&self, folder: &Path) -> Option<bool> {
        // This answer is newer than what is saved.
        let unsaved = self.ext.unsaved.get(folder).map(|(allowed, _)| *allowed);
        unsaved.or_else(|| says(&self.cfg.extension_folders, folder))
    }

    fn shows_question(&self) -> bool {
        matches!(&self.overlay, Overlay::Confirm(c) if is_question(c))
    }

    fn ask_extensions(&mut self) {
        self.ext.ask_due = false;
        self.ext.asked.clone_from(&self.folder);
        self.ext.care.start();
        self.overlay = Overlay::Confirm(Confirm {
            message: "Run extensions in this folder? They can read and change your files and start programs.".into(),
            buttons: vec![
                ("Run Extensions", ALLOW),
                ("Not in This Folder", DENY),
            ],
            // It comes by itself, wherever the user is.
            focus: self.back,
        });
        self.effects.push(Effect::Focus(SAFE));
    }

    pub fn answer_extensions(&mut self, allow: bool) {
        let Some(folder) = self.ext.asked.take() else {
            return;
        };
        if self.folder.as_ref() == Some(&folder) {
            if self.remember_answer(&folder, allow, |c| &mut c.extension_folders) {
                self.ext.unsaved.remove(&folder);
            } else {
                let disk = Config::load(&self.cfg_path);
                let disk = disk.map(|c| c.extension_folders);
                let was = says(
                    disk.as_ref().unwrap_or(&self.cfg.extension_folders),
                    &folder,
                );
                self.ext.unsaved.insert(folder, (allow, was));
            }
            self.check_extensions();
        }
    }

    /// The question was closed. An answer from before holds; without one it comes again only after the next
    /// start of the app, or if the user wants the host.
    pub fn dismiss_extensions(&mut self) {
        if let Some(folder) = self.ext.asked.take() {
            if self.extensions_allowed(&folder).is_none() {
                self.ext.dismissed.insert(folder);
            }
            self.check_extensions();
        }
    }

    /// Asks again about the open folder. Until there is an answer nothing runs.
    pub fn ask_about_extensions(&mut self) {
        if self.folder.is_none() {
            return self.add_notice(
                "No folder is open. Without one extensions run, and there is nothing to ask."
                    .into(),
            );
        }
        self.ext.ask_due = true;
        self.ext.no_runtime = false;
        self.check_extensions();
        self.say_why_off();
    }

    /// After a command of the user that can do nothing.
    fn say_why_off(&mut self) {
        if self.ext.state != State::Off || self.ext.ask_due {
            return;
        }
        let folder = self.folder.as_deref();
        let why = if let Some(why) = &self.cfg_error {
            why.clone()
        } else if self.ext.installed.is_empty() {
            match self.ext.left_out.first() {
                Some(why) => format!("No extension is installed that can be used. {why}"),
                None => "No extension is installed.".into(),
            }
        } else if self.extensions_with_code().next().is_none() {
            "No extension that is installed and enabled has anything to run.".into()
        } else if folder.is_some_and(is_on_network) {
            "Extensions do not run in a network folder.".into()
        } else if folder.is_some_and(|f| self.extensions_allowed(f) == Some(false)) {
            "Extensions may not run in this folder. Run \"Change Extension Permission for This Folder\" to change that.".into()
        } else {
            // There is no runtime, which `check_extensions` said.
            return;
        };
        self.add_notice(why);
    }

    pub fn restart_extensions(&mut self) {
        self.stop_host();
        if let Some(folder) = &self.folder {
            self.ext.dismissed.remove(folder);
        }
        self.ext.no_runtime = false;
        self.ext.messages.unasked = 0;
        self.ext.channels.failed.clear();
        // Also if there was nothing the last time. `pump_ext` goes on from here.
        if let Some(store) = &self.ext.store {
            store.send(Job::List);
            self.ext.restarting = true;
            self.ext.state = State::Waiting;
            return;
        }
        self.check_extensions();
        self.say_why_off();
    }

    /// The user has enough of their messages. As after a host that stopped too often, nothing but a change or the
    /// command starts one again.
    pub fn stop_extensions(&mut self) {
        self.end_host();
        self.ext.next_start = None;
        self.ext.state = State::Stopped("you stopped them".into());
        self.add_notice(
            "Extensions stopped. Run \"Restart Extension Host\" to start them again.".into(),
        );
    }

    /// After `extension_folders` changed: the user may have taken the folder out. Starts nothing.
    pub fn check_extension_folder(&mut self) {
        let folder = self.folder.as_deref();
        if folder.is_some_and(|f| self.extensions_allowed(f) != Some(true)) {
            self.stop_host();
        }
    }

    /// Another folder: all that belongs to the one before goes.
    pub fn leave_extensions(&mut self) {
        self.stop_host();
        self.ext.ask_due = false;
        if self.ext.asked.take().is_some() && self.shows_question() {
            self.overlay = Overlay::None;
        }
    }

    /// The window closes, and may poll once more: nothing starts or asks after this.
    pub fn end_extensions(&mut self) {
        self.stop_host();
        self.ext.ask_due = false;
        self.ext.installed.clear();
        self.ext.store = None;
        self.ext.job = None;
        self.ext.package = None;
    }

    fn stop_host(&mut self) {
        self.end_host();
        self.ext.state = State::Off;
        self.ext.runs = None;
        self.ext.next_start = None;
    }

    /// Takes it out at once, so that nothing it still says counts. It ends on its thread.
    fn end_host(&mut self) {
        if let Some(host) = self.ext.host.take() {
            self.ext.ending.push(host.stop());
            self.forget_host();
        }
    }

    /// What belongs to the host that went. Everything that keeps something of a host drops it here.
    fn forget_host(&mut self) {
        self.ext.waiting.clear();
        self.ext.commands = ExtCommands::default();
        self.ext.pressed = None;
        self.ext.items.clear();
        self.leave_item();
        self.forget_messages();
        self.forget_channels();
    }

    /// It stopped by itself, or had to be stopped.
    fn host_closed(&mut self, why: &str, now: Instant) {
        let ready = self.ext.state == State::Running;
        self.end_host();
        let said = format!("Extension host stopped: {why}");
        self.output.log(crate::output::EXTENSIONS).push(&said, true);
        let restarts = &mut self.ext.restarts;
        // One that never gets ready takes a third of the time for each start, so it would go on for ever.
        if ready {
            restarts.retain(|t| now.saturating_duration_since(*t) < RESTART_TIME);
        }
        if let Some(wait) = RESTARTS.get(restarts.len()) {
            restarts.push(now);
            self.ext.next_start = Some(now + *wait);
            self.ext.state = State::Waiting;
            return;
        }
        self.stay_stopped(why);
    }

    /// Until the user tries again, or something changes.
    fn stay_stopped(&mut self, why: &str) {
        let why = reason(why);
        self.ext.state = State::Stopped(why.clone());
        self.add_notice(format!(
            "Extensions stopped: {why}. Run \"Restart Extension Host\" to try again."
        ));
    }

    /// What was known to be installed stays, and nothing starts. A host that runs goes on.
    /// `changed`: it was to be the end of a change.
    fn list_failed(&mut self, why: &str, changed: bool) {
        let restarting = std::mem::take(&mut self.ext.restarting);
        // A build without extensions has no other list, which is news only to who asks.
        if cfg!(not(feature = "extensions")) {
            self.stop_host();
            if restarting {
                self.add_notice(why.into());
            }
            return;
        }
        let awaited = restarting
            || self.ext.state == State::Waiting
            || self.ext.installed.is_empty()
            || changed && self.may_run().is_some();
        if awaited && self.ext.host.is_none() {
            self.stop_host();
            self.ext.runs = self.may_run();
            self.log_off(why);
            self.stay_stopped(why);
        }
    }

    /// What hosts, also ones that were stopped, said of their settings file. The user has to take these lines away.
    fn pump_kept(&mut self) -> bool {
        let said: Vec<_> = self.ext.kept.1.try_iter().collect();
        for said in &said {
            if self.kept.contains(said) {
                continue;
            }
            if self.kept.len() < MOST_KEPT {
                self.kept.push(said.clone());
            } else {
                self.output.log(crate::output::EXTENSIONS).push(said, true);
            }
        }
        !said.is_empty()
    }

    /// Takes in what the store and the host sent.
    pub fn pump_ext(&mut self) -> bool {
        self.ext.ending.retain(|t| !t.is_finished());
        let mut hit = self.pump_channels() | self.pump_kept();
        while let Some(done) = self.ext.store.as_ref().and_then(Store::try_recv) {
            hit = true;
            self.store_did(done);
        }
        // This runs after each handler, so whatever changes them has not to say so.
        if self.ext.host.is_some() && self.ext.editor != self.cfg.editor {
            self.tell_extension_settings();
        }
        let Some(host) = &self.ext.host else {
            return hit;
        };
        let (said, more) = host.take(MOST);
        let number = self.ext.number;
        for m in said {
            // Stopped by one before this, and maybe another started: the rest does not count.
            if self.ext.host.is_none() || self.ext.number != number {
                break;
            }
            match m {
                FromHost::Ready => {
                    self.ext.state = State::Running;
                    self.offer_commands();
                    hit = true;
                }
                FromHost::Call {
                    req,
                    service,
                    method,
                    args,
                } => {
                    self.take_call(req, service, &method, &args);
                    hit |= match service {
                        // `tick_ext` says when.
                        "MainThreadStatusBar" => false,
                        "MainThreadConsole" | "MainThreadErrors" => self.shows_output(),
                        _ => true,
                    };
                }
                FromHost::Saw {
                    service,
                    method,
                    args,
                } => {
                    self.take_seen(service, &method, &args);
                    // That one makes a notice.
                    hit |= method == "$onExtensionActivationError" || self.shows_output();
                }
                FromHost::Log(line) => {
                    self.log_host("", &line, false);
                    hit |= self.shows_output();
                }
                FromHost::Reply { id, result } => {
                    if let Some(then) = self.ext.waiting.remove(&id) {
                        then(self, result);
                        hit = true;
                    }
                }
                FromHost::Closed(why) => {
                    self.host_closed(&why, Instant::now());
                    hit = true;
                }
                FromHost::Cancel(_) => {}
            }
        }
        self.close_host_log();
        self.list_commands();
        if more {
            (self.wake_handle())();
        }
        hit
    }

    /// A call that `services::SERVICES` leaves to the app. It needs one answer, now or later: without one the
    /// extension waits for ever.
    fn take_call(&mut self, req: u32, service: &str, method: &str, args: &[Value]) {
        let arg = args.first().unwrap_or(&Value::Null);
        let result = match service {
            "MainThreadCommands" => return self.take_command_call(req, method, args),
            "MainThreadMessageService" => return self.take_message(req, args),
            "MainThreadOutputService" => self.take_output_call(method, args),
            "MainThreadLogger" => self.take_logger_call(method, args),
            "MainThreadConsole" => {
                self.log_console(arg);
                Ok(Value::Null)
            }
            "MainThreadErrors" => {
                self.log_error(arg);
                Ok(Value::Null)
            }
            "MainThreadStatusBar" => self.take_status_call(method, args),
            // A new service goes above.
            _ => {
                self.log_missing(service, method);
                Ok(Value::Null)
            }
        };
        self.send_host(ToHost::Answer { req, result });
    }

    /// False if there is no host, or not any more: it did not take what was sent before.
    fn send_host(&mut self, m: ToHost) -> bool {
        let Some(host) = &self.ext.host else {
            return false;
        };
        let sent = host.send(m);
        if !sent {
            self.host_closed("it stopped reading", Instant::now());
        }
        sent
    }

    /// Calls something in the host. False if it does not run, and then `then` is dropped.
    pub fn call_host(
        &mut self,
        service: &'static str,
        method: &'static str,
        args: Vec<Value>,
        then: Then,
    ) -> bool {
        self.ext.last_id += 1;
        let id = self.ext.last_id;
        let call = ToHost::Call {
            id,
            service,
            method,
            args,
        };
        let sent = self.ext.state == State::Running && self.send_host(call);
        if sent {
            self.ext.waiting.insert(id, then);
        }
        sent
    }

    /// Does what is due. Whether the state changed, and when to call this again.
    pub fn tick_ext(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut hit = false;
        if self.ext.next_start.take_if(|at| *at <= now).is_some() {
            self.check_extensions_at(now, false);
            hit = true;
        }
        let late = self.ext.since + START_TIME;
        if self.ext.state == State::Starting && late <= now {
            self.host_closed("it did not start in time", now);
            hit = true;
        }
        // Another question or a list took its place.
        if self.ext.asked.is_some() && !self.shows_question() {
            self.ext.ask_again();
        }
        // One at a time. As the other closes, this runs again.
        if self.ext.ask_due && !self.has_overlay() {
            self.ask_extensions();
            hit = true;
        }
        // The same for the question about a package.
        self.ext.asks_install &=
            matches!(&self.overlay, Overlay::Confirm(c) if has_button(c, view::INSTALL_IT));
        if self.ext.package.is_some() && self.ext.busy.is_none() && !self.has_overlay() {
            self.ask_install();
            hit = true;
        }
        let late = (self.ext.state == State::Starting).then_some(late);
        let (changed, message) = self.tick_messages(now);
        hit |= changed;
        let (changed, items) = self.ext.items.tick(now);
        hit |= changed;
        let read = self.tick_channels(now);
        let next = self.ext.next_start.or(late);
        let lists = self.list_due(now);
        let next = [next, self.start_change(now), message, items, read, lists];
        (hit, next.into_iter().flatten().min())
    }

    /// For the status bar.
    pub fn extension_status(&self) -> Option<String> {
        let said = match &self.ext.state {
            State::Starting | State::Waiting => "Extensions starting".into(),
            State::Stopped(_) => "Extensions stopped".into(),
            State::Running => count(self.ext.runs.as_ref()?.extensions.len(), "extension"),
            State::Off => {
                let network = self.folder.as_deref().is_some_and(is_on_network);
                let denied = |f| self.extensions_allowed(f) == Some(false);
                let denied = self.folder.as_deref().is_some_and(denied);
                let off = network || self.ext.no_runtime && !denied;
                let any = self.cfg_error.is_none() && self.extensions_with_code().next().is_some();
                (off && any).then(|| "Extensions off".into())?
            }
        };
        Some(said)
    }

    /// As if the folder was allowed and the host had just been started with these. It is `Starting` until the
    /// fake says `Ready`.
    #[cfg(test)]
    pub fn attach_fake_host(&mut self, extensions: Vec<Installed>) -> host::Fake {
        if let Some(folder) = self.folder.clone() {
            assert!(self.remember_answer(&folder, true, |c| &mut c.extension_folders));
        }
        self.stop_host();
        self.ext.installed = extensions;
        let (host, fake) = Host::fake();
        self.ext.host = Some(host);
        self.ext.editor = self.cfg.editor;
        self.ext.number += 1;
        self.ext.runs = self.may_run();
        assert!(self.ext.runs.is_some(), "nothing in them to run");
        self.ext.state = State::Starting;
        self.ext.since = Instant::now();
        fake
    }
}

/// What is in the folder `extensions`.
#[cfg(all(test, feature = "extensions"))]
pub(crate) fn installed(dir: &Path) -> Vec<Installed> {
    match run(dir, Job::List) {
        store::Done::Listed(Ok((all, why))) if why.is_empty() => all,
        store::Done::Listed(Ok((_, why))) => panic!("{why:?}"),
        store::Done::Listed(Err(why)) => panic!("{why}"),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rune::{Key, KeyEvent, Mods, Tx};
    use serde_json::json;

    use super::host::Fake;
    use super::*;
    use crate::app::on_close_request;
    use crate::commands::{Commands, PLACES};
    use crate::testing::{Fixture, click, live_window, window};

    const CHANGE: &str = "openide.extensions.changeFolder";
    const CANCEL: &str = "openide.confirm.cancel";
    const RESTART: &str = "workbench.action.restartExtensionHost";

    thread_local! {
        /// Each start in this test.
        static STARTED: RefCell<Vec<(Launch, Fake)>> = const { RefCell::new(Vec::new()) };
    }

    fn fake_start(launch: Launch, _: Wake) -> Host {
        let (host, fake) = Host::fake();
        STARTED.with_borrow_mut(|all| all.push((launch, fake)));
        host
    }

    /// How often, and with which extensions the last time.
    pub(super) fn starts() -> (usize, Vec<String>) {
        STARTED.with_borrow(|all| {
            let last = all.last().map(|(launch, _)| launch);
            let ids = last.map(|l| l.extensions.iter().map(|e| e.id.clone()).collect());
            (all.len(), ids.unwrap_or_default())
        })
    }

    fn count_starts() -> usize {
        starts().0
    }

    pub(super) fn say(m: FromHost) {
        STARTED.with_borrow(|all| all.last().unwrap().1.say.send(m).unwrap());
    }

    pub(super) fn extension(id: &str, has_code: bool) -> Installed {
        Installed {
            id: id.into(),
            name: id.into(),
            version: "1.0.0".into(),
            publisher: "me".into(),
            about: String::new(),
            folder: id.into(),
            manifest: Arc::new(json!({})),
            has_code,
            needs: Vec::new(),
            commands: Vec::new(),
        }
    }

    pub(super) fn prepare(ide: &mut Ide, extensions: Vec<Installed>) {
        ide.ext.start = fake_start;
        ide.ext.find = || Ok(RuntimeDir { root: "".into() });
        ide.ext.installed = extensions;
        // It would list what is there.
        ide.ext.store = None;
        ide.check_extensions();
        tick(ide);
    }

    /// With these as the store has listed them.
    pub(super) fn with(extensions: Vec<Installed>) -> Fixture {
        let mut f = Fixture::new(&["a.txt", "a.rs"]);
        prepare(&mut f.ide, extensions);
        f
    }

    fn one() -> Vec<Installed> {
        vec![extension("me.first", true)]
    }

    fn running() -> Fixture {
        let mut f = with(one());
        f.answer(ALLOW);
        say(FromHost::Ready);
        f.ide.pump_ext();
        assert_eq!(f.ide.ext.state, State::Running);
        f
    }

    fn escape(f: &mut Fixture) {
        assert!(f.asks());
        f.ide.overlay = Overlay::None;
        f.run(CANCEL);
    }

    /// Until the hosts from before are gone, which only a thread knows. Then what is due.
    pub(super) fn tick(ide: &mut Ide) {
        tick_at(ide, Duration::from_millis(200));
    }

    fn tick_at(ide: &mut Ide, later: Duration) {
        while ide.ext.ending.iter().any(|t| !t.is_finished()) {
            std::thread::sleep(Duration::from_millis(1));
        }
        ide.tick(Instant::now() + later);
    }

    pub(super) fn saved(f: &Fixture) -> Config {
        Config::load(&f.ide.cfg_path).unwrap()
    }

    fn folder(f: &Fixture) -> String {
        let folder = f.ide.folder.as_ref().unwrap();
        folder.to_str().unwrap().to_owned()
    }

    pub(super) fn notice(ide: &Ide) -> &str {
        ide.notice.as_deref().unwrap_or_default()
    }

    #[test]
    fn nothing_starts_before_the_answer() {
        let mut f = with(one());
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question")
        };
        assert_eq!(
            c.message,
            "Run extensions in this folder? They can read and change your files and start programs."
        );
        let labels: Vec<_> = c.buttons.iter().map(|b| b.0).collect();
        assert_eq!(labels, ["Run Extensions", "Not in This Folder"]);
        f.ide.check_extensions();
        tick(&mut f.ide);
        assert_eq!((count_starts(), f.ide.extension_status()), (0, None));
        // Another window has written something since.
        let mut other = saved(&f);
        other.dark = Some(true);
        other.save(&f.ide.cfg_path).unwrap();
        f.answer(ALLOW);
        assert_eq!(starts(), (1, vec!["me.first".to_owned()]));
        let now = saved(&f);
        assert_eq!(now.extension_folders, [(folder(&f), true)].into());
        assert_eq!(now.dark, Some(true));
        STARTED.with_borrow(|all| {
            let launch = &all[0].0;
            assert_eq!(launch.folder, f.ide.folder);
            assert_eq!(launch.data, f.ide.cfg_path.with_file_name(DATA));
        });
        let status = |ide: &Ide| ide.extension_status().unwrap();
        assert_eq!(status(&f.ide), "Extensions starting");
        say(FromHost::Ready);
        assert!(f.ide.pump_ext());
        assert_eq!(status(&f.ide), "1 extension");

        // The next start of the app asks nothing.
        let mut ide = Ide::new(f.ide.cfg_path.clone());
        ide.open_start(None);
        prepare(&mut ide, one());
        assert!(matches!(ide.overlay, Overlay::None) && count_starts() == 2);
    }

    #[test]
    fn an_app_without_extensions_is_as_before() {
        for extensions in [vec![], vec![extension("me.theme", false)]] {
            let mut f = with(extensions);
            assert!(!f.asks() && f.ide.notice.is_none() && count_starts() == 0);
            let none = f.ide.ext.installed.is_empty();
            for id in [CHANGE, RESTART] {
                f.ide.notice = None;
                f.run(id);
                tick(&mut f.ide);
                let said = match none {
                    true => "No extension is installed.",
                    false => "No extension that is installed and enabled has anything to run.",
                };
                assert_eq!(notice(&f.ide), said);
            }
            assert!(!f.asks() && count_starts() == 0);
            assert_eq!(f.ide.extension_status(), None);
            assert_eq!(f.ide.tick_ext(Instant::now()), (false, None));
        }
    }

    #[test]
    fn saving_the_file_tells_the_host() {
        let mut f = running();
        // How often the host was told to read it, and the last tab size it got.
        let told = |f: &mut Fixture| {
            f.ide.pump_ext();
            STARTED.with_borrow(|all| {
                let sent: Vec<_> = all.last().unwrap().1.sent.try_iter().collect();
                let read = sent.iter().filter_map(|m| match m {
                    ToHost::ReadSettings(editor) => Some(editor.tab_size),
                    _ => None,
                });
                let read: Vec<_> = read.collect();
                (read.len(), read.last().copied())
            })
        };
        assert_eq!(told(&mut f), (0, None));
        let file = f.dir.path().join("cfg/extensions-data/User/settings.json");
        f.run("openide.extensions.openSettings");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{}\n");
        assert!(f.ide.effects.contains(&Effect::Focus("editor/code")));
        assert_eq!(told(&mut f), (0, None));
        let i = f.ide.active.unwrap();
        f.ide.docs[i].text.replace_text("{\"a\": 1}");
        f.run("workbench.action.files.save");
        assert_eq!(told(&mut f), (1, Some(4)));
        // It is opened as it is.
        f.run("openide.extensions.openSettings");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{\"a\": 1}");
        // Our own settings, from the page, and as the user saved the file.
        f.ide.set_editor(|e| e.tab_size = 2);
        assert_eq!(told(&mut f), (1, Some(2)));
        let mut cfg = saved(&f);
        cfg.change_editor(|e| e.tab_size = 8);
        cfg.save(&f.ide.cfg_path).unwrap();
        // As a document has it: the temp folder may be named by a short name or a link.
        let real = crate::app::canonical_file(&f.ide.cfg_path).unwrap();
        f.ide.saved(&real);
        let why = (&f.ide.notice, &f.ide.cfg_error, &f.ide.ext.state);
        let why = format!("{why:?}");
        assert_eq!(told(&mut f), (1, Some(8)), "{why}");
        assert_eq!(told(&mut f), (0, None));
        // Another program has the file to itself as the app reads it, for a moment.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            cfg.change_editor(|e| e.tab_size = 3);
            cfg.save(&f.ide.cfg_path).unwrap();
            let mut options = fs::File::options();
            let held = options.read(true).share_mode(0).open(&f.ide.cfg_path);
            let held = held.unwrap();
            let holds = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                drop(held);
            });
            f.ide.saved(&real);
            holds.join().unwrap();
            assert_eq!(told(&mut f), (1, Some(3)), "{:?}", f.ide.cfg_error);
        }
        assert_eq!(count_starts(), 1);
        // Without a host it is only saved.
        f.ide.end_extensions();
        f.ide.saved(&crate::app::canonical_file(&file).unwrap());
        assert!(f.ide.notice.is_none());
    }

    #[test]
    fn an_unreadable_config_starts_nothing() {
        for open in [true, false] {
            let mut f = running();
            if !open {
                f.ide.close_folder();
                tick(&mut f.ide);
            }
            let before = count_starts();
            assert!(f.ide.ext.host.is_some(), "{open}");
            // Another program did it: seen at the next start of a host.
            fs::write(&f.ide.cfg_path, "{").unwrap();
            f.run(RESTART);
            tick(&mut f.ide);
            assert!(notice(&f.ide).contains("Could not read"));
            assert!(f.ide.ext.host.is_none() && f.ide.ext.state == State::Off);
            assert!(!f.asks() && f.ide.extension_status().is_none());
            fs::write(&f.ide.cfg_path, "{}").unwrap();
            f.ide.load_cfg();
            tick(&mut f.ide);
            // The file does not name the folder any more.
            assert_eq!((f.asks(), count_starts() > before), (open, !open));

            // The user did it.
            let mut f = running();
            if !open {
                f.ide.close_folder();
                tick(&mut f.ide);
            }
            fs::write(&f.ide.cfg_path, "{").unwrap();
            f.ide.load_cfg();
            assert!(f.ide.ext.host.is_none() && f.ide.ext.state == State::Off);
            // Nor does the start of the app.
            let mut ide = Ide::new(f.ide.cfg_path.clone());
            let before = count_starts();
            prepare(&mut ide, one());
            assert_eq!(count_starts(), before);
        }
    }

    #[test]
    fn no_starts_and_asks_nothing_again() {
        let mut f = with(one());
        f.answer(DENY);
        assert_eq!(saved(&f).extension_folders, [(folder(&f), false)].into());
        for _ in 0..2 {
            f.run(RESTART);
            tick(&mut f.ide);
            assert!(!f.asks() && count_starts() == 0);
            assert_eq!(f.ide.extension_status(), None);
            assert!(notice(&f.ide).contains("Change Extension Permission for This Folder"));
        }
        // Until the user wants to be asked.
        f.run(CHANGE);
        tick(&mut f.ide);
        f.answer(ALLOW);
        assert_eq!(count_starts(), 1);
    }

    #[test]
    fn a_good_save_starts_a_host_that_a_failed_read_stopped() {
        let mut f = running();
        let good = fs::read(&f.ide.cfg_path).unwrap();
        fs::write(&f.ide.cfg_path, "{").unwrap();
        assert!(!f.ide.save_cfg() && f.ide.ext.host.is_none());
        fs::write(&f.ide.cfg_path, good).unwrap();
        assert!(f.ide.save_cfg());
        tick(&mut f.ide);
        assert_eq!(count_starts(), 2);
    }

    #[test]
    fn asking_again_stops_the_host() {
        let mut f = running();
        for (answer, runs) in [(CANCEL, true), (DENY, false)] {
            f.run(CHANGE);
            assert!(f.ide.ext.host.is_none());
            tick(&mut f.ide);
            f.ide.check_extensions();
            assert!(f.asks() && f.ide.ext.host.is_none());
            match answer {
                CANCEL => escape(&mut f),
                _ => f.answer(answer),
            }
            tick(&mut f.ide);
            assert_eq!(f.ide.ext.host.is_some(), runs, "{answer}");
        }
    }

    #[test]
    fn escape_asks_again_only_after_a_restart() {
        let mut f = with(one());
        escape(&mut f);
        f.ide.check_extensions();
        tick(&mut f.ide);
        assert!(!f.asks() && count_starts() == 0);
        assert!(saved(&f).extension_folders.is_empty());
        let mut ide = Ide::new(f.ide.cfg_path.clone());
        ide.open_start(None);
        prepare(&mut ide, one());
        assert!(matches!(ide.overlay, Overlay::Confirm(_)));
        // Or if the user starts the host.
        f.run(RESTART);
        tick(&mut f.ide);
        assert!(f.asks());
    }

    #[test]
    fn a_question_that_closing_the_window_replaced_comes_again() {
        let mut f = with(one());
        f.ide.overlay = Overlay::None;
        f.open("a.txt");
        f.edit();
        f.run("workbench.action.closeWindow");
        f.run(ALLOW);
        assert_eq!(count_starts(), 0);
        f.answer(CANCEL);
        tick(&mut f.ide);
        f.answer(DENY);
    }

    #[test]
    fn no_folder_needs_no_question() {
        let mut f = running();
        f.ide.close_folder();
        tick(&mut f.ide);
        assert!(!f.asks() && count_starts() == 2);
        STARTED.with_borrow(|all| assert_eq!(all[1].0.folder, None));
    }

    #[cfg(windows)]
    #[test]
    fn a_network_folder_runs_none() {
        let mut f = with(vec![]);
        for root in [r"\\?\UNC\host.invalid\s\work", r"\\host.invalid\s\work"] {
            f.ide.folder = Some(root.into());
            let mut cfg = saved(&f);
            for allowed in [false, true] {
                if allowed {
                    cfg.extension_folders.insert(root.into(), true);
                    cfg.save(&f.ide.cfg_path).unwrap();
                }
                prepare(&mut f.ide, one());
                f.run(CHANGE);
                tick(&mut f.ide);
                assert!(!f.asks() && count_starts() == 0);
                assert_eq!(f.ide.extension_status().unwrap(), "Extensions off");
                let said = "Extensions do not run in a network folder.";
                assert_eq!(notice(&f.ide), said);
            }
        }
        let log = f.ide.output.log(crate::output::EXTENSIONS).text();
        assert_eq!(log.matches("network folder").count(), 1);
    }

    #[test]
    fn the_question_waits_for_another() {
        let mut f = Fixture::new(&["a.rs"]);
        let bin = f.dir.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("rust-analyzer.exe"), "no program").unwrap();
        fs::write(bin.join("rust-analyzer"), "no program").unwrap();
        f.ide.lsp.path = bin.into();
        let path = f.path("a.rs");
        f.ide.open_for_user(&path);
        prepare(&mut f.ide, one());
        assert!(f.ide.lsp.asked.is_some() && f.ide.ext.asked.is_none());
        f.answer("openide.lsp.deny");
        tick(&mut f.ide);
        f.answer(ALLOW);
        assert_eq!(count_starts(), 1);
    }

    /// In the window, as the user types. The question comes in the middle of it.
    #[test]
    fn the_question_does_not_take_a_space() {
        let mut f = with(vec![]);
        f.open("a.txt");
        let mut rt = live_window(f.ide);
        rt.update(|s, _| prepare(s, one()));
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        let at = std::cell::Cell::new(false);
        rt.update(|_, tx| at.set(tx.focus_within("confirm/openide.extensions.deny")));
        assert!(at.get());
        let now = Instant::now();
        rt.state.ext.care.shown.set(Some(now));
        let space = || KeyEvent {
            key: Key::Text(" ".into()),
            mods: Mods::NONE,
        };
        rt.key(space());
        rt.frame(0.3);
        click(&mut rt, "confirm/openide.extensions.allow");
        assert_eq!(count_starts(), 0);
        let folders = Config::load(&rt.state.cfg_path).unwrap().extension_folders;
        assert!(folders.is_empty() && matches!(rt.state.overlay, Overlay::Confirm(_)));
        // Once the user has seen it.
        let before = now.checked_sub(CALM).unwrap();
        rt.state.ext.care.shown.set(Some(before));
        rt.state.ext.care.key = Some(before);
        rt.key(space());
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::None));
        let folders = Config::load(&rt.state.cfg_path).unwrap().extension_folders;
        assert!(folders.len() == 1 && folders.values().all(|allowed| !allowed));
        // Escape needs no time.
        rt.update(|s, _| {
            s.ask_about_extensions();
            tick(s);
        });
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        let key = Key::Escape;
        rt.key(KeyEvent {
            key,
            mods: Mods::NONE,
        });
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::None) && count_starts() == 0);
    }

    #[test]
    fn an_answer_counts_once_the_user_can_have_read_the_question() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        // One that is not drawn yet takes none.
        let mut care = Care::default();
        assert!(!care.takes(false, 1, at(9000)));
        care.note_shown(at(1000));
        care.note_shown(at(1400)); // each frame
        assert!(!care.takes(false, 1, at(1499)) && care.takes(false, 1, at(1500)));

        // A key that comes long enough after the one before it, and is no repeat.
        let mut key = |ms, repeat| {
            care.note_key(false, repeat, at(ms));
            care.takes(false, 0, at(ms))
        };
        assert!(!key(1300, false) && !key(1500, false) && !key(1999, false));
        assert!(key(2499, false) && !key(2600, false) && !key(9000, true));
        // Nor does a click so soon after a key.
        assert!(!care.takes(false, 1, at(9499)) && care.takes(false, 1, at(9500)));

        // Escape closes it at once, and only that.
        let mut care = Care::default();
        care.note_shown(at(0));
        care.note_key(true, false, at(1));
        assert!(care.takes(true, 0, at(1)) && !care.takes(false, 0, at(1)));
        assert!(!care.takes(true, 1, at(1)));
        care.note_key(false, false, at(2));
        assert!(!care.takes(true, 0, at(2)));
        // Held down since it closed something else.
        care.note_key(true, true, at(3));
        assert!(!care.takes(true, 0, at(3)));
    }

    /// What another window uninstalled does not start here.
    #[cfg(feature = "extensions")]
    #[test]
    fn a_start_lists_what_is_installed_again() {
        let mut f = with(vec![]);
        let dir = f.ide.cfg_path.with_file_name("extensions");
        let installed = crate::testing::install_hello(&dir);
        f.ide.list_extensions();
        crate::testing::poll_until(&mut f.ide, |s| !s.ext.installed.is_empty());
        assert_eq!(f.ide.ext.installed[0].id, installed[0].id);
        tick(&mut f.ide);
        f.answer(ALLOW);
        assert_eq!((count_starts(), &f.ide.ext.state), (0, &State::Waiting));
        crate::testing::poll_until(&mut f.ide, |s| s.ext.host.is_some());
        assert_eq!(starts(), (1, vec!["openide.hello".to_owned()]));
        fs::write(dir.join("extensions.json"), "[]").unwrap();
        f.run(RESTART);
        crate::testing::poll_until(&mut f.ide, |s| s.ext.installed.is_empty());
        tick(&mut f.ide);
        assert!(count_starts() == 1 && f.ide.ext.state == State::Off);
        // Installed again there: the user can start it without starting the app again.
        crate::testing::install_hello(&dir);
        f.run(RESTART);
        crate::testing::poll_until(&mut f.ide, |s| s.ext.host.is_some());
        assert_eq!(starts(), (2, vec!["openide.hello".to_owned()]));
    }

    #[cfg(not(feature = "extensions"))]
    #[test]
    fn a_build_without_extensions_says_so_only_when_asked() {
        let mut ide = Fixture::new(&[]).ide;
        ide.list_extensions();
        let start = Instant::now();
        while !ide.pump_ext() {
            assert!(start.elapsed().as_secs() < 30);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!((notice(&ide), ide.extension_status()), ("", None));
        assert!(Commands::run(&mut ide, RESTART));
        crate::testing::poll_until(&mut ide, |s| s.notice.is_some());
        assert!(notice(&ide).contains("has no extension support"));
        assert_eq!(ide.extension_status(), None);
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn a_list_that_cannot_be_read_once_does_not_turn_extensions_off() {
        let mut f = with(vec![]);
        let dir = f.ide.cfg_path.with_file_name("extensions");
        crate::testing::install_hello(&dir);
        f.ide.list_extensions();
        crate::testing::poll_until(&mut f.ide, |s| !s.ext.installed.is_empty());
        tick(&mut f.ide);
        f.answer(ALLOW);
        crate::testing::poll_until(&mut f.ide, |s| s.ext.host.is_some());
        let list = dir.join("extensions.json");
        let good = fs::read(&list).unwrap();
        fs::write(&list, "{").unwrap();
        f.run(RESTART);
        let stopped = |s: &Ide| matches!(s.ext.state, State::Stopped(_));
        crate::testing::poll_until(&mut f.ide, stopped);
        assert_eq!(
            notice(&f.ide),
            "Extensions stopped: The list of extensions, extensions.json, cannot be read. Run \"Restart Extension Host\" to try again."
        );
        assert_eq!(f.ide.extension_status().unwrap(), "Extensions stopped");
        assert_eq!(f.ide.ext.installed.len(), 1);
        // Nothing but the user tries again.
        assert!(f.ide.save_cfg());
        tick(&mut f.ide);
        assert!(stopped(&f.ide) && count_starts() == 1);
        fs::write(&list, &good).unwrap();
        f.run(RESTART);
        crate::testing::poll_until(&mut f.ide, |s| s.ext.host.is_some());
        assert_eq!(count_starts(), 2);

        // The same for the first list of the app.
        fs::write(&list, "{").unwrap();
        let mut ide = Ide::new(f.ide.cfg_path.clone());
        ide.ext.start = fake_start;
        ide.ext.find = f.ide.ext.find;
        ide.open_start(None);
        crate::testing::poll_until(&mut ide, stopped);
        fs::write(&list, &good).unwrap();
        assert!(Commands::run(&mut ide, RESTART));
        crate::testing::poll_until(&mut ide, |s| s.ext.host.is_some());
        assert_eq!(count_starts(), 3);

        // Whatever else reads the list again.
        fs::write(&list, "{").unwrap();
        assert!(Commands::run(&mut ide, RESTART));
        crate::testing::poll_until(&mut ide, stopped);
        fs::write(&list, &good).unwrap();
        ide.list_extensions();
        crate::testing::poll_until(&mut ide, |s| s.ext.host.is_some());
        assert_eq!(count_starts(), 4);
    }

    #[test]
    fn allow_has_no_title_and_no_key() {
        let mut f = with(one());
        let bound = json!([{"key": "f9", "command": ALLOW}]).to_string();
        fs::write(f.ide.keys_path(), bound).unwrap();
        f.ide.load_keys();
        assert!(f.ide.key_problems.is_some());
        let f9 = KeyEvent {
            key: Key::Function(9),
            mods: Mods::NONE,
        };
        for commands in [&f.ide.commands, &Commands::default_set()] {
            let all = commands.all().iter();
            for c in all.filter(|c| [ALLOW, DENY].contains(&c.id)) {
                assert!(c.title.is_empty() && commands.keys_for(c.id).is_none());
            }
            for place in PLACES {
                assert_eq!(commands.for_event(&f9, &Tx::default(), place), None);
            }
        }
        crate::app::on_key(&mut f.ide, &f9, &mut Tx::default());
        assert!(f.asks() && count_starts() == 0);
    }

    #[test]
    fn disabled_and_codeless_extensions_start_nothing() {
        let mut f = with(vec![]);
        let set = |f: &Fixture, off: &[&str]| {
            let mut cfg = saved(f);
            cfg.disabled_extensions = off.iter().map(|id| id.to_string()).collect();
            cfg.save(&f.ide.cfg_path).unwrap();
        };
        // Another window did that, in other letters.
        set(&f, &["Me.First"]);
        let all = || vec![extension("me.first", true), extension("me.theme", false)];
        prepare(&mut f.ide, all());
        assert!(!f.asks() && f.ide.extension_status().is_none());
        set(&f, &[]);
        f.ide.check_extensions();
        tick(&mut f.ide);
        f.answer(ALLOW);
        assert_eq!(starts(), (1, vec!["me.first".to_owned()]));

        // One that runs is not looked at again, but its next start is.
        set(&f, &["ME.FIRST"]);
        f.ide.check_extensions();
        assert!(f.ide.ext.host.is_some());
        f.run(RESTART);
        tick(&mut f.ide);
        assert!(count_starts() == 1 && f.ide.ext.host.is_none());

        // Here, and saved.
        f.ide.cfg.disabled_extensions.clear();
        assert!(f.ide.save_cfg());
        f.ide.check_extensions();
        tick(&mut f.ide);
        assert_eq!(count_starts(), 2);
        f.ide.cfg.disabled_extensions.push("me.first".into());
        // Not saved: it still holds.
        fs::create_dir(f.ide.cfg_path.with_extension("json.tmp")).unwrap();
        assert!(!f.ide.save_cfg());
        f.ide.check_extensions();
        tick(&mut f.ide);
        assert!(count_starts() == 2 && f.ide.ext.host.is_none());
    }

    #[test]
    fn a_change_of_the_list_starts_the_host_anew() {
        let mut f = running();
        f.ide.ext.installed.push(extension("me.theme", false));
        f.ide.check_extensions();
        assert_eq!((count_starts(), &f.ide.ext.state), (1, &State::Running));
        f.ide.ext.installed.push(extension("me.second", true));
        f.ide.check_extensions();
        tick(&mut f.ide);
        assert_eq!(starts(), (2, vec!["me.first".into(), "me.second".into()]));
        say(FromHost::Ready);
        f.ide.pump_ext();
        assert_eq!(f.ide.extension_status().unwrap(), "2 extensions");
    }

    #[test]
    fn another_folder_ends_the_host() {
        let mut f = running();
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        f.ide.open_folder(other);
        assert!(f.ide.ext.host.is_none());
        STARTED.with_borrow(|all| assert!(all[0].1.stopped.load(Ordering::Relaxed)));
        tick(&mut f.ide);
        assert!(f.asks() && count_starts() == 1);
        // The question goes with its folder.
        let work = f.path("");
        f.ide.open_folder(work);
        assert!(!f.asks());
        tick(&mut f.ide);
        assert!(!f.asks() && count_starts() == 2);
    }

    #[test]
    fn a_changed_file_takes_the_permission_away() {
        let mut f = running();
        f.ide.open_file(&f.ide.cfg_path.clone());
        let i = f.ide.active.unwrap();
        f.ide.docs[i].text.replace_text("{}");
        f.run("workbench.action.files.save");
        assert!(f.ide.ext.host.is_none() && f.ide.ext.state == State::Off);

        // Another program did it, and we only notice as we save something.
        let mut f = running();
        fs::write(&f.ide.cfg_path, "{}").unwrap();
        assert!(f.ide.save_cfg());
        assert!(f.ide.ext.host.is_none() && f.ide.ext.state == State::Off);
    }

    #[test]
    fn an_answer_that_cannot_be_saved_still_holds_for_this_run() {
        for (answer, runs) in [(ALLOW, 1), (DENY, 0)] {
            STARTED.take();
            let mut f = with(one());
            let mut cfg = saved(&f);
            // The other answer is there already.
            cfg.extension_folders.insert(folder(&f), runs == 0);
            f.ide.ext.asked = None;
            f.ide.overlay = Overlay::None;
            cfg.save(&f.ide.cfg_path).unwrap();
            f.ide.load_cfg();
            f.run(CHANGE);
            tick(&mut f.ide);
            STARTED.take();
            // Settings are written there first.
            fs::create_dir(f.ide.cfg_path.with_extension("json.tmp")).unwrap();
            f.answer(answer);
            tick(&mut f.ide);
            assert!(notice(&f.ide).contains("Could not save the settings"));
            assert_eq!(count_starts(), runs);
            f.run(RESTART);
            tick(&mut f.ide);
            assert!(!f.asks() && count_starts() == 2 * runs);
            // The user saves the file as it is: a no stays, and a yes that is not in it goes.
            f.ide.load_cfg();
            tick(&mut f.ide);
            assert!(!f.asks() && f.ide.ext.host.is_none());
        }
    }

    #[test]
    fn three_restarts_then_it_stays_stopped() {
        for ready in [true, false] {
            STARTED.take();
            let mut f = with(one());
            f.answer(ALLOW);
            for (n, wait) in [1, 5, 15].into_iter().enumerate() {
                if ready {
                    say(FromHost::Ready);
                }
                say(FromHost::Closed("it ended by itself".into()));
                f.ide.pump_ext();
                assert_eq!(f.ide.ext.state, State::Waiting);
                assert_eq!(f.ide.extension_status().unwrap(), "Extensions starting");
                // Whatever else happens does not make it come sooner.
                f.ide.check_extensions();
                tick_at(&mut f.ide, Duration::from_millis(wait * 1000 - 500));
                assert_eq!(count_starts(), n + 1);
                tick_at(&mut f.ide, Duration::from_secs(wait));
                assert_eq!(count_starts(), n + 2);
                assert!(f.ide.notice.is_none());
            }
            say(FromHost::Closed("it ended\nby itself".into()));
            f.ide.pump_ext();
            assert_eq!(
                notice(&f.ide),
                "Extensions stopped: it ended by itself. Run \"Restart Extension Host\" to try again."
            );
            assert_eq!(f.ide.extension_status().unwrap(), "Extensions stopped");
            f.ide.check_extensions();
            tick_at(&mut f.ide, Duration::from_secs(1000));
            assert_eq!(count_starts(), 4);
            f.run(RESTART);
            tick(&mut f.ide);
            assert_eq!((count_starts(), f.ide.ext.restarts.len()), (5, 0));
        }
    }

    #[test]
    fn only_stops_close_together_count() {
        let mut f = running();
        let start = Instant::now();
        let mut stop = |state, minutes: u64| {
            f.ide.ext.state = state;
            let now = start + Duration::from_secs(60 * minutes);
            f.ide.host_closed("x", now);
            f.ide.ext.restarts.len()
        };
        let ready = [0, 1, 2, 4, 9].map(|at| stop(State::Running, at));
        assert_eq!(ready, [1, 2, 3, 2, 1]);
        assert_eq!([20, 40].map(|at| stop(State::Starting, at)), [2, 3]);
        stop(State::Starting, 60);
        assert_eq!(f.ide.ext.state, State::Stopped("x".into()));
    }

    #[test]
    fn a_start_that_waits_for_the_user_goes_on() {
        let mut f = running();
        assert_eq!(f.ide.tick_ext(Instant::now()), (false, None));
        tick_at(&mut f.ide, Duration::from_secs(600));
        assert_eq!((&f.ide.ext.state, count_starts()), (&State::Running, 1));
    }

    #[test]
    fn a_start_has_60_seconds() {
        let mut f = with(one());
        f.answer(ALLOW);
        let since = f.ide.ext.since;
        let late = since + START_TIME;
        assert_eq!(f.ide.tick_ext(since), (false, Some(late)));
        assert_eq!(f.ide.tick_ext(late).1, Some(late + RESTARTS[0]));
        assert_eq!(f.ide.ext.state, State::Waiting);
        STARTED.with_borrow(|all| assert!(all[0].1.stopped.load(Ordering::Relaxed)));
    }

    #[test]
    fn a_new_host_waits_for_the_end_of_the_old_one() {
        let mut f = running();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let old = std::thread::spawn(move || ended.recv().unwrap_or_default());
        f.ide.ext.ending.push(old);
        f.run(RESTART);
        // Nor does it read the settings for that.
        let good = fs::read(&f.ide.cfg_path).unwrap();
        fs::write(&f.ide.cfg_path, "{").unwrap();
        for seconds in 1..4 {
            let now = Instant::now() + Duration::from_secs(seconds);
            let (_, next) = f.ide.tick_ext(now);
            assert_eq!(next, Some(now + LOOK));
            assert_eq!((count_starts(), &f.ide.ext.state), (1, &State::Waiting));
        }
        assert_eq!(f.ide.cfg_error, None);
        fs::write(&f.ide.cfg_path, good).unwrap();
        end.send(()).unwrap();
        tick_at(&mut f.ide, Duration::from_secs(5));
        assert_eq!(count_starts(), 2);
    }

    #[test]
    fn a_poll_takes_200() {
        let dir = tempfile::tempdir().unwrap();
        // Without a folder: the threads that look at one wake the window too.
        let mut ide = Ide::new(dir.path().join("config.json"));
        let woke = Arc::new(AtomicUsize::new(0));
        let tell = woke.clone();
        ide.set_waker(Arc::new(move || {
            tell.fetch_add(1, Ordering::Relaxed);
        }));
        let fake = ide.attach_fake_host(one());
        let call = |req| FromHost::Call {
            req,
            service: "MainThreadLogger",
            method: "$log".into(),
            args: Vec::new(),
        };
        // As many as there is room for, and the rest as there is more.
        (0..256).for_each(|req| fake.say.try_send(call(req)).unwrap());
        let say = fake.say.clone();
        let rest = std::thread::spawn(move || (256..500).for_each(|r| say.send(call(r)).unwrap()));
        ide.pump_ext();
        assert_eq!(fake.sent.try_iter().count(), 200);
        assert_eq!(woke.load(Ordering::Relaxed), 1);
        let mut answered = 200;
        while answered < 500 {
            ide.pump_ext();
            answered += fake.sent.try_iter().count();
        }
        rest.join().unwrap();
    }

    #[test]
    fn a_notice_says_a_thing_once() {
        let mut f = Fixture::new(&[]);
        for said in ["One.", "One. Two.", "a\nb", "One.", "a\nb", "Two."] {
            f.ide.add_notice(said.into());
        }
        assert_eq!(notice(&f.ide), "One.\nOne. Two.\na\nb\nTwo.");
    }

    #[test]
    fn a_missing_runtime_says_so_once() {
        let mut f = with(vec![]);
        f.ide.ext.find = || Err("No extension host: x is not there.".into());
        f.ide.ext.installed = one();
        f.ide.check_extensions();
        tick(&mut f.ide);
        // A yes would do nothing.
        assert!(!f.asks());
        let said = "Extensions are off: No extension host: x is not there.";
        assert_eq!(notice(&f.ide), said);
        assert_eq!(f.ide.extension_status().unwrap(), "Extensions off");
        f.ide.notice = None;
        f.ide.check_extensions();
        f.ide.close_folder();
        tick(&mut f.ide);
        assert!(f.ide.notice.is_none() && count_starts() == 0);
        // But to the user who asks for it.
        f.run(RESTART);
        assert_eq!(notice(&f.ide), said);
        assert_eq!(f.ide.extension_status().unwrap(), "Extensions off");
        // A click on that shows why, once.
        let log = |f: &mut Fixture| f.ide.output.log(crate::output::EXTENSIONS).text();
        assert_eq!(log(&mut f).matches("x is not there").count(), 1);
        // Once it is there the question comes.
        let folder = f.path("");
        f.ide.open_folder(folder);
        f.ide.ext.find = || Ok(RuntimeDir { root: "".into() });
        f.run(RESTART);
        tick(&mut f.ide);
        f.answer(ALLOW);
        assert_eq!(count_starts(), 1);
    }

    #[test]
    fn closing_waits_no_longer_than_before() {
        let mut f = running();
        let slow = || std::thread::spawn(|| std::thread::sleep(Duration::from_secs(20)));
        f.ide.ext.ending.push(slow());
        f.ide.lsp.ending.push(slow());
        let begin = Instant::now();
        on_close_request(&mut f.ide, &mut Tx::default());
        assert!((4..7).contains(&begin.elapsed().as_secs()));
        assert!(f.ide.ext.host.is_none());
        // The window may poll once more.
        f.ide.check_extensions();
        crate::app::poll(&mut f.ide);
        f.ide.tick(Instant::now() + Duration::from_secs(9));
        assert!(!f.asks() && count_starts() == 1);
    }

    #[test]
    fn late_words_of_an_old_host_do_not_count() {
        let mut f = running();
        assert!(
            f.ide
                .call_host("ExtHostCommands", "$x", vec![], Box::new(|_, _| panic!()))
        );
        STARTED.with_borrow(|all| {
            let old = &all[0].1.say;
            let result = Ok(Value::Null);
            old.send(FromHost::Reply { id: 1, result }).unwrap();
            old.send(FromHost::Closed("late".into())).unwrap();
        });
        f.run(RESTART);
        tick(&mut f.ide);
        f.ide.pump_ext();
        assert_eq!((&f.ide.ext.state, count_starts()), (&State::Starting, 2));
        assert!(f.ide.ext.restarts.is_empty() && f.ide.ext.waiting.is_empty());
        STARTED.with_borrow(|all| assert!(all[0].1.say.send(FromHost::Ready).is_err()));
    }

    #[test]
    fn the_user_hears_what_became_of_the_settings_file() {
        let mut f = Fixture::new(&[]);
        let _fake = f.ide.attach_fake_host(one());
        let say = f.ide.ext.kept.0.clone();
        // It was on its way as the host was stopped.
        f.ide.stop_host();
        for said in ["OpenIDE left a copy", "OpenIDE left a copy", "damaged now"] {
            say.send(said.into()).unwrap();
        }
        let mut rt = live_window(f.ide);
        rt.update(|_, _| ());
        rt.frame(0.3);
        assert_eq!(rt.state.kept, ["OpenIDE left a copy", "damaged now"]);
        assert!(rt.find("notice/kept").is_some());
        for i in 0..100 {
            say.send(format!("copy {i}")).unwrap();
        }
        rt.state.pump_ext();
        assert_eq!(rt.state.kept.len(), MOST_KEPT);
        let log = rt.state.output.log(crate::output::EXTENSIONS).text();
        assert!(log.contains("copy 99") && !log.contains("damaged"));
    }

    #[test]
    fn a_call_gets_its_answer() {
        let mut f = Fixture::new(&[]);
        let fake = f.ide.attach_fake_host(one());
        let call = |ide: &mut Ide| {
            let then = |s: &mut Ide, got: Result<Value, String>| s.notice = got.err();
            ide.call_host("ExtHostCommands", "$x", vec![json!(1)], Box::new(then))
        };
        // Not before it is ready.
        assert!(!call(&mut f.ide));
        fake.say.send(FromHost::Ready).unwrap();
        f.ide.pump_ext();
        assert!(call(&mut f.ide));
        let Ok(ToHost::Call { id, .. }) = fake.sent.try_recv() else {
            panic!()
        };
        for _ in 0..2 {
            let result = Err("no".into());
            fake.say.send(FromHost::Reply { id, result }).unwrap();
        }
        f.ide.pump_ext();
        assert_eq!(notice(&f.ide), "no");
        // One that takes nothing is stuck.
        while call(&mut f.ide) {}
        assert_eq!(f.ide.ext.state, State::Waiting);
        assert!(f.ide.ext.waiting.is_empty() && f.ide.ext.host.is_none());
    }

    #[test]
    fn the_status_bar_shows_it() {
        let f = Fixture::new(&[]);
        let mut rt = window(f.ide);
        let shown = |rt: &rune::Runtime<Ide>| {
            let mut all = rt.elements().into_iter().filter_map(|e| e.text);
            all.find(|text| text.starts_with("Extensions "))
        };
        assert!(shown(&rt).is_none() && rt.find("status/extensions").is_none());
        rt.update(|s, _| drop(s.attach_fake_host(one())));
        rt.frame(0.3);
        assert_eq!(shown(&rt).as_deref(), Some("Extensions starting"));
    }

    /// Whether the settings file can be written: settings are written there first.
    fn writable(f: &Fixture, on: bool) {
        let temp = f.ide.cfg_path.with_extension("json.tmp");
        if on {
            fs::remove_dir(temp).unwrap();
        } else {
            fs::create_dir(temp).unwrap();
        }
    }

    #[test]
    fn a_later_no_in_the_file_beats_a_yes_that_was_not_saved() {
        // As the next start and as we save something.
        for restart in [true, false] {
            let mut f = with(one());
            writable(&f, false);
            f.answer(ALLOW);
            assert!(f.ide.ext.host.is_some());
            writable(&f, true);
            // The file goes on saying nothing.
            f.run(RESTART);
            tick(&mut f.ide);
            assert!(f.ide.ext.host.is_some());
            // Another window.
            let mut other = saved(&f);
            other.extension_folders.insert(folder(&f), false);
            other.save(&f.ide.cfg_path).unwrap();
            if restart {
                f.run(RESTART);
            } else {
                assert!(f.ide.save_cfg());
            }
            tick(&mut f.ide);
            assert!(f.ide.ext.host.is_none() && !f.asks(), "{restart}");
            assert_eq!(saved(&f).extension_folders, [(folder(&f), false)].into());
        }
    }

    #[test]
    fn the_user_takes_a_yes_away_that_was_not_saved() {
        let mut f = with(one());
        writable(&f, false);
        f.answer(ALLOW);
        assert!(f.ide.ext.host.is_some());
        writable(&f, true);
        fs::write(&f.ide.cfg_path, "{}").unwrap();
        f.ide.load_cfg();
        tick(&mut f.ide);
        assert!(f.ide.ext.host.is_none() && f.asks());
    }

    #[test]
    fn without_a_folder_there_is_no_permission_to_change() {
        let mut f = running();
        f.ide.close_folder();
        tick(&mut f.ide);
        f.run(CHANGE);
        tick(&mut f.ide);
        assert!(!f.asks() && f.ide.ext.host.is_some());
        assert!(notice(&f.ide).contains("No folder is open"));
    }

    #[test]
    fn a_question_that_another_took_the_place_of_comes_again() {
        let mut f = with(one());
        let other = || {
            Overlay::Confirm(Confirm {
                message: "Other?".into(),
                buttons: vec![("Cancel", CANCEL)],
                focus: crate::app::EDITOR,
            })
        };
        f.ide.overlay = other();
        tick(&mut f.ide);
        // The answer to that one is none to ours.
        f.answer(CANCEL);
        tick(&mut f.ide);
        assert!(f.ide.ext.dismissed.is_empty());
        f.answer(ALLOW);
        assert_eq!(count_starts(), 1);

        // Nor does another folder take away what is not ours.
        let mut f = with(one());
        f.ide.overlay = other();
        let next = f.dir.path().join("other");
        fs::create_dir(&next).unwrap();
        f.ide.open_folder(next);
        assert!(f.asks() && f.ide.ext.asked.is_none());
    }

    #[test]
    fn the_end_of_an_old_host_does_not_stop_the_new_one() {
        let mut f = running();
        let restart = |s: &mut Ide, _: Result<Value, String>| {
            s.restart_extensions();
            tick(s);
            assert_eq!(count_starts(), 2);
        };
        assert!(
            f.ide
                .call_host("ExtHostCommands", "$x", vec![], Box::new(restart))
        );
        let result = Ok(Value::Null);
        say(FromHost::Reply { id: 1, result });
        say(FromHost::Ready);
        say(FromHost::Closed("old".into()));
        f.ide.pump_ext();
        assert_eq!(f.ide.ext.state, State::Starting);
        assert!(f.ide.ext.host.is_some() && f.ide.ext.restarts.is_empty());
    }
}
