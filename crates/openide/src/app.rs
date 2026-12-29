//! The app's state, the window around the panes, and how commands reach both.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openide_agent::config::Config;
use openide_agent::tools::no_rules_by;
use openide_agent::workspace::Workspace;
use rune::{
    ClipboardContent, CloseResponse, Color, Cursor, Cx, El, FileDialogOptions, FileDialogResult,
    Key, KeyEvent, Mods, Phase, PointerPress, Tx, WakeKey, Waker, col, el, row, text,
};
use rune_kit::diff::{DiffState, DiffView};
use rune_kit::shell::{PaneState, SplitPane, SplitView};
use rune_kit::{
    BadgeMetrics, Button, ButtonVariant, ControlSize, Dialog, DialogMetrics, IconButton,
    IconButtonVariant, Kit,
};
use rune_theme_opencode::icons;

use crate::agent_panel::{self, AgentPanel};
use crate::bulk::{Bulk, count, damage, list};
use crate::chord::Chording;
use crate::commands::{Commands, Place, Press};
use crate::doc::{Doc, MAX_LEN, Opened};
use crate::ext::{self, Ext};
use crate::file_ops::CopyJob;
use crate::find::{self, Find};
use crate::follow::{self, Follow, Following};
use crate::groups::{self, Groups};
use crate::inline_edit::{self, InlineEdit};
use crate::lsp::Lsp;
use crate::lsp::client::Client;
use crate::lsp::{jump, typing};
use crate::output::{self, Output};
use crate::problems::{self, Problems};
use crate::quick_open::{self, FileList, Picker};
use crate::save::{Then, same_file};
use crate::scm::Scm;
use crate::scm_view;
use crate::search_view::{self, Search};
use crate::settings::{self, Settings};
use crate::status::{item, status_view};
use crate::terminal::Terminal;
use crate::terminal_view;
use crate::text_pos::Spot;
use crate::watch::Watch;
use crate::{editor, explorer, keymap, lines, menu_bar};

/// How many of the last tabs a start opens at most: it reads them before the window shows.
const MAX_TABS: usize = 100;
/// And how many bytes, for the same reason: this takes well below a second on a local disk.
const MAX_TAB_BYTES: u64 = 20 * 1024 * 1024;

pub const EDITOR: &str = "editor/code";

/// What keeps the keyboard when a tab closes or a question ends. With anything else that had it, it
/// goes to the editor.
const KEEPS: [&str; 13] = [
    "explorer/tree",
    terminal_view::VIEW,
    "agent/input",
    "search/query",
    "search/replace",
    "search/tree",
    "scm/tree",
    "scm/message",
    problems::TREE,
    problems::NONE,
    output::VIEW,
    ext::view::LIST,
    ext::view::INSTALL,
];

/// More fields that get the keyboard back from a menu, which only passes through.
pub const FIELDS: [&str; 4] = [
    find::QUERY,
    "find/replace",
    "search/include",
    "search/exclude",
];

const TIMERS: WakeKey = WakeKey::new(0x7469_6d65_7273);

/// Makes the window poll. Call it after sending something from another thread.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

pub struct Ide {
    pub(crate) cfg_path: PathBuf,
    /// Why the settings file could not be read. While set, nothing is saved over it.
    pub cfg_error: Option<String>,
    pub cfg: Config,
    /// `cfg` as the file was last read or saved: what differs is what this window changed.
    pub(crate) cfg_was: Config,
    pub commands: Commands,
    pub folder: Option<PathBuf>,
    pub files: explorer::Files,
    pub docs: Vec<Doc>,
    /// The document in front, of the editor group that has the focus if there are two.
    pub active: Option<usize>,
    pub groups: Groups,
    /// The document a tab command or an open question is about, if not the active one.
    pub target: Option<PathBuf>,
    /// What was in front in the group of a tab that `close_tab` brought up to ask about, and then the
    /// document the user was in. Both come back once that tab is closed.
    came_from: Vec<PathBuf>,
    /// What goes on once the question about a file that changed on disk is answered: `Then::All` or
    /// `Then::Quit`.
    pub saving_all: Option<Then>,
    /// One message above the editor: a file that cannot be edited, or an error.
    pub notice: Option<String>,
    /// What in `keybindings.json` does not count, below the notice.
    pub key_problems: Option<String>,
    /// Files that a save or a Replace All left beside the real ones. The app hides them, so this
    /// stays until the user takes it away.
    pub kept: Vec<String>,
    /// How many there were as the window was to save all and close.
    kept_before: usize,
    /// The last notice about files that could not be saved, and which those are.
    not_saved: Option<(String, Vec<PathBuf>)>,
    pub overlay: Overlay,
    /// One of `KEEPS` or `EDITOR`: where the keyboard was as the last command began, or what gets it
    /// back after a question.
    pub keyboard: &'static str,
    /// Where the keyboard was before a menu took it: `keyboard`, or one of `FIELDS`.
    pub back: &'static str,
    /// The same if it was on something else that is not in the editor, such as a button.
    pub back_at: Option<String>,
    /// It was on nothing at all, which `back` calls the editor.
    pub back_nowhere: bool,
    pub chord: Chording,
    /// A key on its way to the field that `edit_field` means. No command may take it.
    sent: Option<KeyEvent>,
    /// The files of closed tabs, the last one last.
    closed: Vec<PathBuf>,
    /// The documents and carets that jumps left, in bytes, for Go Back. The last one last.
    pub places_back: Vec<(PathBuf, Spot)>,
    /// The tab that `timers` last brought into view, and its group.
    tab_in_view: (usize, Option<PathBuf>),
    /// What commands asked of the window, until `run_effects`.
    pub effects: Vec<Effect>,
    pub sidebar: PaneState,
    /// What the side bar shows while it is open.
    pub side: Side,
    /// Whether the explorer's section with the files is closed.
    pub files_closed: bool,
    pub right: PaneState,
    /// Where the context menu of the side bar's view is open.
    pub menu: Option<PointerPress>,
    /// The find bar, while it is open.
    pub find: Option<Find>,
    pub search: Search,
    pub scm: Scm,
    pub lsp: Lsp,
    pub ext: Ext,
    pub bulk: Bulk,
    /// Files and folders being pasted.
    pub copying: Option<CopyJob>,
    /// What the user is asked about moving, and where to.
    pub moving: Option<(PathBuf, PathBuf)>,
    /// The folder a dragged row would go into now: its id, or "" for the root.
    pub drop_on: Option<String>,
    /// Whether `Effect::ShowMatch` scrolls to the selection, also without the find bar.
    pub reveal: bool,
    /// The keyboard went out of the editor's pane, and `timers` has yet to look where to.
    pub left: bool,
    /// An overlay had the keyboard since, which is on its way to where it stays.
    pub settling: bool,
    pub file_list: FileList,
    pub watch: Option<Watch>,
    /// Folders to read again in the explorer: ids, and "" for the root.
    pub stale_folders: HashSet<String>,
    pub settings: Settings,
    pub agent: AgentPanel,
    pub follow: Follow,
    pub following: Following,
    /// The rewrite under review, for `DiffView`, which needs it to be always there.
    pub inline_diff: DiffState,
    /// In tab order. `Terminal::pid` is the shell; what the user runs is below it.
    pub terminals: Vec<Terminal>,
    pub active_terminal: usize,
    pub problems: Problems,
    pub output: Output,
    /// What the panel at the bottom shows while it is open.
    pub panel: Panel,
    /// Whether it shows. The terminals run on while it does not.
    pub panel_open: bool,
    /// The editor's share of the height, while the panel shows.
    pub panel_split: f32,
    /// The edge of a closed side bar or agent panel is being pulled: its grip must stay for that.
    pub pulling: bool,
    /// Columns and rows that fit the panel.
    pub terminal_size: (u16, u16),
    pub terminal_focused: bool,
    /// Part of a row the wheel has turned.
    pub wheel_rest: f32,
    waker: Arc<OnceLock<Waker>>,
}

/// The views of the side bar.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Side {
    #[default]
    Explorer,
    Search,
    Scm,
    Extensions,
}

/// The views of the panel at the bottom.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Panel {
    #[default]
    Terminal,
    Problems,
    Output,
}

pub enum Overlay {
    None,
    /// A menu of the menu bar, by its key.
    Menu(&'static str),
    Confirm(Confirm),
    QuickOpen(Picker),
    Palette(Picker),
    GoToLine(Picker),
    Models(Picker),
    Branches(Picker),
    /// Definitions or references to go to. They are in `Lsp::places`.
    Places(Picker),
    /// The new name for the symbol at the caret.
    RenameSymbol(Picker),
    /// Its state is in `Ide::settings`.
    Settings,
    InlineEdit(InlineEdit),
    /// What the agents changed. Its state is in `Ide::follow`.
    Changes,
    /// The message of an extension with this number, and what has the keyboard afterwards.
    ExtensionMessage {
        n: u64,
        focus: &'static str,
    },
}

/// A question. Each button runs a command; Escape runs `openide.confirm.cancel`.
pub struct Confirm {
    pub message: String,
    pub buttons: Vec<(&'static str, &'static str /* command id */)>,
    /// The element that has the keyboard afterwards.
    pub focus: &'static str,
}

/// Things only a `Tx` can do, so that commands need nothing but the state.
#[derive(Debug, PartialEq)]
pub enum Effect {
    PickFolder,
    PickFile,
    /// A package of an extension, to install it.
    PickVsix,
    /// Ask where the document with this path goes. `Ide::save_as` takes the answer.
    PickSavePath {
        doc: PathBuf,
        then: Then,
    },
    CloseWindow,
    /// Give the keyboard to the element with this key.
    Focus(&'static str),
    /// Take the keyboard from whatever has it, or would get it back as an overlay closes.
    Blur,
    /// Give the keyboard to the editor if it is in the side bar, which closes.
    LeaveSide,
    /// Give the keyboard back if the message or the item of an extension that had it is gone.
    LeaveGone,
    /// Scroll the explorer to the row with this id.
    ShowRow(String),
    /// Scroll the editor to the current match of the find bar.
    ShowMatch,
    /// Scroll the editor to the caret, while `Ide::reveal` is set.
    ShowCaret,
    /// Scroll the editor to the first line of the change that follow mode shows.
    ShowFollowed,
    /// Scroll the editor in front to where the one with this `editor::scroll_key` is, whose place it
    /// takes.
    KeepScroll(String),
    /// Scroll the agent panel to the newest message.
    ShowChatEnd,
    /// Scroll the notice to its end.
    ShowNoticeEnd,
    /// Move a file or folder to the recycle bin.
    Trash(PathBuf),
    Copy(String),
    /// Show a file in the system's file manager.
    Reveal(PathBuf),
    /// Press Ctrl with this in `Ide::back`.
    FieldKey(char),
    FullScreen,
    /// Put a file or folder on the clipboard, for the explorer and for other programs.
    CopyFile(PathBuf),
    /// Copy the clipboard's files into the explorer's folder.
    PasteFiles,
    /// Send the clipboard's text to the terminal with this id.
    PasteIntoTerminal(u64),
}

impl Ide {
    pub fn new(cfg_path: PathBuf) -> Ide {
        let waker = Arc::default();
        let (cfg, cfg_error) = match Config::load(&cfg_path) {
            Ok(cfg) => (cfg, None),
            Err(e) => (Config::default(), Some(unreadable(&cfg_path, &e))),
        };
        Ide {
            agent: AgentPanel::new(wake_with(&waker)),
            cfg_was: cfg.clone(),
            cfg,
            cfg_path,
            commands: Commands::default_set(),
            folder: None,
            files: explorer::Files::new(),
            docs: Vec::new(),
            active: None,
            groups: Groups::new(),
            target: None,
            came_from: Vec::new(),
            saving_all: None,
            notice: cfg_error.clone(),
            key_problems: None,
            kept: Vec::new(),
            kept_before: 0,
            not_saved: None,
            cfg_error,
            overlay: Overlay::None,
            keyboard: EDITOR,
            back: EDITOR,
            chord: Chording::default(),
            sent: None,
            closed: Vec::new(),
            places_back: Vec::new(),
            tab_in_view: (0, None),
            effects: Vec::new(),
            sidebar: PaneState::new(260.0).range(180.0, 480.0),
            side: Side::default(),
            files_closed: false,
            back_at: None,
            back_nowhere: false,
            right: PaneState::new(320.0).range(240.0, 560.0),
            menu: None,
            find: None,
            search: Search::default(),
            scm: Scm::default(),
            lsp: Lsp::new(),
            ext: Ext::new(),
            bulk: Bulk::default(),
            copying: None,
            moving: None,
            drop_on: None,
            reveal: false,
            left: false,
            settling: false,
            file_list: FileList::default(),
            watch: None,
            stale_folders: HashSet::new(),
            settings: Settings::new(),
            follow: Follow::default(),
            following: Following::default(),
            inline_diff: DiffState::default(),
            terminals: Vec::new(),
            active_terminal: 0,
            problems: Problems::default(),
            output: Output::default(),
            panel: Panel::default(),
            panel_open: false,
            panel_split: 0.62,
            pulling: false,
            terminal_size: (80, 24),
            terminal_focused: false,
            wheel_rest: 0.0,
            waker,
        }
    }

    pub fn set_waker(&mut self, waker: Waker) {
        // A second call, after a live code edit, brings the same waker.
        self.waker.set(waker).ok();
    }

    /// For background threads. Does nothing until the window exists, which polls at once, and in tests.
    pub fn wake_handle(&self) -> Wake {
        wake_with(&self.waker)
    }

    /// Opens what the command line names (a folder, or a file and its folder), else the last folder.
    /// The last folder gets its last tabs back.
    pub fn open_start(&mut self, arg: Option<&Path>) {
        self.load_keys();
        self.list_extensions();
        match arg {
            Some(path) if path.is_dir() => self.open_start_folder(path.to_owned()),
            Some(path) => match canonical_file(path) {
                Ok(path) => {
                    if let Some(parent) = path.parent() {
                        self.open_folder(parent.to_owned());
                    }
                    // Opening a file takes it away.
                    let said = self.notice.take();
                    self.open_file(&path);
                    if let Some(doc) = self.active_doc() {
                        self.want_server(&doc.path.clone());
                    }
                    // No `Tx` yet for an effect; a field that starts focused takes the keyboard.
                    if let (Some(i), Overlay::None) = (self.active, &self.overlay) {
                        self.docs[i].text.focused = true;
                    }
                    let said: Vec<_> = [said, self.notice.take()].into_iter().flatten().collect();
                    self.start_notice(said.join("\n"));
                }
                Err(e) => self.start_notice(format!("Could not open {}: {e}", path.display())),
            },
            None => {
                // A last folder that is gone is no error: the empty window asks for one.
                if let Some(last) = self.cfg.last_folder.clone().filter(|p| p.is_dir()) {
                    self.open_start_folder(last);
                }
            }
        }
    }

    /// Says this, and why the settings could not be read if it does not.
    fn start_notice(&mut self, mut said: String) {
        if let Some(why) = self.cfg_error.as_ref().filter(|why| !said.contains(*why)) {
            said = format!("{said}\n{why}").trim_start().to_owned();
        }
        self.notice = Some(said).filter(|said| !said.is_empty());
    }

    fn open_start_folder(&mut self, path: PathBuf) {
        // `open_folder` clears these, on disk too, before any of the files is read.
        let (files, active) = (self.cfg.open_files.clone(), self.cfg.active_file.clone());
        let last = self.cfg.last_folder.clone();
        self.open_folder(path);
        if let (Some(folder), Some(last)) = (&self.folder, &last)
            && same_file(folder, last)
            // Else a file that stops the app would do so at every start.
            && Config::load(&self.cfg_path).is_ok_and(|c| c.open_files.is_empty() && c.active_file.is_none())
        {
            self.restore_tabs(files, active);
        }
    }

    /// Opens these again as far as they can be edited, without a word about the others. Moves no
    /// focus. The list comes from disk and may hold anything.
    pub fn restore_tabs(&mut self, files: Vec<PathBuf>, active: Option<PathBuf>) {
        let notice = self.notice.take();
        let files = &files[..files.len().min(MAX_TABS)];
        let mut left = MAX_TAB_BYTES;
        // The one in front first, so that the limits never leave it out.
        for path in active.iter().chain(files) {
            if self.docs.iter().any(|d| d.path == *path) {
                continue;
            }
            let Some(len) = self.may_restore(path) else {
                continue;
            };
            let Some(rest) = left.checked_sub(len) else {
                break;
            };
            left = rest;
            self.open_file(path);
        }
        self.notice = notice;
        let place = |d: &Doc| files.iter().position(|p| *p == d.path);
        self.docs
            .sort_by_cached_key(|d| place(d).unwrap_or(MAX_TABS));
        let front = |d: &Doc| Some(&d.path) == active.as_ref();
        let last = self.docs.len().checked_sub(1);
        self.active = self.docs.iter().position(front).or(last);
        // For the others once the user comes to them.
        if let Some(doc) = self.active_doc() {
            self.want_server(&doc.path.clone());
        }
    }

    /// The length of a file that may be opened again. Only a plain file, and only under its real
    /// path, as `remember_tabs` wrote it: a link put in its place since could lead anywhere.
    fn may_restore(&self, path: &Path) -> Option<u64> {
        // Not even looked at: a server gets the user's credentials, and one that is away holds up
        // the start. Nor is a link followed that took the file's place. One that took the place of
        // a folder above it is: the system follows that before the real path is known.
        if is_on_network(path) && !self.is_inside(path) {
            return None;
        }
        let meta = path.symlink_metadata().ok().filter(|m| m.is_file())?;
        let real = canonical_file(path).ok()?;
        (meta.len() <= MAX_LEN && same_file(&real, path)).then_some(meta.len())
    }

    /// Writes down which files are open, for the next start. Only paths of files, never a text.
    // shortcut: only on closing, so a crash loses the list since the last proper close; write it
    // whenever a tab opens or closes if that is missed.
    pub fn remember_tabs(&mut self) {
        // Without a folder the list still is that of the last one, which may only be away.
        let (None, Some(folder)) = (&self.cfg_error, &self.folder) else {
            return;
        };
        // Not `self.cfg`: another window or an editor may have written settings since.
        let Ok(was) = Config::load(&self.cfg_path) else {
            return;
        };
        let mut cfg = was.clone();
        // A path that is no Unicode would make the whole file unwritable.
        let kept = |d: &&Doc| {
            !d.untitled && !self.following.is_preview(&d.path) && d.path.to_str().is_some()
        };
        cfg.open_files = (self.docs.iter().filter(kept))
            .map(|d| d.path.clone())
            .collect();
        // The group with the focus may be empty.
        let front = (self.active_doc()).or_else(|| self.front_of(1 - self.groups.focused));
        cfg.active_file = front.filter(kept).map(|d| d.path.clone());
        cfg.last_folder = Some(folder.clone());
        if let Err(e) = cfg.save_changes(&was, &self.cfg_path) {
            self.notice = Some(format!("Could not save the settings: {e}"));
        }
    }

    /// Open documents stay open: they may hold unsaved text. The agent stops and its chat goes.
    pub fn open_folder(&mut self, path: PathBuf) {
        if self.refuse_unfinished() {
            return;
        }
        let opened = Workspace::new(&path)
            .map_err(|e| e.to_string())
            .and_then(|ws| {
                explorer::open(ws.root())
                    .map(|files| (ws.root().to_owned(), files))
                    .map_err(|e| e.to_string())
            });
        let (root, files) = match opened {
            Ok(opened) => opened,
            Err(e) => {
                self.notice = Some(format!("Could not open {}: {e}", path.display()));
                return;
            }
        };
        let stopped = self.change_folder(Some(root.clone()), files);
        self.refresh_scm();
        self.file_list.build(root.clone(), self.wake_handle());
        let no_rules = no_rules_by(&root).map(|link| {
            let link = agent_panel::visible(&link.to_string_lossy());
            format!("Ignore rules are off: {link} is a link.")
        });
        let said: Vec<_> = [stopped, no_rules].into_iter().flatten().collect();
        self.notice = (!said.is_empty()).then(|| said.join("\n"));
        self.save_cfg();
        self.watch = Watch::new(&root, self.wake_handle())
            .map_err(|e| self.notice = Some(format!("Changes on disk will not show: {e}")))
            .ok();
        self.check_extensions();
    }

    /// Open documents and terminals stay, as in `open_folder`.
    pub fn close_folder(&mut self) {
        if self.folder.is_none() || self.refuse_unfinished() {
            return;
        }
        self.notice = self.change_folder(None, explorer::Files::new());
        self.watch = None;
        self.save_cfg();
        self.check_extensions();
    }

    /// Drops all that belongs to the folder before. What a copy that was cut short has to say.
    fn change_folder(&mut self, root: Option<PathBuf>, files: explorer::Files) -> Option<String> {
        let stopped = self.stop_copy();
        self.leave_servers();
        self.leave_extensions();
        self.files = files;
        self.folder.clone_from(&root);
        self.agent.new_chat();
        self.follow = self.follow.restarted();
        self.following = std::mem::take(&mut self.following).restarted();
        self.search.clear();
        self.scm = std::mem::take(&mut self.scm).restarted();
        self.leave_side();
        self.stale_folders.clear();
        self.file_list = FileList::default();
        self.cfg.last_folder = root;
        // They are of the folder before. Only `remember_tabs` writes them, for a closed window.
        self.cfg.open_files.clear();
        self.cfg.active_file = None;
        self.closed.clear();
        self.places_back.clear();
        self.close_hover();
        stopped
    }

    /// Writes what changed in `cfg` into the file. False on failure, and `notice` says why.
    pub fn save_cfg(&mut self) -> bool {
        if self.cfg_error.is_some() {
            self.forget_folders();
            self.notice.clone_from(&self.cfg_error);
            return false;
        }
        let saved = match Config::load(&self.cfg_path) {
            Ok(disk) => {
                // Every answer is on the disk already, so what is not there was taken away since, and
                // must not come back: it lets programs run.
                self.cfg.language_server_folders = disk.language_server_folders;
                self.cfg.extension_folders = disk.extension_folders;
                // So no difference: a folder that is forbidden from now on stays forbidden.
                (self.cfg_was.language_server_folders)
                    .clone_from(&self.cfg.language_server_folders);
                (self.cfg_was.extension_folders).clone_from(&self.cfg.extension_folders);
                self.check_servers();
                self.ext.file_says(&self.cfg.extension_folders);
                self.check_extension_folder();
                self.cfg.save_changes(&self.cfg_was, &self.cfg_path)
            }
            Err(e) => {
                self.forget_folders();
                Err(e)
            }
        };
        if let Err(e) = saved {
            self.notice = Some(format!("Could not save the settings: {e}"));
            return false;
        }
        self.cfg_was = self.cfg.clone();
        // The file could not be read the last time, and that stopped the host. Not before the change is in it.
        self.check_extensions();
        true
    }

    /// While the settings file cannot be read, nobody knows which folders it still allows.
    fn forget_folders(&mut self) {
        self.cfg.language_server_folders.clear();
        self.cfg.extension_folders.clear();
        self.check_servers();
        self.check_extension_folder();
    }

    /// Takes in the settings file, which was saved as a text. While it cannot be read, the settings
    /// but the folders that may run something stay as they are and are not written over it.
    pub fn load_cfg(&mut self) {
        let read = Config::load(&self.cfg_path);
        // What else the notice says, such as which file could not be saved, stays.
        let was = self.cfg_error.take().unwrap_or_default();
        let said = self.notice.take().unwrap_or_default();
        let mut said = said
            .strip_suffix(&was)
            .unwrap_or(&said)
            .trim_end()
            .to_owned();
        match read {
            Ok(cfg) => self.take_cfg(cfg),
            Err(e) => {
                let why = unreadable(&self.cfg_path, &e);
                if !said.is_empty() {
                    said.push('\n');
                }
                said += &why;
                self.cfg_error = Some(why);
                self.forget_folders();
            }
        }
        self.notice = Some(said).filter(|said| !said.is_empty());
        self.check_extensions();
    }

    pub fn keys_path(&self) -> PathBuf {
        self.cfg_path.with_file_name("keybindings.json")
    }

    /// Reads the user's keys again.
    pub fn load_keys(&mut self) {
        const MAX: u64 = 1024 * 1024;
        let mut bytes = Vec::new();
        let read = fs::File::open(self.keys_path())
            .and_then(|file| file.take(MAX + 1).read_to_end(&mut bytes));
        let wrong = |why: String| keymap::Loaded {
            keys: Vec::new(),
            problems: vec![why],
        };
        let got = match read {
            Err(e) if e.kind() == io::ErrorKind::NotFound => keymap::read("[]", &self.commands),
            Err(e) => wrong(format!("The file cannot be read: {e}.")),
            Ok(_) if bytes.len() as u64 > MAX => wrong("The file is larger than 1 MB.".into()),
            Ok(_) => match str::from_utf8(&bytes) {
                Ok(json) => keymap::read(json, &self.commands),
                Err(_) => wrong("The file is not UTF-8 text.".into()),
            },
        };
        self.commands.set_user_keys(got.keys);
        let all = got.problems;
        let mut said = format!("Problems in keybindings.json: {}", all.len());
        for line in all.iter().take(3) {
            said += &format!("\n{line}");
        }
        if let more @ 1.. = all.len().saturating_sub(3) {
            said += &format!("\nAnd {more} more.");
        }
        self.key_problems = (!all.is_empty()).then_some(said);
    }

    pub fn open_settings_file(&mut self) {
        if self.cfg_path.exists() || self.save_cfg() {
            self.open_for_user(&self.cfg_path.clone());
        }
    }

    pub fn open_keys_file(&mut self) {
        self.open_own_file(&self.keys_path(), "[]\n");
    }

    /// Opens one of the app's own files, a new one with this text if there is none.
    pub fn open_own_file(&mut self, path: &Path, empty: &str) {
        let made = (path.parent().map_or(Ok(()), fs::create_dir_all))
            .and_then(|()| fs::File::create_new(path))
            .and_then(|mut file| file.write_all(empty.as_bytes()));
        match made {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
                self.notice = Some(format!("Could not make {}: {e}", path.display()));
            }
            _ => {
                self.open_for_user(path);
            }
        }
    }

    /// Shows the file's tab, opening it first if need be. Leaves the keyboard where it is; a caller
    /// acting for the user pushes `Effect::Focus`. The tab is there to stay.
    pub fn open_file(&mut self, path: &Path) {
        self.open(path, false);
    }

    /// `open_file` for a file that is only looked at: it takes the tab of the last one like it.
    pub fn preview_file(&mut self, path: &Path) {
        self.open(path, self.cfg.preview.is_on());
    }

    fn open(&mut self, path: &Path, preview: bool) {
        // If this fails, so does opening, which says why.
        let path = canonical_file(path).unwrap_or_else(|_| path.to_owned());
        if let Some(i) = self.docs.iter().position(|d| d.path == path) {
            self.docs[i].preview &= preview;
            return self.show_tab(i);
        }
        let problem = match Doc::open(&path) {
            Ok(Opened::Doc(doc)) => {
                let group = self.groups.focused;
                let mut old = None;
                if preview {
                    // Not one whose text is no longer on the disk: it may be the only copy.
                    let taken = |d: &Doc| d.is_preview() && d.same_on_disk();
                    old = self.in_group(group).find(|i| taken(&self.docs[*i]));
                    for doc in self.docs.iter_mut().filter(|d| d.group == group) {
                        doc.preview = false;
                    }
                }
                let at = old.map_or(self.docs.len(), |old| old + 1);
                self.docs.insert(
                    at,
                    Doc {
                        preview,
                        group,
                        ..doc
                    },
                );
                self.show_tab(at);
                // Not before the new one is there: a group without tabs closes.
                if let Some(old) = old {
                    let closed = self.closed.len();
                    self.remove_tab(old);
                    // The user did not close it.
                    self.closed.truncate(closed);
                }
                return;
            }
            Ok(Opened::TooLarge) => "it is larger than 5 MB".to_owned(),
            Ok(Opened::Binary) => "it is a binary file".to_owned(),
            Ok(Opened::NotUtf8) => "it is not UTF-8 text".to_owned(),
            Err(e) => e.to_string(),
        };
        self.notice = Some(format!(
            "Can't edit {}: {problem}",
            agent_panel::visible(&name(&path))
        ));
    }

    /// `open_file` for something the user chose. The keyboard goes to the editor only if the file
    /// opened: otherwise the editor shows another document, which must not get the typing. Whether it
    /// did; the notice does not tell, as it may be about the file's language server.
    pub fn open_for_user(&mut self, path: &Path) -> bool {
        self.open_file(path);
        self.opened()
    }

    /// The same with `preview_file`.
    pub fn preview_for_user(&mut self, path: &Path) -> bool {
        self.preview_file(path);
        self.opened()
    }

    /// No open file gives its tab to the next any more.
    pub fn keep_tabs(&mut self) {
        for doc in &mut self.docs {
            doc.preview = false;
        }
    }

    /// Whether the last `open` did, and then the user is there.
    fn opened(&mut self) -> bool {
        let (None, Some(i)) = (&self.notice, self.active) else {
            return false;
        };
        self.brought_up(i);
        true
    }

    /// The user came to tab `i`, which is in front now, to work in it.
    pub fn brought_up(&mut self, i: usize) {
        let path = self.docs[i].path.clone();
        self.following.keep(&path);
        self.want_server(&path);
        // Else the question it asked has the keyboard, and gives it to the editor.
        if matches!(self.overlay, Overlay::None) {
            self.effects.push(Effect::Focus(EDITOR));
        }
    }

    /// Takes the text on disk for each document that changed there and has no unsaved edits.
    pub fn reload_clean_docs(&mut self) {
        for doc in &mut self.docs {
            if !doc.dirty() && doc.changed_on_disk() {
                self.following.hold(&doc.path, &doc.saved, doc.eol);
                // On an error the document still counts as changed, so saving asks.
                doc.reload().ok();
            }
        }
    }

    /// Puts document `i` in front in its group, which gets the focus.
    pub fn bring_to_front(&mut self, i: usize) {
        self.focus_group(self.docs[i].group);
        self.active = Some(i);
    }

    pub fn show_tab(&mut self, i: usize) {
        self.bring_to_front(i);
        self.reveal = false;
        self.notice = None;
        self.following.leave();
        self.scm.shown = None;
    }

    /// For a document that comes to the front and is not to have the keyboard: an editor that mounts
    /// with this still set, from when its document was in front before, would take it.
    pub fn unfocus_docs(&mut self) {
        for doc in &mut self.docs {
            doc.text.focused = false;
        }
    }

    /// Moves a tab of a group, and takes the user there. Both numbers count the tabs of that group.
    pub fn move_tab(&mut self, group: usize, from: usize, to: usize) {
        let Some(from) = self.in_group(group).nth(from) else {
            return;
        };
        let active = self.active_doc().map(|d| d.path.clone());
        let mut doc = self.docs.remove(from);
        doc.preview = false;
        let at = self.place_in(group, to);
        self.docs.insert(at, doc);
        self.active = active.and_then(|p| self.docs.iter().position(|d| d.path == p));
        // What came up during the drag may be about the document in front.
        if self.scm.shown.is_some() || !matches!(self.overlay, Overlay::None) {
            return;
        }
        if self.active != Some(at) {
            self.unfocus_docs();
        }
        self.show_tab(at);
        self.brought_up(at);
    }

    /// Tab `i`, for the user, with the keyboard. Nothing if there is none.
    pub fn go_to_tab(&mut self, i: usize) {
        if i < self.docs.len() {
            self.show_tab(i);
            self.brought_up(i);
        }
    }

    /// Tab number `n` of the group with the focus, or nothing if it has fewer.
    pub fn go_to_nth_tab(&mut self, n: usize) {
        let i = self.in_group(self.groups.focused).nth(n);
        if let Some(i) = i {
            self.go_to_tab(i);
        }
    }

    /// The tab beside the one in front. After the last of a group comes the other group, and after
    /// the last of all the first. From an empty group it is the one in front of the other.
    pub fn step_tab(&mut self, by: isize) {
        if self.active.is_none() && self.groups.split {
            return self.go_to_group(1 - self.groups.focused);
        }
        let all: Vec<_> = self.in_group(0).chain(self.in_group(1)).collect();
        if let Some(n) = all.iter().position(|i| Some(*i) == self.active) {
            self.go_to_tab(all[(n as isize + by).rem_euclid(all.len() as isize) as usize]);
        }
    }

    /// The file in front, if it is one.
    pub fn active_file(&self) -> Option<PathBuf> {
        let doc = self.active_doc().filter(|d| !d.untitled)?;
        Some(doc.path.clone())
    }

    pub fn active_doc(&self) -> Option<&Doc> {
        self.docs.get(self.active?)
    }

    /// Whether this is a file below the open folder. False for an untitled document, whose path is
    /// relative.
    pub fn is_inside(&self, path: &Path) -> bool {
        self.folder.as_ref().is_some_and(|f| path.starts_with(f))
    }

    /// A tab's id: the path from the open folder, or the whole path of a file outside it. That of
    /// an untitled document, the only one with a relative path, is not that of a file of its name.
    pub fn tab_id(&self, path: &Path) -> String {
        if path.is_relative() {
            return format!("untitled:{}", path.display());
        }
        let shown = self
            .folder
            .as_deref()
            .and_then(|f| path.strip_prefix(f).ok())
            .unwrap_or(path);
        shown.to_string_lossy().replace('\\', "/")
    }

    pub fn tab_index(&self, id: &str) -> Option<usize> {
        self.docs.iter().position(|d| self.tab_id(&d.path) == id)
    }

    /// Opens the side bar if need be.
    pub fn show_side(&mut self, side: Side) {
        if side != Side::Explorer {
            self.drop_typed_name();
        } else {
            self.files_closed = false;
        }
        self.side = side;
        self.sidebar.set_open(true);
    }

    pub fn toggle_side_bar(&mut self) {
        if self.sidebar.is_open() {
            if self.drop_typed_name() {
                self.focus_editor();
            } else {
                self.effects.push(Effect::LeaveSide);
            }
        }
        self.sidebar.toggle();
    }

    /// Shows a view of the side bar and gives it the keyboard. Without a folder the views have
    /// nothing that could take it, and it must not stay in a terminal.
    pub fn go_to_side(&mut self, side: Side) {
        self.show_side(side);
        if self.folder.is_none() && side != Side::Extensions {
            return self.effects.push(Effect::Blur);
        }
        self.effects.push(Effect::Focus(match side {
            Side::Explorer => "explorer/tree",
            Side::Search => "search/query",
            Side::Scm if !self.scm.used => "scm/show",
            // Without a row there is no tree, and the keyboard must not stay in the editor.
            Side::Scm if self.scm.status.entries.is_empty() => "scm/refresh",
            Side::Scm => "scm/tree",
            Side::Extensions => self.extensions_place(),
        }));
    }

    /// If what has the keyboard in the side bar is about to leave: Rune would give it to an editor,
    /// of the other group too, and what is typed next would go into that file.
    fn keep_in_side(&mut self) {
        self.keep_in_extensions();
        let (scm, search) = (&self.scm, &self.search);
        let to = match self.back {
            // Another folder, or none: `leave_side` has seen to it.
            _ if self.folder.is_none() || !scm.used && self.back.starts_with("scm/") => return,
            "scm/tree" if scm.status.entries.is_empty() || scm.error.is_some() => {
                Effect::Focus("scm/refresh")
            }
            "scm/message" if !scm.seen || scm.error.is_some() => Effect::Focus("scm/refresh"),
            "search/tree" if search.files.is_empty() => Effect::Focus("search/query"),
            _ => return,
        };
        self.effects.push(to);
    }

    /// The folder went, or another came: what has the keyboard in the side bar, a button too, may go
    /// with it. As for `keep_in_side`, no editor may get it.
    fn leave_side(&mut self) {
        let at = self.back_at.as_deref().unwrap_or(self.back);
        let within = |part| at.starts_with(part);
        let to = if self.folder.is_none() {
            let any = within("explorer/") || within("search/") || within("scm/");
            any.then_some(Effect::Blur)
        } else if within("scm/") {
            Some(Effect::Focus("scm/show"))
        } else {
            // The fields stay.
            let button = self.back_at.is_some() && within("search/");
            button.then_some(Effect::Focus("search/query"))
        };
        self.effects.extend(to);
    }

    /// For when the explorer goes out of sight: ends the typing of a name as Escape does. Call it
    /// before the field loses the keyboard, which would create or rename the file. False if none
    /// was typed.
    pub fn drop_typed_name(&mut self) -> bool {
        let id = self.files.cancel_edit();
        if let Some(id) = &id {
            self.rename(id, "");
        }
        id.is_some()
    }

    /// For the activity bar: the button of the view that shows closes the side bar. The button
    /// leaves the keyboard where it was, so this moves it.
    pub fn press_side(&mut self, side: Side) {
        if self.side == side && self.sidebar.is_open() {
            self.drop_typed_name();
            self.sidebar.set_open(false);
            self.focus_editor();
        } else if side == Side::Scm {
            self.show_scm();
        } else {
            self.go_to_side(side);
        }
    }

    /// The explorer is there also while another view shows, and must not open a menu for that.
    pub fn menu_of(&self, side: Side) -> Option<PointerPress> {
        self.menu.filter(|_| self.side == side)
    }

    /// The key as the focused editor has it. Every place that reads a key of the editor asks here.
    pub fn editor_key(&self, key: &'static str) -> &'static str {
        groups::key(self.groups.focused, key)
    }

    /// The element of the document in front. To scroll in "editor/body" is not enough: the editor of
    /// the tab before stays there while it fades out, with highlights of the same keys.
    fn front_key(&self) -> String {
        self.active_doc()
            .map_or_else(String::new, |d| editor::doc_key(self, d))
    }

    /// What has the keyboard, given whether it is inside the element with a key.
    pub fn place(&self, focus_within: impl Fn(&str) -> bool) -> Place {
        if focus_within(terminal_view::VIEW) {
            Place::Terminal
        } else if [0, 1].map(|g| focus_within(groups::key(g, EDITOR))) != [false; 2] {
            Place::Editor
        } else if focus_within("find/bar") || focus_within("find/replace") {
            Place::Find
        } else if focus_within("explorer/tree") && self.files.editing().is_none() {
            Place::Explorer
        } else {
            // Also a name being typed in the tree: the tree's own keys belong to its field.
            Place::Elsewhere
        }
    }

    pub fn save_active(&mut self) {
        if let Some(i) = self.active {
            self.save(i, Then::Stay);
        }
    }

    /// Saves, or asks first: where to, if there is no file yet, or whether to at all, if the file
    /// changed on disk since it was read. `then` is what follows once it is known where to.
    pub fn save(&mut self, i: usize, then: Then) {
        self.wants_saved();
        let doc = &self.docs[i];
        if doc.untitled {
            self.ask_save_as(i, then);
        } else if doc.changed_on_disk() {
            self.target = Some(doc.path.clone());
            self.saving_all = matches!(then, Then::All { .. } | Then::Quit).then_some(then);
            self.overlay = Overlay::Confirm(Confirm {
                message: format!("{} changed on disk since you opened it.", name(&doc.path)),
                buttons: vec![
                    ("Overwrite", "openide.save.overwrite"),
                    ("Reload", "workbench.action.files.revert"),
                    ("Cancel", "openide.confirm.cancel"),
                ],
                focus: self.keyboard,
            });
        } else {
            self.write(i);
        }
    }

    fn write(&mut self, i: usize) {
        // Between the job's last look at a file and its write, this save would be lost.
        if self.refuse_saving() {
            return;
        }
        self.notice = None;
        self.write_docs(&[i], true, false);
    }

    /// Writes these documents. `notice` changes only to say what failed, and goes once none of what
    /// it said that about is unsaved.
    ///
    /// `over`: whatever is on the disk.
    pub fn write_docs(&mut self, which: &[usize], tidy: bool, over: bool) {
        let (mut failed, mut written) = (Vec::new(), Vec::new());
        for &i in which {
            let tidied = if tidy { self.tidied(i) } else { None };
            let doc = &mut self.docs[i];
            let saved = match over {
                true => doc.save_to(doc.path.clone(), tidied),
                false => doc.save(tidied),
            };
            self.kept.append(&mut doc.kept);
            match saved {
                Ok(()) => {
                    written.push(doc.path.clone());
                    self.learn_saved(i);
                }
                Err(e) => {
                    doc.edited = None;
                    failed.push((doc.path.clone(), e));
                }
            }
        }
        let names: Vec<_> = failed.iter().map(|(p, _)| name(p)).collect();
        let said = match &failed[..] {
            [] => {
                let still = |files: &[PathBuf]| {
                    let mut docs = self.docs.iter();
                    docs.any(|d| d.dirty() && files.contains(&d.path))
                };
                if let Some((_, files)) = &self.not_saved
                    && self.failed_save().is_some()
                    && !still(files)
                {
                    self.notice = None;
                }
                None
            }
            [(_, e)] => Some(not_saved(&names[0], e)),
            _ => {
                let files = count(names.len(), "file");
                let mut said = format!("Could not save {files}: {}.", list(&names));
                for ((_, e), name) in failed.iter().zip(&names) {
                    if damage(e).is_some() {
                        said += &format!(" {name} may be damaged now: save it again.");
                    }
                }
                Some(said)
            }
        };
        if let Some(said) = said {
            self.notice = Some(said.clone());
            self.not_saved = Some((said, failed.into_iter().map(|(p, _)| p).collect()));
        }
        self.tell_saved(&written);
        for path in written {
            self.saved(&path);
        }
    }

    /// The notice, if it says what could not be saved.
    pub fn failed_save(&self) -> Option<&String> {
        let said = self.not_saved.as_ref().map(|(said, _)| said);
        self.notice.as_ref().filter(|notice| said == Some(notice))
    }

    /// What is due at `now`. Whether the state changed, and when to call this again.
    pub fn tick(&mut self, now: Instant) -> (bool, Option<Instant>) {
        // An edit keeps the tab, also once it is undone.
        for doc in &mut self.docs {
            doc.preview = doc.is_preview();
        }
        let (hit, save) = self.auto_save(now);
        let bars = self.compare_lines(now);
        let (over, chord) = self.chord.due(now);
        // `pump_lsp` sees to it.
        let limit = self.lsp.clients.iter().filter_map(Client::next_limit).min();
        let sync = self.sync_docs(now, false);
        let (card, hover) = self.hover_due(now);
        let (changed, ext) = self.tick_ext(now);
        let (late, keys) = self.end_key_wait(now);
        let next = [save, bars, chord, limit, sync, hover, ext, keys];
        (
            hit | over | card | changed | late,
            next.into_iter().flatten().min(),
        )
    }

    /// Tells follow mode that the user wrote this. It never hears of changes outside the folder, so
    /// what it learned of a file there would soon be wrong.
    pub fn learn_saved(&mut self, i: usize) {
        let doc = &self.docs[i];
        if self.is_inside(&doc.path) {
            self.follow.learn(&doc.path, &doc.saved, doc.eol, true);
            // Auto saves come close together: one may be looked at only after the next, whose text
            // is the only one that `learn` knows.
            let hash = follow::text_hash(&doc.saved);
            self.follow.own_text(&doc.path, Some(hash));
        }
    }

    /// Closes tab `i`, or shows it and asks first if it has unsaved changes.
    pub fn close_tab(&mut self, i: usize) {
        if self.docs[i].dirty() {
            self.came_from.clear();
            // The question is about what the user sees.
            if self.active != Some(i) {
                let fronts = [self.front_of(self.docs[i].group), self.active_doc()];
                self.came_from = fronts.iter().flatten().map(|d| d.path.clone()).collect();
                self.unfocus_docs();
                self.show_tab(i);
            }
            let doc = &self.docs[i];
            self.target = Some(doc.path.clone());
            self.overlay = Overlay::Confirm(Confirm {
                message: format!("Save the changes to {}?", name(&doc.path)),
                buttons: vec![
                    ("Save", "openide.close.save"),
                    ("Don't Save", "openide.close.discard"),
                    ("Cancel", "openide.confirm.cancel"),
                ],
                focus: self.keyboard,
            });
        } else {
            self.remove_tab(i);
            self.next_wants_server();
        }
    }

    /// Closes tab `i` without a question. The keyboard does not go to the next tab by itself.
    pub fn remove_tab(&mut self, i: usize) {
        // One that is not in front may go while the user types in the one that is.
        if self.active == Some(i) {
            self.scm.shown = None;
            self.unfocus_docs();
        }
        let doc = self.take_doc(i);
        self.close_if_empty(doc.group);
        if !doc.untitled && !self.following.is_preview(&doc.path) {
            self.closed.push(doc.path);
        }
    }

    /// Closes tab `i`, which `close_tab` asked about, and goes back to where the user was.
    pub fn close_asked(&mut self, i: usize) {
        self.remove_tab(i);
        for path in std::mem::take(&mut self.came_from) {
            if let Some(i) = self.docs.iter().position(|d| d.path == path) {
                self.bring_to_front(i);
            }
        }
    }

    /// Closes these without a question.
    pub fn close_tabs(&mut self, which: impl Fn(&Doc) -> bool) {
        for i in (0..self.docs.len()).rev() {
            if which(&self.docs[i]) {
                self.remove_tab(i);
            }
        }
        if matches!(self.overlay, Overlay::None) && self.keyboard == EDITOR {
            self.focus_editor();
        }
    }

    /// Closes all tabs, or asks once about those with unsaved changes.
    pub fn close_all_tabs(&mut self) {
        let dirty: Vec<_> = (self.docs.iter())
            .filter(|d| d.dirty())
            .map(|d| name(&d.path))
            .collect();
        if dirty.is_empty() {
            return self.close_tabs(|_| true);
        }
        self.target = None;
        self.overlay = Overlay::Confirm(Confirm {
            message: format!("Save the changes to {} before closing?", list(&dirty)),
            buttons: vec![
                ("Save All", "openide.closeAll.save"),
                ("Don't Save", "openide.closeAll.discard"),
                ("Cancel", "openide.confirm.cancel"),
            ],
            focus: self.keyboard,
        });
    }

    /// Opens the file whose tab was closed last. One that is gone or open is passed over.
    pub fn reopen_tab(&mut self) {
        while let Some(path) = self.closed.pop() {
            if path.is_file() && self.docs.iter().all(|d| d.path != path) {
                self.open_for_user(&path);
                return;
            }
        }
    }

    /// Undo and the like, by the key that a field knows them by: `z`, `y`, `x`, `c`, `v` or `a`. For
    /// what had the keyboard before a menu.
    pub fn edit_field(&mut self, key: char) {
        match (self.back, key) {
            (terminal_view::VIEW, 'c') => self.copy_terminal_selection(),
            (terminal_view::VIEW, 'v') => self.paste_into_terminal(),
            // To the program in it these are other keys.
            (terminal_view::VIEW, _) => {}
            // As `commands::acts_unseen` has it.
            (EDITOR, _) if self.scm.shown.is_some() => self.close_change(),
            // As `Ide::edit_text` has it.
            (EDITOR, _) if (self.active_doc()).is_some_and(|d| self.following.covers(&d.path)) => {
                self.following.leave()
            }
            _ => self.effects.push(Effect::FieldKey(key)),
        }
    }

    /// Closes the window, or asks once about all unsaved documents.
    pub fn close_window(&mut self) {
        if self.refuse_unfinished() {
            return;
        }
        let dirty: Vec<_> = self
            .docs
            .iter()
            .filter(|d| d.dirty())
            .map(|d| name(&d.path))
            .collect();
        if dirty.is_empty() {
            return self.effects.push(Effect::CloseWindow);
        }
        // The answer decides, not the key thread.
        self.settings.closing = None;
        // This may take the place of a question that Save All or `want_server` asked.
        self.target = None;
        self.saving_all = None;
        self.lsp.asked = None;
        self.ext.ask_again();
        self.overlay = Overlay::Confirm(Confirm {
            message: format!("Save the changes to {} before closing?", dirty.join(", ")),
            buttons: vec![
                ("Save All", "openide.quit.saveAll"),
                ("Don't Save", "openide.quit.discard"),
                ("Cancel", "openide.confirm.cancel"),
            ],
            focus: self.keyboard,
        });
    }

    fn take_target(&mut self) -> Option<usize> {
        let path = self.target.take()?;
        self.docs.iter().position(|d| d.path == path)
    }

    pub fn take_target_or_active(&mut self) -> Option<usize> {
        if self.target.is_some() {
            self.take_target()
        } else {
            self.active
        }
    }

    pub fn save_and_close(&mut self) {
        let Some(i) = self.take_target() else { return };
        self.bring_to_front(i);
        self.scm.shown = None;
        self.save(i, Then::CloseTab);
        // Still unsaved after an error, a conflict or without a file, all of which show now.
        if !self.docs[i].dirty() {
            self.close_asked(i);
            self.next_wants_server();
        }
    }

    pub fn discard_and_close(&mut self) {
        if let Some(i) = self.take_target() {
            self.close_asked(i);
            self.next_wants_server();
        }
    }

    pub fn overwrite(&mut self) {
        // Also if it is refused: else the next command would be about this document.
        let (target, all) = (self.take_target(), self.saving_all.take());
        if self.refuse_saving() {
            return;
        }
        if let Some(i) = target {
            self.notice = None;
            self.write_docs(&[i], true, true);
            self.go_on_saving(i, all);
        }
    }

    /// The rest of `saving_all`, once the question about document `i` is answered.
    fn go_on_saving(&mut self, i: usize, all: Option<Then>) {
        match all.filter(|_| !self.docs[i].dirty()) {
            Some(Then::All { close }) => self.save_all(close),
            Some(Then::Quit) => self.go_on_quitting(),
            _ => {}
        }
    }

    pub fn revert(&mut self) {
        let all = self.saving_all.take();
        let Some(i) = self.take_target_or_active() else {
            return;
        };
        let doc = &mut self.docs[i];
        self.notice = doc
            .reload()
            .err()
            .map(|e| format!("Could not reload {}: {e}", name(&doc.path)));
        self.go_on_saving(i, all);
    }

    pub fn save_all_and_quit(&mut self) {
        self.kept_before = self.kept.len();
        self.go_on_quitting();
    }

    /// The same after a question about one of the documents.
    pub fn go_on_quitting(&mut self) {
        for i in 0..self.docs.len() {
            if self.docs[i].dirty() {
                self.bring_to_front(i);
                self.scm.shown = None;
                self.save(i, Then::Quit);
                if self.docs[i].dirty() {
                    return;
                }
            }
        }
        // Nobody would read of a file that stayed.
        if self.kept.len() == self.kept_before {
            self.effects.push(Effect::CloseWindow);
        }
    }

    /// Ends what runs in the background, before the window goes: nothing is dropped after that.
    fn shut_down(&mut self) {
        self.save_numbers();
        // The user chose not to save what is still unsaved, and the window may poll once more.
        for doc in &mut self.docs {
            doc.edited = None;
        }
        self.remember_tabs();
        // They end while the rest does.
        let start = Instant::now();
        self.stop_servers(|_| true);
        self.end_extensions();
        self.search.stop();
        self.bulk.stop();
        self.scm.stop();
        self.stop_copy();
        self.agent.shut_down();
        // Killing takes a moment each, or for ever if the start of another program hangs.
        let terminals = self.terminals.drain(..);
        // If no thread can be had, this drops them here.
        let ending: Vec<_> = terminals
            .filter_map(|t| std::thread::Builder::new().spawn(move || drop(t)).ok())
            .collect();
        wait_for(&ending, Instant::now() + Duration::from_secs(2));
        // One that ignores `shutdown` and `exit` takes four. What is left then ends with us.
        let until = start + Duration::from_secs(5);
        wait_for(&self.lsp.ending, until);
        wait_for(&self.ext.ending, until);
    }

    /// The answer of a file dialog, if there is one. `notice` says if none could show.
    fn chosen(&mut self, got: FileDialogResult, what: &str) -> Option<PathBuf> {
        got.unwrap_or_else(|e| {
            self.notice = Some(format!("Could not show the {what} dialog: {e}"));
            None
        })
    }

    /// Whether an overlay or a context menu has the keyboard.
    pub fn has_overlay(&self) -> bool {
        !matches!(self.overlay, Overlay::None) || self.menu.is_some()
    }

    /// Remembers where the keyboard is, for a menu, a message or an item of an extension to give it back.
    pub fn note_back(&mut self, tx: &Tx) {
        let in_messages = tx.focus_within(ext::messages::COLUMN);
        self.ext.note_keyboard(in_messages);
        let in_item = tx
            .focused()
            .is_some_and(|key| key.starts_with(ext::status_bar::ITEM));
        let passing = in_messages || in_item || tx.focus_within(menu_bar::BAR);
        if matches!(self.overlay, Overlay::None) && !passing {
            self.back_nowhere = tx.focused().is_none();
            let mut all = KEEPS.into_iter().chain(FIELDS);
            let known = all.find(|key| tx.focus_within(key));
            self.back = known.unwrap_or(EDITOR);
            // Not a field: every one of them has the same key.
            let other = known.is_none() && !tx.text_focused() && !tx.focus_within("editor/pane");
            self.back_at = tx.focused().filter(|_| other).map(str::to_owned);
        }
    }

    /// Before a command that no question asked for, with `back` as it is now.
    pub fn begin_command(&mut self) {
        self.chord.end();
        let kept = KEEPS.into_iter().find(|k| *k == self.back);
        self.keyboard = kept.unwrap_or(EDITOR);
    }

    pub fn run_effects(&mut self, tx: &mut Tx) {
        for effect in std::mem::take(&mut self.effects) {
            match effect {
                Effect::PickFolder => {
                    tx.open_folder(FileDialogOptions::new(), |s: &mut Ide, got, _| {
                        if let Some(dir) = s.chosen(got, "folder") {
                            s.open_folder(dir);
                        }
                    })
                }
                Effect::PickFile => {
                    let options = FileDialogOptions {
                        directory: self.folder.clone(),
                        ..FileDialogOptions::new()
                    };
                    tx.open_file(options, |s: &mut Ide, got, tx| {
                        if let Some(path) = s.chosen(got, "file") {
                            s.open_for_user(&path);
                            s.run_effects(tx);
                        }
                    })
                }
                Effect::PickVsix => {
                    let options = FileDialogOptions {
                        directory: self.folder.clone(),
                        ..FileDialogOptions::new().filter("VSIX", &["vsix"])
                    };
                    tx.open_file(options, |s: &mut Ide, got, _| {
                        if let Some(path) = s.chosen(got, "file") {
                            s.install_vsix(path);
                        }
                    })
                }
                Effect::PickSavePath { doc, then } => {
                    let beside = doc.parent().filter(|_| doc.is_absolute());
                    let options = FileDialogOptions {
                        directory: beside.map(Path::to_owned).or(self.folder.clone()),
                        file_name: Some(name(&doc)),
                        ..FileDialogOptions::new()
                    };
                    tx.save_file(options, move |s: &mut Ide, got, tx| {
                        if let Some(to) = s.chosen(got, "save") {
                            s.save_as(&doc, &to, then);
                            s.run_effects(tx);
                        }
                    })
                }
                Effect::CloseWindow if self.waits_for_keys() => {}
                Effect::CloseWindow => {
                    self.shut_down();
                    tx.close_window()
                }
                // Rune leaves the keyboard where it was if this field has no room, and what is typed
                // for it must not get into the file. So the file loses the keyboard first. In one
                // frame with the focus the blur would be lost.
                Effect::Focus(find::QUERY) if !tx.focus_within(find::QUERY) => {
                    tx.blur();
                    tx.after_presented(|_: &mut Ide, _, tx| tx.focus(find::QUERY, false));
                }
                // The editor is out of sight, and could not take it.
                Effect::Focus(EDITOR) if self.scm.shown.is_some() => {
                    tx.focus(scm_view::CLOSE, false);
                }
                // An empty group has nothing to take it, and it must not stay in the other's text.
                Effect::Focus(EDITOR) if self.groups.split && self.active.is_none() => tx.blur(),
                // They went while a question was open.
                Effect::Focus("scm/tree") if self.scm.status.entries.is_empty() => {
                    tx.focus("scm/refresh", false)
                }
                Effect::Focus(key) => {
                    if key == terminal_view::VIEW {
                        // The tree would take the name as it loses the keyboard.
                        self.drop_typed_name();
                        self.show_terminal_tab(tx);
                    }
                    tx.focus(self.editor_key(key), false);
                }
                Effect::Blur => tx.blur(),
                Effect::LeaveSide => {
                    let views = [
                        "side/explorer",
                        "side/Search",
                        "side/Source Control",
                        "side/Extensions",
                    ];
                    // A menu had it since.
                    let was = ["explorer/", "search/", "scm/", "extensions/"];
                    let at = self.back_at.as_deref().unwrap_or(self.back);
                    let was = was.iter().any(|part| at.starts_with(part));
                    if was || views.iter().any(|view| tx.focus_within(view)) {
                        self.focus_editor();
                        self.run_effects(tx);
                    }
                }
                Effect::LeaveGone => {
                    let in_messages = tx.focus_within(ext::messages::COLUMN);
                    let gone = |key: &str| match key.strip_prefix(ext::status_bar::ITEM) {
                        Some(n) => !self.ext.has_item(n),
                        None => in_messages && !self.ext.has_message(key),
                    };
                    if tx.focused().is_some_and(gone) {
                        // Rune would give it to whatever is near, such as the agent's Stop. If its old place is gone
                        // too, nothing has it.
                        tx.blur();
                        // Until then `note_back` finds it nowhere.
                        let (at, back) = (self.back_at.clone(), self.back);
                        let nowhere = self.back_nowhere;
                        tx.after_presented(move |s: &mut Ide, _, tx| match at {
                            _ if nowhere || s.has_overlay() => {}
                            Some(at) => tx.focus(at, false),
                            None => {
                                s.effects.push(Effect::Focus(back));
                                s.run_effects(tx);
                            }
                        });
                    }
                }
                Effect::ShowRow(id) => tx.scroll_into_view_in("explorer/tree", id),
                Effect::ShowMatch => tx.scroll_center_unless_visible_in(
                    self.front_key(),
                    self.editor_key(find::CURRENT),
                ),
                Effect::ShowCaret => tx.scroll_center_unless_visible_in(
                    self.front_key(),
                    self.editor_key(lines::CARET),
                ),
                Effect::ShowFollowed => tx.scroll_center_unless_visible_in(
                    self.front_key(),
                    self.editor_key(follow::FIRST_LINE),
                ),
                Effect::KeepScroll(was) => {
                    // Both are read before the old editor goes.
                    let top = Rc::new(Cell::new(0.0));
                    let seen = top.clone();
                    let text = format!("{was}/body");
                    tx.read_layout(was, move |_: &mut Ide, pane, _| {
                        seen.set(pane.map_or(0.0, |r| r[1]));
                    });
                    tx.read_layout(text, move |_: &mut Ide, text, tx| {
                        let Some([_, y, ..]) = text else { return };
                        // After the focus, which scrolls to the caret.
                        tx.after_presented(move |s: &mut Ide, _, tx| {
                            if let Some(doc) = s.active_doc() {
                                tx.scroll_to_instant(
                                    editor::scroll_key(s, doc),
                                    0.0,
                                    top.get() - y,
                                );
                            }
                        });
                    });
                }
                Effect::ShowChatEnd => tx.scroll_to_bottom("agent/chat"),
                Effect::ShowNoticeEnd => tx.scroll_to_bottom("editor/notice-text"),
                Effect::Copy(text) => tx.copy(text),
                Effect::Reveal(path) => {
                    if let Err(e) = tx.reveal_path(path) {
                        self.notice = Some(format!("Could not show the file: {e}"));
                    }
                }
                Effect::FullScreen => tx.toggle_full_screen(),
                Effect::FieldKey(key) => {
                    let at = self.editor_key(self.back);
                    tx.focus(at, false);
                    // Once the menu is gone and the field has the keyboard again.
                    tx.after_presented(move |s: &mut Ide, _, tx| {
                        if !tx.focus_within(at) {
                            return;
                        }
                        let ctrl = if cfg!(target_os = "macos") {
                            Mods::CMD
                        } else {
                            Mods::CTRL | Mods::CMD
                        };
                        let ev = KeyEvent {
                            key: Key::Command(key),
                            mods: ctrl,
                        };
                        // In the file tree some of them are commands.
                        s.sent = (at != "explorer/tree").then(|| ev.clone());
                        tx.send_key(ev);
                    });
                }
                Effect::CopyFile(path) => {
                    let text = path.to_string_lossy().into_owned();
                    tx.copy_rich(ClipboardContent::new(text).with_files([path]))
                }
                Effect::PasteFiles => {
                    tx.read_clipboard(|s: &mut Ide, got, _| s.paste_entries(got.files().to_vec()))
                }
                Effect::PasteIntoTerminal(id) => {
                    tx.read_clipboard(move |s: &mut Ide, got, _| s.pasted(id, got.text()))
                }
                Effect::Trash(path) => {
                    self.follow.own(&path);
                    let gone = path.clone();
                    let failed = |s: &mut Ide, e| {
                        s.notice = Some(format!("Could not move to the recycle bin: {e}"))
                    };
                    let done = move |s: &mut Ide, got, _: &mut Tx| match got {
                        Ok(()) => s.trashed(&gone),
                        Err(e) => failed(s, e),
                    };
                    if let Err(e) = tx.trash_paths([path], done) {
                        failed(self, e);
                    }
                }
            }
        }
    }
}

fn wait_for(threads: &[JoinHandle<()>], until: Instant) {
    while Instant::now() < until && threads.iter().any(|t| !t.is_finished()) {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether the path is not on a drive of its own. One for a network drive comes as such too, once
/// it is the real path.
pub fn is_on_network(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(p)) => {
            !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        }
        _ => false,
    }
}

fn unreadable(path: &Path, e: &io::Error) -> String {
    format!(
        "Could not read {}: {e}. The file is kept, and settings are not saved until it can be read. \
         Correct it with Open User Settings (JSON) and save it, or move it away and start OpenIDE again.",
        path.display()
    )
}

fn wake_with(waker: &Arc<OnceLock<Waker>>) -> Wake {
    let waker = waker.clone();
    Arc::new(move || {
        if let Some(wake) = waker.get() {
            wake();
        }
    })
}

pub fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The real path of a file, in the form of `Workspace::root`: one file is one tab, however it was named.
pub fn canonical_file(path: &Path) -> io::Result<PathBuf> {
    entry_path(&path.canonicalize()?)
}

/// The same for a file or folder itself: if it is a link, the link and not what it leads to.
pub fn entry_path(path: &Path) -> io::Result<PathBuf> {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => Ok(Workspace::new(dir)?.root().join(name)),
        _ => Ok(path.to_owned()),
    }
}

/// Takes in what background threads sent. True if the state changed. Each part of the app that has
/// a thread adds its pump here; `|`, not `||`, so that all of them run.
pub fn poll(ide: &mut Ide) -> bool {
    // First: the watcher's news waits for it.
    ide.pump_bulk()
        | ide.pump_copy()
        | ide.pump_scm()
        | ide.pump_watch()
        | ide.pump_file_list()
        | ide.pump_settings()
        | ide.pump_agent()
        | ide.pump_inline_edit()
        | ide.pump_terminals()
        | ide.pump_search()
        | ide.pump_lsp()
        | ide.pump_ext()
}

/// Runs in the window's `poll`: does what is due, and has the window polled again for the rest.
pub fn timers(s: &mut Ide, tx: &mut Tx) -> bool {
    let now = Instant::now();
    s.note_back(tx);
    s.close_gaps();
    let moved = s.check_chord(tx);
    let front = s.active_doc().map(|d| d.path.clone());
    let front = (s.groups.focused, front);
    if front != s.tab_in_view {
        if let Some(path) = &front.1 {
            let tab = format!("t-{}", s.tab_id(path));
            tx.scroll_into_view_in(s.editor_key("tabs-scroll"), tab);
        }
        s.tab_in_view = front;
    }
    let in_menus = tx.focus_within(menu_bar::BAR);
    if !matches!(s.overlay, Overlay::None) || s.menu.is_some() || in_menus {
        s.settling = s.left;
    } else if s.settling {
        // Most give the keyboard back to the editor, but only with the next frame.
        tx.after_presented(|s: &mut Ide, _, _| s.settling = false);
    }
    if matches!(s.overlay, Overlay::None) && !in_menus {
        s.keep_in_list();
        s.keep_in_side();
    }
    // Nowhere is not elsewhere: the find bar is about to get it, or Escape took it.
    let left = s.left && !s.settling && !s.writing() && tx.focused().is_some();
    if left {
        s.left = false;
        s.forget_jump();
        s.left_editor();
    }
    let closed = s.check_typing(tx.focus_within(s.editor_key(EDITOR))) | s.check_hover();
    let (hit, next) = s.tick(now);
    match next {
        Some(at) => tx.wake_after_key(TIMERS, at.saturating_duration_since(now)),
        None => tx.cancel_wake(TIMERS),
    }
    hit | left | moved | closed
}

/// What the side bar shows, at its top.
pub fn side_title(name: &str, k: &Kit) -> El {
    let title = text(name.to_uppercase())
        .key("side/title")
        .font(k.ty.small)
        .color(k.c.text_muted)
        .truncate()
        .shrink();
    row().w_full().h(35.0).px(8.0).center_y().child(title)
}

/// Runs a command and what it asks of the window. Every key, menu and button goes through here.
pub fn run_command(s: &mut Ide, id: &str, tx: &mut Tx) {
    s.note_back(tx);
    s.chord.end();
    if matches!(s.overlay, Overlay::None | Overlay::Menu(_)) {
        // A menu goes with its row, and Rune gives the keyboard back unless the command moves it.
        s.overlay = Overlay::None;
        s.begin_command();
    }
    run_answer(s, id, tx);
}

/// The same for what a question asked: the keyboard is in that, which is no place to keep.
fn run_answer(s: &mut Ide, id: &str, tx: &mut Tx) {
    let known = Commands::run(s, id);
    debug_assert!(known, "unknown command {id}");
    s.run_effects(tx);
}

pub fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.sent.take().is_some_and(|sent| sent == *ev) {
        return false;
    }
    let escape = ev.key == Key::Escape;
    // The user goes on with something else, unless this key is another press.
    s.ext.pressed = None;
    (s.ext.care).note_key(escape, tx.key_repeat(), Instant::now());
    s.forget_jump();
    // `typing::on_key` has Escape for the card in the editor, after a list and a hint.
    if ev.key != Key::Escape || !tx.focus_within(s.editor_key(EDITOR)) {
        s.close_hover();
    }
    if let Some(taken) = s.chord_key(ev, tx) {
        return taken;
    }
    // An overlay or a menu owns the keyboard.
    if s.has_overlay() {
        return false;
    }
    if s.scm.shown.is_some() && ev.key == Key::Escape && ev.mods == Mods::NONE {
        // Not in a field or a terminal, which have their own use for it.
        let near = ["side/Source Control", "scm/change"];
        if tx.focused().is_none() || near.iter().any(|key| tx.focus_within(key)) {
            run_command(s, "openide.git.closeChange", tx);
            return true;
        }
    }
    let place = s.place(|key| tx.focus_within(key));
    let first = s.chord.first();
    match s.commands.press(first.as_ref(), ev, tx, place) {
        Press::Run(id) => {
            s.end_chord(ev, true);
            run_command(s, id, tx);
            true
        }
        Press::Wait(first) => {
            s.chord.wait(first, tx);
            true
        }
        // While a second step is awaited, nothing is typed.
        Press::Nothing => s.end_chord(ev, false),
    }
}

pub fn on_close_request(s: &mut Ide, tx: &mut Tx) -> CloseResponse {
    if s.typed_in_settings() {
        s.run_effects(tx);
        CloseResponse::Defer
    } else if s.unfinished() || s.docs.iter().any(Doc::dirty) {
        run_command(s, "workbench.action.closeWindow", tx);
        CloseResponse::Defer
    } else if s.waits_for_keys() {
        CloseResponse::Defer
    } else {
        s.shut_down();
        CloseResponse::Close
    }
}

/// The window got or lost the keyboard. The watcher does not see files outside the open folder, so
/// they are looked at when the user comes back.
pub fn on_focus(s: &mut Ide, focused: bool, _: &mut Tx) {
    if focused {
        // A job may be in the middle of a file. It has them read again as it ends.
        if !s.rewriting() {
            s.reload_clean_docs();
        }
        // It may not see all of `.git` either.
        s.refresh_scm();
    } else {
        s.chord.end();
        s.close_completion();
        s.close_hover();
        s.left_editor();
    }
}

pub fn not_saved(name: &str, e: &std::io::Error) -> String {
    let again = damage(e).map_or("", |_| ". Save it again.");
    format!("Could not save {name}: {e}{again}")
}

/// Every diff on the screen starts here.
///
/// Rune keeps rows that left the screen, in case they come back. It miscounts the kept ones when it
/// lays out twice after the window got more elements, which stops debug builds (`rollback_undo` in
/// `tree_state/undo.rs` cuts `parked_bits` as if it was as long as the list of elements).
// shortcut: an empty element with `growth` in each row, which Rune does not keep; remove it once
// `a_diff_that_goes_leaves_nothing_behind_in_rune` passes without.
pub fn new_diff(
    get: impl Fn(&Ide) -> &DiffState + 'static,
    get_mut: impl Fn(&mut Ide) -> &mut DiffState + 'static,
) -> DiffView<Ide> {
    DiffView::new(get, get_mut).decorate_row(|_, _, row| {
        let unkept = col().growth(rune::GrowthSpec::default());
        row.child(unkept.pin(Some(0.0), None, None, Some(0.0)))
    })
}

/// The theme's kit. It rounds by the steps of VS Code (2, 4, 6 and 8 points), but for these two.
fn kit(dark: bool) -> &'static Kit {
    // As the theme keeps its own: some colours go by how the window blends.
    static KITS: [[OnceLock<Kit>; 2]; 2] = [const { [const { OnceLock::new() }; 2] }; 2];
    let srgb = rune::theme::blends_srgb();
    KITS[usize::from(dark)][usize::from(srgb)].get_or_init(|| {
        let mut k = rune_theme_opencode::kit(dark).clone();
        k.metrics.dialog = Some(DialogMetrics {
            radius: k.radius.lg,
            ..DialogMetrics::kit(&k)
        });
        let badge = BadgeMetrics::kit(&k);
        k.metrics.badge = Some(BadgeMetrics {
            radius: badge.height / 2.0,
            ..badge
        });
        k
    })
}

/// Between two sections of the window, which are cards, and around them. The grips are in there.
pub const GAP: f32 = 6.0;

fn card(section: El, k: &Kit) -> El {
    col()
        .w_full()
        .h_full()
        .fill(k.c.bg_base)
        .radius(k.radius.lg)
        .border(1.0, k.c.border_muted)
        .clip_rounded(k.radius.lg)
        .child(section.grow(1.0).min_h(0.0))
}

/// The least height of the panel. As with the side panes, half of it is where a drag closes it.
const MIN_PANEL: f32 = 100.0;

/// The edge above the panel was dragged to this share of `room`, open or not.
fn drag_panel(s: &mut Ide, share: f32, room: f32, tx: &mut Tx) {
    if (1.0 - share) * room < MIN_PANEL / 2.0 {
        if s.panel_open {
            run_command(s, "workbench.action.closePanel", tx);
        }
        return;
    }
    s.panel_split = share.min(1.0 - MIN_PANEL / room);
    if !s.panel_open {
        s.toggle_panel();
        // Only a command takes the keyboard along.
        s.effects.retain(|e| !matches!(e, Effect::Focus(_)));
    }
}

/// Pulls a closed side pane out of the window's edge: `SplitView` has a grip for open ones only.
/// `way` is where the pane grows to.
fn edge_grip(key: &'static str, pane: fn(&mut Ide) -> &mut PaneState, way: f32) -> El {
    el().key(key)
        .w(GAP)
        .cursor(Cursor::ResizeColumn)
        .fill(Color::TRANSPARENT)
        .a11y_hidden()
        .focusable(false)
        .preserve_focus_on_press(true)
        .on_drag(move |s: &mut Ide, d, _| {
            s.pulling = d.phase != Phase::Up;
            match d.phase {
                Phase::Move => pane(s).drag_to(d.dx * way),
                Phase::Up if d.cancelled() => pane(s).set_open(false),
                _ => {}
            }
        })
}

pub fn view(s: &Ide, cx: &mut Cx<Ide>) -> El {
    let dark = s.cfg.dark.unwrap_or(cx.system_dark());
    let k = kit(dark);
    crate::icons::set_look(s.cfg.icon_theme.is_on().then_some(dark));
    let mut layer = Vec::new();
    let editor = editor::view(s, cx, k, &mut layer);
    // There also while the panel is closed: the editor would lose its place if it moved in the tree.
    let panel = terminal_view::view(
        s,
        cx.layout_size("terminal/tabs").map(|z| z[0]),
        k,
        &mut layer,
    );
    let panel = match s.panel_open {
        true => col().pb(GAP).child(card(panel, k)),
        false => panel,
    };
    let room = cx.layout_size("panel/split").map_or(0.0, |z| z[1] - GAP);
    let share = match s.panel_open {
        true if room > MIN_PANEL => s.panel_split.min(1.0 - MIN_PANEL / room),
        true => s.panel_split,
        false => 1.0,
    };
    let mut main = SplitPane::vertical(share, card(editor, k), panel)
        .key("panel/split")
        .handle_key("panel/resize")
        .label("Resize the panel")
        // Also the gap below the editor while the panel is closed.
        .divider_width(GAP)
        .handle_size(GAP)
        .divider_color(Color::TRANSPARENT)
        .active_color(Color::TRANSPARENT)
        // The panel's own minimum would keep a drag from closing it: `drag_panel` sees to that.
        .min_first(120.0)
        .on_change_tx(move |s: &mut Ide, share, tx| drag_panel(s, share, room, tx))
        .build(k);
    editor::leaves_keyboard(&mut main, "panel/resize");
    let menus = menu_bar::view(s, k, &mut layer);
    let (side_label, other) = match s.side {
        Side::Explorer => ("Explorer", None),
        Side::Search => ("Search", Some(search_view::view(s, k, &mut layer))),
        Side::Scm => ("Source Control", Some(scm_view::view(s, k, &mut layer))),
        Side::Extensions => ("Extensions", Some(ext::view::view(s, k))),
    };
    // There also behind another view: its tree would lose its place if it left. It keeps some height
    // of its own then: Rune warns of a list without any.
    let files = explorer::view(s, k, &mut layer)
        .grow(1.0)
        .min_h(if other.is_some() { 100.0 } else { 0.0 });
    let files = col().key("side/explorer").w_full().child(files);
    let files = if other.is_some() {
        files.h(0.0).clip_y().inert().a11y_hidden()
    } else {
        files.grow(1.0).min_h(0.0)
    };
    let other = other.map(|view| {
        col()
            .key(format!("side/{side_label}"))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(view)
    });
    // The padding keeps the rows off the card's edge.
    let side = col().px(4.0).child(files).children(other);
    let side = col().pr(GAP).pb(GAP).child(card(side, k));
    let agent = card(agent_panel::view(s, k), k);
    let agent = col().px(GAP).pb(GAP).child(agent);
    let main = match s.right.is_open() {
        true => col().child(main),
        // At the minimum size of the window an open one leaves the editor no point to spare.
        false => col().pr(GAP).child(main),
    };
    // `SplitView` gives its middle a background and lines of its own.
    let mut plain = k.clone();
    plain.c.bg_base = k.c.bg_deep;
    plain.c.border_muted = Color::TRANSPARENT;
    let mut panes = SplitView::new(main)
        .sidebar(&s.sidebar, |s: &mut Ide| &mut s.sidebar, side)
        .inspector(&s.right, |s: &mut Ide| &mut s.right, agent)
        .titlebar(false)
        .flat_main(true)
        .sidebar_padding(0.0, 0.0)
        .region_labels(side_label, "Agent")
        .build(&plain);
    for grip in ["sidebar-grip", "inspector-grip"] {
        editor::leaves_keyboard(&mut panes, grip);
    }
    // Beside the activity bar's buttons, and in the gap at the window's edge.
    let left = (!s.sidebar.is_open() || s.pulling).then(|| {
        let grip = edge_grip("side/pull", |s| &mut s.sidebar, 1.0);
        grip.pin(Some(ACTIVITY - GAP), Some(0.0), None, Some(0.0))
    });
    let right = (!s.right.is_open() || s.pulling).then(|| {
        let grip = edge_grip("agent/pull", |s| &mut s.right, -1.0);
        grip.pin(None, Some(0.0), Some(0.0), Some(0.0))
    });
    // Beside the agent panel and above the bottom one: what those ask must not be covered.
    let from_right = match s.right.is_open() {
        true => s.right.width(),
        false => GAP,
    };
    let from_bottom = GAP + (1.0 - share) * room;
    let wide = cx.layout_size("window/top").map_or(1200.0, |z| z[0]);
    let space = [
        (wide - from_right - 2.0 * GAP).clamp(200.0, 380.0),
        (share * room - 2.0 * GAP).max(120.0),
    ];
    let messages = ext::messages::view(s, space, k, &mut layer)
        .map(|el| el.pin(None, None, Some(from_right + GAP), Some(from_bottom + GAP)));
    let middle = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(activity_bar(s, k))
        .child(col().grow(1.0).min_w(0.0).h_full().child(panes))
        .children(left)
        .children(right)
        .children(messages);
    typing::view(s, cx, k, &mut layer);
    jump::view(s, cx, k, &mut layer);
    if let Overlay::Confirm(c) = &s.overlay {
        if ext::safe_button(c).is_some() {
            s.ext.care.note_shown(Instant::now());
        }
        confirm(c, k, &mut layer);
    }
    quick_open::view(s, k, &mut layer);
    settings::view(s, k, &mut layer);
    follow::view(s, k, &mut layer);
    let width = cx.layout_size(s.editor_key("editor/top")).map(|z| z[0]);
    inline_edit::view(s, width, k, &mut layer);
    let mut status = follow::status(s, k);
    status.extend([
        item("agent", s.agent.status().to_owned(), k),
        settings::model_picker(s, "status/model", k),
    ]);
    rune_kit::root(
        col()
            .w_full()
            .h_full()
            .fill(k.c.bg_deep)
            // Anywhere in the window, and before what is pressed gets it.
            .on_any_press(|s: &mut Ide, _, _, tx: &mut Tx| {
                tx.live_only();
                s.forget_jump();
                s.ext.pressed = None;
            })
            // `screen_box` changes nothing here but has Rune look at each element before it draws one
            // again as it was: its shortcut over them fails with two lists. See AGENTS.md.
            .child(el().key("window/top").w_full().h(0.0).screen_box(true))
            .child(menus)
            .child(middle)
            .child(status_view(s, status, k)),
        layer,
    )
    .overlay_target("window")
}

/// Width of the activity bar.
const ACTIVITY: f32 = 48.0;

fn activity_bar(s: &Ide, k: &Kit) -> El {
    // `title` is the command that gives the label: an answer such as `openide.side.explorer` has none.
    // Not `IconButton::expanded`, which fills the button.
    let button = |icon, open: bool, key, id: &'static str, title: &str| {
        IconButton::new(icon)
            .control_size(ControlSize::Large)
            .variant(match open {
                true => IconButtonVariant::Ghost,
                false => IconButtonVariant::GhostMuted,
            })
            .label(s.commands.title(title))
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .expanded(open)
            .key(key)
    };
    // The keyboard stays where it is on a press: a name being typed must not be taken before the
    // command drops it.
    let side_button = |icon, side, key, id, title| {
        let open = s.sidebar.is_open() && s.side == side;
        let button = button(icon, open, key, id, title)
            .keyboard_focus_only()
            .preserve_focus_on_press(true);
        let bar = open.then(|| {
            el().key("activity/active")
                .pin(Some(0.0), Some(0.0), None, Some(0.0))
                .w(2.0)
                .radius(1.0)
                .fill(k.c.text_accent)
        });
        row().w_full().center().child(button).children(bar)
    };
    col()
        .w(ACTIVITY)
        .h_full()
        .py(8.0)
        .gap(6.0)
        .items_center()
        .child(side_button(
            &icons::FILE_TREE,
            Side::Explorer,
            "activity/explorer",
            "openide.side.explorer",
            "workbench.view.explorer",
        ))
        .child(side_button(
            &icons::MAGNIFYING_GLASS,
            Side::Search,
            "activity/search",
            "openide.side.search",
            "workbench.action.findInFiles",
        ))
        .child(side_button(
            &icons::BRANCH,
            Side::Scm,
            "activity/scm",
            "openide.side.scm",
            "workbench.view.scm",
        ))
        .child(side_button(
            &icons::EXTENSIONS,
            Side::Extensions,
            "activity/extensions",
            "openide.side.extensions",
            "workbench.view.extensions",
        ))
        .child(button(
            &icons::SPEECH_BUBBLE,
            s.right.is_open(),
            "activity/agent",
            "workbench.action.toggleAuxiliaryBar",
            "workbench.action.toggleAuxiliaryBar",
        ))
        .child(button(
            &icons::TERMINAL,
            s.panel_open && s.panel == Panel::Terminal,
            "activity/terminal",
            "workbench.action.terminal.toggleTerminal",
            "workbench.action.terminal.toggleTerminal",
        ))
        .child(col().grow(1.0))
        .child(button(
            &icons::SETTINGS_GEAR,
            matches!(s.overlay, Overlay::Settings),
            "activity/settings",
            "workbench.action.openSettings",
            "workbench.action.openSettings",
        ))
}

fn confirm(c: &Confirm, k: &Kit, layer: &mut Vec<El>) {
    let focus = c.focus;
    let safe = ext::safe_button(c);
    let answer = move |s: &mut Ide, id: &str, tx: &mut Tx| {
        let closes = id == "openide.confirm.cancel";
        if safe.is_some_and(|safe| ext::too_soon(s, closes, safe, tx)) {
            return;
        }
        s.overlay = Overlay::None;
        s.effects.push(Effect::Focus(focus));
        s.keyboard = focus;
        run_answer(s, id, tx);
    };
    let buttons = c
        .buttons
        .iter()
        .enumerate()
        .fold(row().gap(8.0), |row, (i, &(label, id))| {
            row.child(
                Button::new(label)
                    .variant(if i == 0 {
                        ButtonVariant::Contrast
                    } else {
                        ButtonVariant::Neutral
                    })
                    .on_press(move |s: &mut Ide, tx: &mut Tx| answer(s, id, tx))
                    .build(k)
                    .key(format!("confirm/{id}")),
            )
        });
    Dialog::new("confirm/dialog", c.message.clone())
        .fit()
        .open(true)
        .on_close_tx(move |s: &mut Ide, tx: &mut Tx| answer(s, "openide.confirm.cancel", tx))
        .footer(buttons)
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, poll_until};
    use rune_kit::diff::FileDiff;

    /// Step 0: a diff. Step 1: nothing. Step 2: `filler` elements. Step 3: one more, whose size
    /// the view asks for, so that Rune lays out twice.
    fn diff_page(s: &Ide, cx: &mut Cx<Ide>) -> El {
        let (step, filler) = s.terminal_size;
        let height = cx.layout_size("late").map_or(1.0, |z| z[1]);
        let diff = (step == 0).then(|| {
            new_diff(|s: &Ide| &s.inline_diff, |s: &mut Ide| &mut s.inline_diff)
                .whole(true)
                .build(s, rune_theme_opencode::kit(true))
        });
        let filler = (0..if step < 2 { 0 } else { filler }).map(|i| col().key(format!("f{i}")));
        let late = (step == 3).then(|| col().key("late").h(20.0).child(col().h(height)));
        col().children(diff).children(filler).children(late)
    }

    /// Rune's own check stops the program if this goes wrong. It depends on how many elements there
    /// are by multiples of 64, so this goes through all of them.
    #[test]
    fn a_diff_that_goes_leaves_nothing_behind_in_rune() {
        for filler in 64..128 {
            let mut f = Fixture::new(&[]);
            let file = FileDiff::from_texts("a.rs", "one\ntwo\nthree\n", "one\n2\nthree\n");
            f.ide.inline_diff.set_files(vec![file]);
            let env = rune::Env::new(true, 1.0);
            let mut rt = rune::Runtime::new(f.ide, diff_page, (800.0, 600.0), env);
            for step in 0..4 {
                rt.update(|s, _| s.terminal_size = (step, filler));
                rt.frame(1.0 / 60.0);
                rt.frame(1.0 / 60.0);
            }
        }
    }

    #[test]
    fn folder_is_remembered_and_reopened() {
        let f = Fixture::new(&["a.txt"]);
        let mut again = Ide::new(f.dir.path().join("cfg/config.json"));
        again.open_start(None);
        assert_eq!(again.folder, f.ide.folder);
        assert!(again.folder.is_some() && again.files.contains("a.txt"));
        assert!(!again.folder.unwrap().to_string_lossy().starts_with(r"\\?\"));
    }

    /// A new start with the settings as they are on disk now.
    fn start(f: &Fixture, arg: Option<&Path>) -> Ide {
        let mut ide = Ide::new(f.dir.path().join("cfg/config.json"));
        ide.open_start(arg);
        ide
    }

    fn start_notice(f: &Fixture, file: &str) -> String {
        start(f, Some(&f.path(file))).notice.unwrap_or_default()
    }

    #[test]
    fn a_start_with_a_file_tells_of_unreadable_settings() {
        let f = Fixture::new(&["a.txt"]);
        let cfg = f.dir.path().join("cfg/config.json");
        fs::write(&cfg, "{").unwrap();
        let unreadable = "Could not read";
        assert_eq!(start_notice(&f, "a.txt").matches(unreadable).count(), 1);
        // What opening the folder says takes the place of it.
        let mut ide = Ide::new(cfg);
        ide.bulk = Bulk::busy();
        ide.open_start(Some(&f.path("a.txt")));
        let said = ide.notice.unwrap();
        assert!(said.contains("Still writing files"), "{said}");
        assert_eq!(said.matches(unreadable).count(), 1, "{said}");
        // Nor does a file that is not there.
        let said = start_notice(&f, "gone.txt");
        assert!(said.contains("Could not open"), "{said}");
        assert_eq!(said.matches(unreadable).count(), 1, "{said}");
    }

    fn tabs(ide: &Ide) -> Vec<String> {
        ide.docs.iter().map(|d| name(&d.path)).collect()
    }

    fn front(ide: &Ide) -> Option<String> {
        ide.active_doc().map(|d| name(&d.path))
    }

    #[test]
    fn tabs_come_back() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let work = f.ide.folder.clone().unwrap();
        let out = work.with_file_name("out.txt");
        fs::write(&out, "secret of out\n").unwrap();
        f.open("a.txt");
        f.open("b.txt");
        f.ide.open_file(&out);
        f.ide.new_untitled();
        f.edit();
        f.open("a.txt");
        f.edit(); // that is not on disk, and must not come back
        f.ide.shut_down();

        let path = f.dir.path().join("cfg/config.json");
        let kept = fs::read_to_string(&path).unwrap();
        assert!(!kept.contains("Untitled") && !kept.contains("new "));
        assert!(!kept.contains("secret of out"));
        assert_eq!(fs::read_dir(&work).unwrap().count(), 2);

        for arg in [None, Some(&*work)] {
            fs::write(&path, &kept).unwrap();
            let mut ide = start(&f, arg);
            assert_eq!(tabs(&ide), ["a.txt", "b.txt", "out.txt"]);
            assert_eq!(front(&ide).as_deref(), Some("a.txt"));
            assert!(ide.effects.is_empty() && ide.notice.is_none());
            assert!(ide.docs.iter().all(|d| !d.dirty() && !d.text.focused));
            assert_eq!(ide.docs[0].text.text, "text\n");
            // Follow mode, had it been on, has nothing to tell of them.
            ide.follow.forced = Some(true);
            crate::testing::sync(&mut ide, false);
            assert_eq!(ide.followed_files(), 0);
        }
    }

    #[test]
    fn a_list_that_cannot_be_cleared_brings_no_tabs() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.shut_down();
        // Settings are written there first.
        fs::create_dir(f.dir.path().join("cfg/config.json.tmp")).unwrap();
        let ide = start(&f, None);
        assert!(ide.folder.is_some() && ide.docs.is_empty());
        assert!(ide.notice.unwrap().contains("Could not save the settings"));
    }

    #[test]
    fn a_start_reads_only_so_much_and_the_front_tab_always() {
        let names = ["0", "1", "2", "3", "4", "5", "front", "6"];
        let mut f = Fixture::new(&names);
        for n in names {
            fs::write(f.path(n), "x".repeat(4 * 1024 * 1024)).unwrap();
            f.open(n);
        }
        f.open("front");
        f.ide.shut_down();
        let ide = start(&f, None);
        // 20 MB: the one in front and four more, in their order.
        assert_eq!(tabs(&ide), ["0", "1", "2", "3", "front"]);
        assert_eq!(front(&ide).as_deref(), Some("front"));
        assert!(ide.notice.is_none());
    }

    #[test]
    fn tabs_are_kept_only_once_the_window_really_closes() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let path = f.dir.path().join("cfg/config.json");
        let kept = || Config::load(&path).unwrap().open_files.len();
        let ask = |f: &mut Fixture| {
            let answer = on_close_request(&mut f.ide, &mut Tx::default());
            assert!(matches!(answer, CloseResponse::Defer) && f.asks());
            assert_eq!(kept(), 0);
        };
        f.open("a.txt");
        f.open("b.txt");
        f.edit();
        ask(&mut f);
        f.answer("openide.confirm.cancel");
        f.ide.run_effects(&mut Tx::default());
        assert_eq!(kept(), 0);
        ask(&mut f);
        f.answer("openide.quit.discard");
        assert_eq!(f.ide.effects, [Effect::CloseWindow]);
        f.ide.run_effects(&mut Tx::default());

        let mut again = start(&f, None);
        assert_eq!(tabs(&again), ["a.txt", "b.txt"]);
        assert_eq!(again.docs[1].text.text, "text\n");
        assert_eq!(kept(), 0);
        let answer = on_close_request(&mut again, &mut Tx::default());
        assert!(matches!(answer, CloseResponse::Close));
        assert_eq!(kept(), 2);
    }

    #[test]
    fn save_all_on_closing_keeps_the_file_an_untitled_document_became() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        for _ in 0..2 {
            f.ide.new_untitled();
        }
        f.edit(); // the other one stays empty
        let doc = f.ide.active_doc().unwrap().path.clone();
        on_close_request(&mut f.ide, &mut Tx::default());
        f.ide.effects.clear();
        f.answer("openide.quit.saveAll");
        let asked = std::mem::take(&mut f.ide.effects);
        assert!(matches!(&asked[..], [Effect::PickSavePath { doc: d, .. }] if *d == doc));
        f.ide.save_as(&doc, &f.path("n.txt"), Then::Quit);
        assert_eq!(f.ide.effects.last(), Some(&Effect::CloseWindow));
        f.ide.run_effects(&mut Tx::default());
        let kept = fs::read_to_string(f.dir.path().join("cfg/config.json")).unwrap();
        assert!(!kept.contains("Untitled"));
        let again = start(&f, None);
        assert_eq!(tabs(&again), ["a.txt", "n.txt"]);
        assert_eq!(front(&again).as_deref(), Some("n.txt"));
    }

    #[test]
    fn files_that_are_gone_do_not_come_back() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "big", "bin", "latin", "d.txt"]);
        for n in ["a.txt", "b.txt", "big", "bin", "latin", "d.txt", "c.txt"] {
            f.open(n);
        }
        f.ide.shut_down();
        fs::remove_file(f.path("a.txt")).unwrap();
        fs::remove_file(f.path("c.txt")).unwrap();
        fs::remove_file(f.path("d.txt")).unwrap();
        fs::create_dir(f.path("d.txt")).unwrap();
        fs::write(f.path("bin"), b"\0").unwrap();
        fs::write(f.path("latin"), b"\xe9").unwrap();
        let big = fs::File::create(f.path("big")).unwrap();
        big.set_len(MAX_LEN + 1).unwrap();
        let ide = start(&f, None);
        assert_eq!(tabs(&ide), ["b.txt"]);
        // Its own tab is gone, so another one is in front.
        assert_eq!(front(&ide).as_deref(), Some("b.txt"));
        assert!(ide.notice.is_none() && ide.effects.is_empty());
    }

    #[test]
    fn another_folder_brings_no_tabs() {
        let mut f = Fixture::new(&["a.txt", "other/b.txt"]);
        f.open("a.txt");
        f.ide.shut_down();
        assert!(start(&f, Some(&f.path("other"))).docs.is_empty());
        // Nor do they wait for the first folder: the list was that of the folder opened last.
        assert!(start(&f, Some(&f.path(""))).docs.is_empty());
    }

    #[test]
    fn a_crash_after_changing_folder_brings_no_tabs() {
        let mut f = Fixture::new(&["a.txt", "other/b.txt"]);
        f.open("a.txt");
        f.ide.shut_down();
        let mut ide = start(&f, None);
        assert_eq!(tabs(&ide), ["a.txt"]);
        ide.open_folder(f.path("other"));
        drop(ide);
        let again = start(&f, None);
        assert!(again.folder.as_ref().unwrap().ends_with("other"));
        assert!(again.docs.is_empty());
    }

    /// So a file that stops the app does so once.
    #[test]
    fn a_start_that_did_not_end_well_brings_no_tabs_next_time() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.shut_down();
        assert_eq!(tabs(&start(&f, None)), ["a.txt"]);
        assert!(start(&f, None).docs.is_empty());
    }

    #[test]
    fn unreadable_settings_are_not_written_on_closing() {
        let f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/config.json");
        fs::write(&path, "{").unwrap();
        let mut ide = start(&f, Some(&f.path("a.txt")));
        ide.notice = None;
        ide.shut_down();
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
        assert!(ide.notice.is_none());
        // Also if they broke only since the start.
        let mut ide = Ide::new(f.dir.path().join("cfg/other.json"));
        ide.open_start(Some(&f.path("a.txt")));
        fs::write(f.dir.path().join("cfg/other.json"), "{").unwrap();
        ide.shut_down();
        let kept = fs::read_to_string(f.dir.path().join("cfg/other.json"));
        assert_eq!(kept.unwrap(), "{");
    }

    #[test]
    fn closing_keeps_settings_written_by_another_window() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let path = f.dir.path().join("cfg/config.json");
        let mut other = Config::load(&path).unwrap();
        other.dark = Some(true);
        other.last_folder = None;
        other.editor.font_size = 20.0;
        other.save(&path).unwrap();
        f.ide.shut_down();
        let kept = Config::load(&path).unwrap();
        assert_eq!((kept.dark, kept.editor), (Some(true), other.editor));
        assert_eq!(tabs(&start(&f, None)), ["a.txt"]);
    }

    #[test]
    fn a_tab_that_follow_mode_opened_is_not_kept() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.ide.follow.forced = Some(true);
        fs::write(f.path("b.txt"), "agent\n").unwrap();
        crate::testing::until(&mut f.ide, false, |s| s.docs.len() == 2);
        f.ide.shut_down();
        let ide = start(&f, None);
        assert_eq!((tabs(&ide), ide.active), (vec!["a.txt".into()], Some(0)));
    }

    #[test]
    fn a_tab_that_follow_mode_opened_is_kept_once_the_user_chose_it() {
        for strip in [true, false] {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            f.open("a.txt");
            f.ide.follow.forced = Some(true);
            let path = f.path("b.txt");
            fs::write(&path, "agent\n").unwrap();
            crate::testing::until(&mut f.ide, false, |s| s.docs.len() == 2);
            f.open("a.txt");
            if strip {
                let mut rt = crate::testing::window(f.ide);
                crate::testing::click(&mut rt, "t-b.txt");
                assert_eq!(front(&rt.state).as_deref(), Some("b.txt"));
                rt.update(|s, _| s.shut_down());
            } else {
                f.ide.open_for_user(&path);
                f.ide.shut_down();
            }
            let path = f.dir.path().join("cfg/config.json");
            assert_eq!(Config::load(&path).unwrap().open_files.len(), 2, "{strip}");
        }
    }

    #[test]
    fn only_paths_as_they_are_kept_come_back() {
        let f = Fixture::new(&["a.txt", "sub/b.txt"]);
        let work = f.ide.folder.clone().unwrap();
        let out = work.with_file_name("out.txt");
        fs::write(&out, "x").unwrap();
        let mut files: Vec<PathBuf> = vec![
            "a.txt".into(),
            "Cargo.toml".into(), // is there, in the folder tests run in
            "Untitled-1".into(),
            "".into(),
            "NUL".into(),
            r"\\.\NUL".into(),
            r"\\localhost\none\x.txt".into(),
            work.join("sub/../a.txt"),
            work.join("../out.txt"),
            work.clone(),
            work.join("a.txt"),
            work.join("a.txt"),
            work.join("sub").join("b.txt"),
        ];
        let linked = crate::testing::link_dir(&work.join("sub"), &work.join("link"));
        if linked {
            files.push(work.join("link").join("b.txt"));
        }
        if cfg!(windows) {
            files.push(work.join("A.TXT"));
        }
        let mut ide = Ide::new(f.dir.path().join("cfg/config.json"));
        ide.open_folder(work.clone());
        ide.restore_tabs(files, Some("nonsense".into()));
        assert_eq!(tabs(&ide), ["a.txt", "b.txt"]);
        assert!(ide.notice.is_none());
    }

    #[test]
    fn a_long_list_opens_only_so_many_tabs() {
        let f = Fixture::new(&[]);
        let work = f.ide.folder.clone().unwrap();
        for i in 0..MAX_TABS + 5 {
            fs::write(work.join(format!("{i}.txt")), "x").unwrap();
        }
        let path = f.dir.path().join("cfg/config.json");
        let mut cfg = Config::load(&path).unwrap();
        cfg.open_files = (0..10_000).map(|i| work.join(format!("{i}.txt"))).collect();
        cfg.active_file = Some(work.join("7.txt"));
        cfg.save(&path).unwrap();
        let ide = start(&f, None);
        assert_eq!((ide.docs.len(), ide.active), (MAX_TABS, Some(7)));
    }

    #[test]
    fn a_folder_that_is_away_keeps_its_tabs() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.shut_down();
        let away = f.dir.path().join("away");
        crate::testing::move_folder(&f.path(""), &away);
        let mut ide = start(&f, None);
        assert!(ide.docs.is_empty() && ide.notice.is_none());
        ide.shut_down();
        crate::testing::move_folder(&away, &f.path(""));
        assert_eq!(tabs(&start(&f, None)), ["a.txt"]);
    }

    /// Starts with `cfg/config.json` as it is and does what saves the settings.
    fn start_and_save(f: &Fixture) -> Ide {
        let mut ide = Ide::new(f.dir.path().join("cfg/config.json"));
        ide.open_start(Some(&f.path("a.txt")));
        assert!(ide.notice.as_ref().unwrap().contains("not saved"));
        ide.notice = None;
        ide.use_model("P", "m");
        assert!(ide.notice.as_ref().unwrap().contains("not saved"));
        ide
    }

    #[test]
    fn settings_that_do_not_parse_are_kept() {
        let f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/config.json");
        for bad in [r#"{"providers": ["sk-secret"]}"#, "{", ""] {
            fs::write(&path, bad).unwrap();
            let ide = start_and_save(&f);
            assert!(!ide.notice.unwrap().contains("sk-secret"));
            assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[cfg(windows)]
    #[test]
    fn settings_that_were_locked_at_start_are_kept() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/config.json");
        let mut own = Ide::new(path.clone());
        own.cfg.dark = Some(true);
        own.save_cfg();
        let before = fs::read(&path).unwrap();
        let lock = fs::File::options().read(true).share_mode(0).open(&path);
        let mut ide = Ide::new(path.clone());
        drop(lock.unwrap());
        ide.open_folder(f.path(""));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(ide.notice.unwrap().contains("not saved"));
    }

    #[test]
    fn start_with_a_file_opens_its_folder_too() {
        let f = Fixture::new(&["a.txt"]);
        let mut ide = Ide::new(f.dir.path().join("cfg2/config.json"));
        ide.open_start(Some(&f.path("a.txt")));
        assert_eq!(ide.folder, f.ide.folder);
        assert_eq!(ide.tab_index("a.txt"), Some(0));
        ide.open_start(Some(&f.path("missing")));
        assert!(ide.notice.is_some());
    }

    #[test]
    fn open_file_twice_is_one_tab_and_uneditable_is_a_notice() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.open("b.txt");
        f.open("a.txt");
        assert_eq!((f.ide.docs.len(), f.ide.active), (2, Some(0)));
        fs::write(f.path("bin"), b"\0").unwrap();
        f.open("bin");
        assert_eq!((f.ide.docs.len(), f.ide.active), (2, Some(0)));
        assert!(f.ide.notice.as_ref().unwrap().contains("binary"));
    }

    #[test]
    fn opening_and_closing_tabs_leaves_the_keyboard_alone() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.open("b.txt");
        f.open("a.txt");
        f.ide.close_tab(0);
        assert!(f.ide.effects.is_empty());
    }

    #[test]
    fn unsavable_settings_are_a_notice() {
        let mut f = Fixture::new(&["a.txt"]);
        // A file where the settings folder should be.
        f.ide.cfg_path = f.path("a.txt").join("config.json");
        f.ide.save_cfg();
        assert!(f.ide.notice.unwrap().contains("settings"));
    }

    #[test]
    fn a_folder_without_ignore_rules_says_so() {
        let mut f = Fixture::new(&["a.txt", "sub/b.txt"]);
        assert_eq!(f.ide.notice, None);
        let link = f.path(".gitignore");
        if !crate::testing::link_dir(&f.path("sub"), &link) {
            println!("no links: not tested");
            return;
        }
        for folder in ["", "sub"] {
            f.ide.notice = None;
            f.ide.open_folder(f.path(folder));
            let notice = f.ide.notice.clone().unwrap();
            let start = "Ignore rules are off: ";
            assert!(notice.starts_with(start) && notice.ends_with(".gitignore is a link."));
        }
        let notice = start_notice(&f, "a.txt");
        assert!(notice.ends_with(".gitignore is a link."), "{notice}");
        fs::write(f.path("bin"), b"\0").unwrap();
        let notice = start_notice(&f, "bin");
        assert!(notice.contains(" is a link.\n") && notice.contains("binary"));
    }

    #[test]
    fn failed_save_keeps_dirty() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        fs::remove_dir_all(f.dir.path().join("work")).unwrap();
        // A file where the folder was: saving would make a missing folder again.
        fs::write(f.dir.path().join("work"), "").unwrap();
        f.run("workbench.action.files.save");
        assert!(f.ide.docs[0].dirty());
        assert!(f.ide.notice.is_some() && !f.asks());
    }

    #[test]
    fn close_dirty_tab_asks() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.edit();
        f.open("b.txt");
        // The close button of a background tab.
        f.ide.target = Some(f.ide.docs[0].path.clone());
        f.run("workbench.action.closeActiveEditor");
        assert!(f.asks());
        f.answer("openide.confirm.cancel");
        assert_eq!((f.names().len(), f.ide.target.clone()), (2, None));

        f.ide.close_tab(0);
        f.answer("openide.close.save");
        assert_eq!(f.names(), ["b.txt"]);
        assert_eq!(f.ide.active, Some(0));
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "new text\n");

        f.edit();
        f.run("workbench.action.closeActiveEditor");
        f.answer("openide.close.discard");
        assert_eq!((f.names().len(), f.ide.active), (0, None));
        assert_eq!(fs::read_to_string(f.path("b.txt")).unwrap(), "text\n");
    }

    #[test]
    fn closing_a_tab_from_the_file_tree_leaves_the_keyboard_there() {
        use crate::testing::{click, place, window};
        const CLOSE: &str = "workbench.action.closeActiveEditor";
        for left_focused in [false, true] {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            f.open("a.txt");
            f.open("b.txt");
            let mut rt = window(f.ide);
            click(&mut rt, "b.txt");
            assert_eq!(place(&mut rt), Place::Explorer);
            // As if the caret had been in it when another file came to the front.
            rt.state.docs[0].text.focused = left_focused;
            rt.update(|s, tx| run_command(s, CLOSE, tx));
            assert_eq!(front(&rt.state).as_deref(), Some("a.txt"));
            assert_eq!(place(&mut rt), Place::Explorer, "{left_focused}");
        }
        // From the editor it goes on to the next one.
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.ide.open_for_user(&f.path("b.txt"));
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        rt.update(|s, tx| run_command(s, CLOSE, tx));
        assert_eq!(place(&mut rt), Place::Editor);
    }

    /// Every answer to the question about unsaved text gives the keyboard back to what had it.
    #[test]
    fn closing_an_unsaved_tab_gives_the_keyboard_back() {
        use crate::testing::{click, place, window};
        const CLOSE: &str = "workbench.action.closeActiveEditor";
        let answers = [
            "confirm/openide.close.save",
            "confirm/openide.close.discard",
            "confirm/openide.confirm.cancel",
        ];
        for from in ["explorer/tree", "agent/input", EDITOR] {
            for answer in answers {
                let mut f = Fixture::new(&["a.txt", "b.txt"]);
                f.open("a.txt");
                f.open("b.txt");
                f.edit();
                let path = f.path("a.txt");
                let mut rt = window(f.ide);
                rt.state.docs[0].text.focused = true;
                rt.update(|_, tx| tx.focus(from, false));
                rt.frame(0.1);
                rt.update(|s, tx| run_command(s, CLOSE, tx));
                rt.frame(0.3);
                click(&mut rt, answer);
                rt.frame(0.5);
                let left = 1 + usize::from(answer == answers[2]);
                assert_eq!(rt.state.docs.len(), left, "{answer}");
                let has = std::cell::Cell::new(false);
                rt.update(|_, tx| has.set(tx.focus_within(from)));
                assert!(has.get(), "{from} {answer}");
                if from == "explorer/tree" {
                    assert_eq!(place(&mut rt), Place::Explorer, "{answer}");
                }
                assert_eq!(fs::read_to_string(&path).unwrap(), "text\n");
                assert!(!rt.state.docs[0].dirty());
            }
        }
    }

    #[test]
    fn save_as_of_a_tab_that_closes_leaves_the_keyboard_in_the_tree() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.run("workbench.action.files.newUntitledFile");
        f.edit();
        f.ide.effects.clear();
        f.ide.keyboard = "explorer/tree";
        let doc = f.ide.docs[1].path.clone();
        f.ide.save_as(&doc, &f.path("n.txt"), Then::CloseTab);
        assert_eq!(f.names(), ["a.txt"]);
        assert!(f.ide.effects.is_empty() && !f.ide.docs[0].text.focused);
    }

    #[test]
    fn save_conflict_asks() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        fs::write(f.path("a.txt"), "outside").unwrap();
        f.run("workbench.action.files.save");
        f.answer("openide.confirm.cancel");
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "outside");
        // Save on closing meets the same conflict: the tab must stay.
        f.ide.close_tab(0);
        f.answer("openide.close.save");
        assert_eq!(f.names().len(), 1);
        f.answer("openide.save.overwrite");
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "new text\n");
        assert!(!f.ide.docs[0].dirty());

        f.edit();
        fs::write(f.path("a.txt"), "outside").unwrap();
        f.run("workbench.action.files.save");
        f.answer("workbench.action.files.revert");
        assert_eq!(f.ide.docs[0].text.text, "outside");
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn quit_asks_once_for_all() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.edit();
        f.open("b.txt");
        f.edit();
        f.run("workbench.action.closeWindow");
        assert!(f.asks() && f.ide.effects.is_empty());
        // One file conflicts: the window stays, showing that question.
        fs::write(f.path("b.txt"), "outside").unwrap();
        f.answer("openide.quit.saveAll");
        assert!(f.asks() && f.ide.effects.is_empty());
        // Then it goes on with the others.
        let c = f.path("c.txt");
        fs::write(&c, "text\n").unwrap();
        f.open("c.txt");
        f.edit();
        fs::write(&c, "outside").unwrap();
        f.ide.effects.clear();
        f.answer("openide.save.overwrite");
        assert_eq!(disk(&f, "b.txt"), "new text\n");
        assert!(f.asks() && f.ide.effects.is_empty());
        f.answer("workbench.action.files.revert");
        assert_eq!((disk(&f, "c.txt"), f.asks()), ("outside".into(), false));
        assert_eq!(f.ide.effects, [Effect::CloseWindow]);
    }

    fn disk(f: &Fixture, file: &str) -> String {
        fs::read_to_string(f.path(file)).unwrap()
    }

    #[test]
    fn a_moved_tab_comes_to_the_front() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for n in ["a.txt", "b.txt", "c.txt"] {
            f.open(n);
        }
        f.ide.move_tab(0, 0, 2);
        assert_eq!(f.names(), ["b.txt", "c.txt", "a.txt"]);
        assert_eq!(name(&f.ide.active_doc().unwrap().path), "a.txt");
    }

    #[test]
    fn clean_docs_reload_and_dirty_ones_do_not() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.open("b.txt");
        f.edit();
        for n in ["a.txt", "b.txt"] {
            fs::write(f.path(n), "outside").unwrap();
        }
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.docs[0].text.text, "outside");
        assert!(!f.ide.docs[0].dirty() && !f.ide.docs[0].changed_on_disk());
        assert_eq!(f.ide.docs[1].text.text, "new text\n");
        assert!(f.ide.docs[1].dirty() && f.ide.docs[1].changed_on_disk());
        assert!(f.ide.effects.is_empty() && f.ide.notice.is_none());
    }

    #[test]
    fn a_change_on_disk_reaches_tabs_tree_and_quick_open() {
        let mut f = Fixture::new(&["a.txt"]);
        poll_until(&mut f.ide, |s| !s.file_list.paths().is_empty());
        f.open("a.txt");
        fs::write(f.path("a.txt"), "outside").unwrap();
        fs::write(f.path("new.txt"), "").unwrap();
        poll_until(&mut f.ide, |s| {
            s.docs[0].text.text == "outside" && s.files.contains("new.txt")
        });
        f.run("workbench.action.quickOpen");
        poll_until(
            &mut f.ide,
            |s| matches!(&s.overlay, Overlay::QuickOpen(p) if p.rows.iter().any(|r| r.id == "new.txt")),
        );
        assert_eq!(f.ide.docs.len(), 1);
    }

    #[test]
    fn a_change_on_disk_waits_for_the_name_being_typed() {
        let mut f = Fixture::new(&["a.txt"]);
        f.run("explorer.newFile");
        fs::write(f.path("new.txt"), "").unwrap();
        poll_until(&mut f.ide, |s| !s.stale_folders.is_empty());
        let row = f.ide.files.editing().unwrap().to_owned();
        f.ide.files.take_edit();
        f.ide.rename(&row, ""); // what Escape does
        poll(&mut f.ide);
        assert!(f.ide.files.contains("new.txt") && !f.ide.files.contains(&row));
        assert!(f.ide.stale_folders.is_empty());
    }

    #[test]
    fn choosing_a_file_focuses_the_editor_only_if_it_opened() {
        let mut f = Fixture::new(&["a.txt"]);
        fs::write(f.path("bin"), b"\0").unwrap();
        f.ide.open_for_user(&f.path("a.txt"));
        assert_eq!(
            std::mem::take(&mut f.ide.effects),
            [Effect::Focus("editor/code")]
        );
        // Else typing would go into a.txt.
        f.ide.open_for_user(&f.path("bin"));
        assert!(f.ide.notice.is_some() && f.ide.effects.is_empty());
        // The same through quick open.
        f.ide.overlay = Overlay::QuickOpen(Default::default());
        crate::quick_open::choose(&mut f.ide, "bin");
        assert!(matches!(f.ide.overlay, Overlay::None));
        assert!(f.ide.notice.is_some());
        assert_eq!(std::mem::take(&mut f.ide.effects), [Effect::Blur]);
        f.ide.overlay = Overlay::QuickOpen(Default::default());
        crate::quick_open::choose(&mut f.ide, "a.txt");
        assert_eq!(f.ide.effects, [Effect::Focus("editor/code")]);
    }

    #[test]
    fn palette_lists_titled_commands_only() {
        let mut f = Fixture::new(&[]);
        f.run("workbench.action.showCommands");
        let Overlay::Palette(p) = &f.ide.overlay else {
            panic!("no palette")
        };
        assert!(p.rows.iter().all(|r| !r.label.is_empty()));
        assert!(p.rows.iter().all(|r| r.id != "openide.quit.discard"));
        let titled = f.ide.commands.all().iter().filter(|c| !c.title.is_empty());
        assert_eq!(p.rows.len(), titled.count());
        let save = p
            .rows
            .iter()
            .find(|r| r.id == "workbench.action.files.save")
            .unwrap();
        assert_eq!(
            (save.label.as_str(), save.keys.as_deref()),
            ("Save", Some("mod+s"))
        );
    }

    #[test]
    fn go_to_line_places_the_caret() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.docs[0].text = rune::TextEdit::new("one\nt\u{e9}o\nthree");
        for (line, column, caret) in [(2, 1, 4), (2, 3, 7), (2, 99, 8), (3, 1, 9), (99, 1, 9)] {
            f.ide.go_to(line, column);
            assert_eq!(f.ide.docs[0].text.focus, caret, "{line}:{column}");
        }
    }

    #[test]
    fn rename_follows_open_tabs_and_never_replaces() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        fs::create_dir(f.path("dir")).unwrap();
        fs::write(f.path("dir/in.txt"), "in").unwrap();
        f.open("a.txt");
        f.edit();
        f.open("dir/in.txt");

        f.ide.rename("a.txt", "b.txt");
        assert!(f.ide.notice.take().unwrap().contains("exists"));
        assert_eq!(fs::read_to_string(f.path("b.txt")).unwrap(), "text\n");
        for bad in ["../x", "x/y", r"x\y", "..", "", "a:b"] {
            f.ide.rename("a.txt", bad);
            assert!(f.path("a.txt").exists(), "{bad}");
        }

        f.ide.rename("a.txt", "A.txt"); // only the case, one file on Windows
        assert!(f.ide.files.contains("A.txt"));
        f.ide.rename("A.txt", "c.txt");
        f.ide.rename("dir", "moved");
        assert_eq!(f.ide.tab_index("c.txt"), Some(0));
        assert_eq!(f.ide.tab_index("moved/in.txt"), Some(1));
        assert!(f.ide.docs[0].dirty() && !f.ide.docs[1].changed_on_disk());
        assert!(f.ide.files.contains("moved") && !f.ide.files.contains("a.txt"));
        f.run("workbench.action.files.save");
        assert!(!f.path("dir").exists());
    }

    #[test]
    fn new_file_is_named_in_the_tree_then_opened() {
        let mut f = Fixture::new(&["a.txt"]);
        fs::create_dir(f.path("dir")).unwrap();
        f.ide.open_folder(f.path(""));
        f.ide.files.select("dir");
        f.run("explorer.newFile");
        let row = f.ide.files.editing().unwrap().to_owned();
        assert_eq!(f.ide.files.parent(&row), Some("dir"));
        // What the tree does on Return.
        f.ide.files.take_edit();
        f.ide.rename(&row, "n.rs");
        assert!(f.path("dir/n.rs").is_file());
        assert!(f.ide.files.contains("dir/n.rs") && !f.ide.files.contains(&row));
        assert_eq!(f.ide.tab_index("dir/n.rs"), Some(0));

        f.ide.files.select("a.txt");
        f.run("explorer.newFile");
        let row = f.ide.files.editing().unwrap().to_owned();
        assert_eq!(f.ide.files.parent(&row), None);
        f.ide.files.take_edit();
        f.ide.rename(&row, "a.txt");
        assert!(f.ide.notice.is_some() && !f.ide.files.contains(&row));
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "text\n");
    }

    #[test]
    fn delete_asks_and_keeps_unsaved_tabs() {
        let mut f = Fixture::new(&[]);
        fs::create_dir(f.path("dir")).unwrap();
        for n in ["dir/a.txt", "dir/b.txt", "dirt.txt"] {
            fs::write(f.path(n), "text").unwrap();
            f.open(n);
        }
        f.ide.open_folder(f.path(""));
        f.ide.show_tab(1);
        f.edit();
        f.ide.files.select("dir");
        f.run("deleteFile");
        assert!(f.asks() && f.ide.effects.is_empty());
        f.answer("openide.confirm.cancel");
        assert!(f.ide.effects.is_empty() && f.ide.target.is_none());

        f.run("deleteFile");
        f.answer("openide.delete.confirm");
        let [Effect::Trash(path)] = &f.ide.effects[..] else {
            panic!("{:?}", f.ide.effects)
        };
        let path = path.clone();
        fs::remove_dir_all(&path).unwrap(); // stands in for the recycle bin
        f.ide.trashed(&path);
        assert_eq!(f.names(), ["b.txt", "dirt.txt"]);
        assert!(f.ide.docs[0].dirty() && !f.ide.files.contains("dir"));
    }

    #[test]
    fn find_steps_through_matches_and_wraps() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.docs[0].text = rune::TextEdit::new("Ab ab xx AB");
        f.ide.docs[0].text.set_caret(1);
        f.run("actions.find");
        f.ide.find.as_mut().unwrap().query.insert("ab");
        f.ide.find_first();
        let mut seen = vec![f.ide.docs[0].text.anchor];
        for id in [
            "editor.action.nextMatchFindAction",
            "editor.action.nextMatchFindAction",
            "editor.action.previousMatchFindAction",
        ] {
            f.run(id);
            seen.push(f.ide.docs[0].text.anchor);
        }
        assert_eq!(seen, [3, 9, 0, 9]);
        assert_eq!(f.ide.find_matches().len(), 3);
        assert!(!f.ide.docs[0].text.has_history());
        f.run("closeFindWidget");
        assert!(f.ide.find.is_none());
    }

    #[test]
    fn pressing_the_view_that_shows_closes_the_side_bar() {
        let mut f = Fixture::new(&["a.txt"]);
        let effects = |f: &mut Fixture| std::mem::take(&mut f.ide.effects);
        f.ide.press_side(Side::Explorer);
        assert!(!f.ide.sidebar.is_open());
        // No document to give the keyboard to.
        assert_eq!(effects(&mut f), [Effect::Blur]);
        f.ide.press_side(Side::Search);
        assert!(f.ide.sidebar.is_open() && f.ide.side == Side::Search);
        // What is typed next is the query, not text for the file.
        assert_eq!(effects(&mut f), [Effect::Focus("search/query")]);
        f.ide.press_side(Side::Explorer);
        assert_eq!(effects(&mut f), [Effect::Focus("explorer/tree")]);
        f.ide.press_side(Side::Search);
        f.open("a.txt");
        effects(&mut f);
        f.ide.press_side(Side::Search);
        assert!(!f.ide.sidebar.is_open());
        assert_eq!(effects(&mut f), [Effect::Focus("editor/code")]);
        f.ide.show_side(Side::Search);
        assert!(f.ide.sidebar.is_open());
    }

    #[test]
    fn a_name_half_typed_is_dropped_when_another_view_shows() {
        let mut f = Fixture::new(&["a.txt"]);
        for id in ["explorer.newFile", "renameFile"] {
            f.ide.files.select("a.txt");
            f.run(id);
            f.ide.files.editor_mut().unwrap().insert("half");
            f.ide.show_side(Side::Explorer);
            assert!(f.ide.files.editing().is_some(), "{id}");
            f.run("workbench.action.findInFiles");
            assert!(f.ide.files.editing().is_none(), "{id}");
            let rows: Vec<_> = f.ide.files.children(None).collect();
            assert_eq!(rows, ["a.txt"], "{id}");
            assert!(f.path("a.txt").exists() && !f.path("half").exists());
            assert!(f.ide.notice.is_none());
        }
    }

    #[test]
    fn a_name_half_typed_is_dropped_when_the_side_bar_closes() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let closers: [(fn(&mut Fixture), _); 3] = [
            (
                |f| f.run("workbench.action.toggleSidebarVisibility"),
                "editor/code",
            ),
            (|f| f.run("openide.side.explorer"), "editor/code"),
            (|f| f.run("openide.side.search"), "search/query"),
        ];
        for (close, focus) in closers {
            for id in ["explorer.newFile", "renameFile"] {
                f.ide.files.select("a.txt");
                f.run(id);
                f.ide.files.editor_mut().unwrap().insert("half");
                f.ide.effects.clear();
                close(&mut f);
                assert_eq!(f.ide.effects, [Effect::Focus(focus)], "{id}");
                assert!(f.ide.files.editing().is_none(), "{id}");
                let rows: Vec<_> = f.ide.files.children(None).collect();
                assert_eq!(rows, ["a.txt"], "{id}");
                assert!(f.path("a.txt").exists() && !f.path("half").exists());
            }
        }
        // Without a name to drop, only a keyboard in the side bar moves.
        f.ide.sidebar.set_open(false);
        f.ide.effects.clear();
        f.run("workbench.action.toggleSidebarVisibility");
        assert!(f.ide.sidebar.is_open());
        assert!(f.ide.effects.is_empty());
        f.run("workbench.action.toggleSidebarVisibility");
        assert_eq!(f.ide.effects, [Effect::LeaveSide]);
    }

    #[test]
    fn without_a_folder_a_view_of_the_side_bar_takes_the_keyboard_from_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        for side in [Side::Search, Side::Explorer] {
            ide.effects.clear();
            ide.press_side(side);
            assert_eq!(ide.effects, [Effect::Blur]);
        }
    }

    #[test]
    fn what_the_explorer_does_brings_its_view_back() {
        let mut f = Fixture::new(&["a.txt"]);
        for id in ["workbench.view.explorer", "explorer.newFile", "renameFile"] {
            f.ide.files.select("a.txt");
            f.ide.show_side(Side::Search);
            f.run(id);
            assert_eq!(f.ide.side, Side::Explorer, "{id}");
        }
        f.ide.effects.clear();
        // Unlike the button, the command never closes it.
        f.run("workbench.view.explorer");
        assert!(f.ide.sidebar.is_open());
        assert_eq!(f.ide.effects, [Effect::Focus("explorer/tree")]);
    }

    #[test]
    fn the_place_is_what_has_the_keyboard() {
        let mut f = Fixture::new(&["a.txt"]);
        for (key, place) in [
            (terminal_view::VIEW, Place::Terminal),
            ("editor/code", Place::Editor),
            ("explorer/tree", Place::Explorer),
            ("find/bar", Place::Find),
            ("find/replace", Place::Find),
            ("search/query", Place::Elsewhere),
        ] {
            assert_eq!(f.ide.place(|k| k == key), place, "{key}");
        }
        f.ide.files.select("a.txt");
        f.run("renameFile");
        assert_eq!(f.ide.place(|k| k == "explorer/tree"), Place::Elsewhere);
        assert_eq!(f.ide.place(|k| k == "editor/code"), Place::Editor);
    }

    const SAVE: &str = "workbench.action.files.save";
    const CLOSE_WINDOW: &str = "workbench.action.closeWindow";

    /// Writes `text` into this file of the settings folder in the editor, and saves it.
    fn save_own(f: &mut Fixture, file: &str, text: &str) {
        let path = f.dir.path().join("cfg").join(file);
        if !path.exists() {
            fs::write(&path, "").unwrap();
        }
        f.ide.open_file(&path);
        let i = f.ide.active.unwrap();
        f.ide.docs[i].text.replace_text(text);
        f.run(SAVE);
        assert!(!f.ide.docs[i].dirty());
    }

    #[test]
    fn saving_the_key_file_counts_at_once() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/keybindings.json");
        f.run("workbench.action.openGlobalKeybindingsFile");
        assert_eq!(fs::read_to_string(&path).unwrap(), "[]\n");
        assert_eq!(front(&f.ide).as_deref(), Some("keybindings.json"));
        assert_eq!(f.ide.effects, [Effect::Focus(EDITOR)]);
        let good = r#"[{"key": "ctrl+s", "command": "workbench.action.closeWindow"}]"#;
        save_own(&mut f, "keybindings.json", good);
        assert_eq!(f.ide.commands.keys_for(CLOSE_WINDOW), Some("ctrl+s"));
        assert_eq!(f.ide.commands.keys_for(SAVE), None);
        assert!(f.ide.notice.is_none());
        // A second time it is opened as it is, and a new start reads it.
        f.run("workbench.action.openGlobalKeybindingsFile");
        assert_eq!(fs::read_to_string(&path).unwrap(), good);
        assert_eq!(start(&f, None).commands.keys_for(SAVE), None);
        // One that is no settings file changes nothing.
        f.open("a.txt");
        f.run(SAVE);
        assert_eq!(f.ide.commands.keys_for(SAVE), None);
        // Also under the name it gets.
        fs::write(f.path("other.json"), "[]").unwrap();
        f.open("other.json");
        let i = (f.names().iter()).position(|n| n == "keybindings.json");
        f.ide.remove_tab(i.unwrap());
        let doc = f.ide.active_doc().unwrap().path.clone();
        f.ide.save_as(&doc, &path, Then::Stay);
        assert_eq!(f.ide.commands.keys_for(SAVE), Some("mod+s"));
    }

    #[test]
    fn bad_keys_are_said_and_stay_in_the_file() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/keybindings.json");
        let text = r#"[{"key": "a", "command": "x"}, 5, {"key": "f9"}, {"key": "f9", "command": "openide.agent.allow"},
            {"key": "f9", "command": "workbench.action.files.save"}]"#;
        fs::write(&path, text).unwrap();
        for arg in [None, Some(f.path("a.txt"))] {
            let mut ide = start(&f, arg.as_deref());
            let notice = ide.key_problems.clone().unwrap();
            assert!(
                notice.contains("4") && notice.contains("Entry 1"),
                "{notice}"
            );
            assert_eq!(notice.lines().count(), 5, "{notice}");
            assert_eq!(ide.commands.keys_for(SAVE), Some("f9"));
            ide.shut_down();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        // They take the place of the ones before, and leave the notice alone.
        for _ in 0..2 {
            save_own(&mut f, "keybindings.json", text);
            f.ide.notice = Some("Could not save x: no.".into());
            f.ide.load_keys();
            assert_eq!(f.ide.key_problems.as_ref().unwrap().lines().count(), 5);
            assert_eq!(f.ide.notice.as_deref(), Some("Could not save x: no."));
        }
        save_own(&mut f, "keybindings.json", "[]");
        assert_eq!(f.ide.key_problems, None);
        fs::write(&path, format!("[]{}", " ".repeat(1024 * 1024))).unwrap();
        f.ide.load_keys();
        assert!(f.ide.key_problems.as_ref().unwrap().contains("1 MB"));
        f.run("openide.keys.dismissProblems");
        assert_eq!(f.ide.key_problems, None);
    }

    #[test]
    fn a_broken_key_file_keeps_the_defaults() {
        let mut f = Fixture::new(&[]);
        let good = r#"[{"key": "ctrl+s", "command": "workbench.action.closeWindow"}]"#;
        save_own(&mut f, "keybindings.json", good);
        save_own(&mut f, "keybindings.json", "[\n{\"key\": ]");
        assert!(f.ide.key_problems.as_ref().unwrap().contains("Line 2"));
        assert_eq!(f.ide.commands.keys_for(SAVE), Some("mod+s"));
        assert_eq!(f.ide.commands.keys_for(CLOSE_WINDOW), Some("mod+shift+w"));
        let path = f.dir.path().join("cfg/keybindings.json");
        assert_eq!(fs::read_to_string(&path).unwrap(), "[\n{\"key\": ]");
        // No text at all, and no file.
        fs::write(&path, b"\xff\xfe[]").unwrap();
        f.ide.load_keys();
        assert!(
            f.ide
                .key_problems
                .take()
                .unwrap()
                .contains("keybindings.json")
        );
        fs::remove_file(&path).unwrap();
        f.ide.load_keys();
        assert_eq!(f.ide.key_problems, None);
        fs::create_dir(&path).unwrap();
        f.ide.load_keys();
        assert!(f.ide.key_problems.is_some());
    }

    #[test]
    fn a_broken_settings_file_saved_here_is_not_written_over() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = f.dir.path().join("cfg/config.json");
        let read = || fs::read_to_string(&path).unwrap();
        f.run("workbench.action.openSettingsJson");
        assert_eq!(front(&f.ide).as_deref(), Some("config.json"));
        let broken = r#"{"dark": tru"#;
        save_own(&mut f, "config.json", broken);
        assert!(f.ide.cfg_error.is_some() && f.ide.notice == f.ide.cfg_error);
        assert!(!f.ide.save_cfg());
        f.ide.remember_tabs();
        f.ide.open_folder(f.path(""));
        assert_eq!(read(), broken);

        let good = r#"{"dark": true, "editor": {"word_wrap": true}, "open_files": ["x"]}"#;
        save_own(&mut f, "config.json", good);
        assert_eq!((&f.ide.cfg_error, &f.ide.notice), (&None, &None));
        assert_eq!(f.ide.cfg.dark, Some(true));
        assert!(f.ide.cfg.editor.word_wrap && f.ide.cfg.open_files.is_empty());
        assert_eq!(read(), good);
        assert!(f.ide.save_cfg());
        // And one that was broken from the start.
        fs::write(&path, broken).unwrap();
        let mut f = Fixture {
            ide: start(&f, None),
            ..f
        };
        assert!(f.ide.cfg_error.is_some());
        save_own(&mut f, "config.json", good);
        assert!(f.ide.cfg_error.is_none() && f.ide.cfg.dark == Some(true));
    }

    /// What the chat would send to the active provider: the key, or why nothing goes.
    fn sent(f: &Fixture) -> Result<Option<String>, String> {
        let active = f.ide.cfg.active.as_ref().unwrap();
        let p = f.ide.cfg.provider(&active.provider).unwrap();
        crate::keys::to_send(p)
    }

    /// A settings file with one provider of this name and server.
    fn one(name: &str, url: &str) -> String {
        serde_json::json!({
            "providers": [{"name": name, "base_url": url}],
            "active": {"provider": name, "model": "m"},
        })
        .to_string()
    }

    #[test]
    fn another_server_in_the_saved_settings_ends_what_was_allowed() {
        let mut f = Fixture::new(&[]);
        let name = "Moved by hand";
        save_own(&mut f, "config.json", &one(name, "https://a.example/v1"));
        crate::keys::set_key(&f.ide.cfg.providers[0], "s3cret").unwrap();
        let secret = Ok(Some("s3cret".to_owned()));
        f.ide.agent.forget_allows = false;
        save_own(&mut f, "config.json", &one(name, "https://a.example/v2"));
        assert!(!f.ide.agent.forget_allows && f.ide.notice.is_none());
        assert_eq!(sent(&f), secret);
        // Another server, slips and an empty one. The key stays, for its own server only.
        for other in [
            "https://b.example/v1",
            "https://a.exmaple/v1",
            "a.example",
            "https://",
            "",
        ] {
            f.ide.agent.forget_allows = false;
            save_own(&mut f, "config.json", &one(name, other));
            assert!(f.ide.agent.forget_allows);
            let why = sent(&f).unwrap_err();
            let want = "Nothing sent. Moved by hand's server changed. Confirm it in Settings to use the saved key.";
            assert_eq!(why, want);
            let of = crate::keys::key_server(name).unwrap();
            assert_eq!(of.as_deref(), Some("https://a.example"), "{other}");
            // The same after a restart.
            f.ide = start(&f, None);
            assert!(sent(&f).is_err());
            save_own(&mut f, "config.json", &one(name, "https://a.example/v1"));
            assert_eq!(sent(&f), secret);
        }
        assert!(
            !fs::read_to_string(&f.ide.cfg_path)
                .unwrap()
                .contains("s3cret")
        );
        assert!(f.ide.notice.is_none());
    }

    #[test]
    fn a_provider_removed_and_added_again_by_hand_does_not_get_the_key() {
        let mut f = Fixture::new(&[]);
        save_own(&mut f, "config.json", &one("again", "https://a.example"));
        crate::keys::set_key(&f.ide.cfg.providers[0], "s3cret").unwrap();
        for between in ["{}".to_owned(), one("renamed", "https://b.example")] {
            save_own(&mut f, "config.json", &between);
            save_own(&mut f, "config.json", &one("again", "https://b.example"));
            assert!(sent(&f).is_err());
            // A field of ours in the file changes nothing.
            let forged = one("again", "https://b.example").replace(
                "\"base_url\"",
                "\"key_server\": \"https://b.example\", \"base_url\"",
            );
            save_own(&mut f, "config.json", &forged);
            assert!(sent(&f).is_err());
        }
        save_own(&mut f, "config.json", &one("again", "https://a.example"));
        assert_eq!(sent(&f), Ok(Some("s3cret".to_owned())));
    }

    #[test]
    fn a_settings_file_read_again_keeps_what_the_notice_says() {
        let mut f = Fixture::new(&[]);
        let path = f.ide.cfg_path.clone();
        let other = "Could not save x: no.";
        f.ide.notice = Some(other.into());
        for _ in 0..2 {
            fs::write(&path, "{").unwrap();
            f.ide.load_cfg();
            let why = f.ide.cfg_error.clone().unwrap();
            assert_eq!(f.ide.notice, Some(format!("{other}\n{why}")));
        }
        fs::write(&path, "{}").unwrap();
        f.ide.load_cfg();
        assert_eq!(f.ide.notice.as_deref(), Some(other));
    }

    #[test]
    fn a_users_key_does_nothing_over_a_question_or_the_settings() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        let bound = r#"[{"key": "f9", "command": "workbench.action.files.revert"}]"#;
        fs::write(f.ide.keys_path(), bound).unwrap();
        f.ide.load_keys();
        let press = |f: &mut Fixture| {
            let ev = KeyEvent {
                key: rune::Key::Function(9),
                mods: rune::Mods::NONE,
            };
            on_key(&mut f.ide, &ev, &mut Tx::default())
        };
        f.ide.close_tab(0);
        assert!(f.asks() && !press(&mut f));
        f.answer("openide.confirm.cancel");
        f.run("workbench.action.openSettings");
        assert!(!press(&mut f) && f.ide.docs[0].dirty());
        f.run("openide.settings.close");
        assert!(press(&mut f) && !f.ide.docs[0].dirty());
    }

    #[test]
    fn leaving_a_half_typed_address_changes_nothing() {
        let mut f = Fixture::new(&[]);
        let text = r#"{"providers": [{"name": "half typed", "base_url": "https://a.example/v1"}], "editor": {"auto_save": "on_focus_change"}}"#;
        save_own(&mut f, "config.json", text);
        crate::keys::set_key(&f.ide.cfg.providers[0], "secret").unwrap();
        let i = f.ide.active.unwrap();
        f.ide.docs[i]
            .text
            .replace_text(text.replace("https://a.example/v1", ""));
        f.ide.docs[i].edited = Some(Instant::now());
        on_focus(&mut f.ide, false, &mut Tx::default());
        std::thread::sleep(std::time::Duration::from_millis(100));
        let p = f.ide.cfg.providers[0].clone();
        assert!(crate::keys::tests::get_key(&p).is_some());
        assert_eq!(p.base_url, "https://a.example/v1");
        assert!(f.ide.docs[i].dirty());
        assert_eq!(fs::read_to_string(&f.ide.cfg_path).unwrap(), text);
    }

    /// Through the window, with the keyboard in each of its parts.
    #[test]
    fn no_key_answers_the_agent_and_the_terminal_keeps_its_own() {
        let mut f = Fixture::new(&["a.txt"]);
        let bound = |key: &str, id: &str| format!(r#"{{"key": "{key}", "command": "{id}"}}"#);
        let all = [
            bound("f9", "openide.agent.allow"),
            bound("f7", "openide.agent.allowSession"),
            bound("ctrl+c", "workbench.action.gotoLine"),
        ];
        save_own(&mut f, "keybindings.json", &format!("[{}]", all.join(",")));
        f.ide.commands.force_user_key("f9", "openide.agent.allow");
        f.ide
            .commands
            .force_user_key("f7", "openide.agent.allowSession");
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let (dir, wake) = (f.path(""), f.ide.wake_handle());
        let shell = Terminal::spawn_program(program.as_ref(), &[], &dir, 80, 24, wake);
        f.ide.add_terminal(shell.unwrap());
        let mut rt = crate::testing::window(f.ide);
        let ctrl = rune::Mods::CTRL | rune::Mods::CMD;
        for from in [EDITOR, "explorer/tree", "agent/input", terminal_view::VIEW] {
            rt.update(|_, tx| tx.focus(from, false));
            rt.frame(0.1);
            let in_terminal = crate::testing::place(&mut rt) == Place::Terminal;
            assert_eq!(in_terminal, from == terminal_view::VIEW);
            let press = |rt: &mut rune::Runtime<Ide>, key, mods| {
                let hit = std::cell::Cell::new(true);
                rt.update(|s, tx| hit.set(on_key(s, &KeyEvent { key, mods }, tx)));
                hit.get()
            };
            for n in [7, 9] {
                assert!(!press(&mut rt, rune::Key::Function(n), rune::Mods::NONE));
            }
            let taken = press(&mut rt, rune::Key::Command('c'), ctrl);
            assert_eq!(taken, !in_terminal);
            assert_eq!(matches!(rt.state.overlay, Overlay::None), in_terminal);
            rt.state.overlay = Overlay::None;
        }
    }
    #[test]
    fn a_closed_tab_comes_back() {
        const REOPEN: &str = "workbench.action.reopenClosedEditor";
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            f.open(name);
        }
        f.ide.new_untitled();
        f.run("workbench.action.closeAllEditors");
        // The first tab was closed last. One that is gone is passed over, and one that is open.
        fs::remove_file(f.path("b.txt")).unwrap();
        f.run(REOPEN);
        assert_eq!(f.names(), ["a.txt"]);
        f.run(REOPEN);
        assert_eq!(f.names(), ["a.txt", "c.txt"]);
        f.run(REOPEN);
        assert_eq!(f.names().len(), 2);
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn closing_the_folder_keeps_the_tabs() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.cfg.last_folder = f.ide.folder.clone();
        f.open("a.txt");
        f.edit();
        f.run("workbench.action.closeFolder");
        assert!(f.ide.folder.is_none() && f.ide.watch.is_none());
        assert!(f.ide.files.is_empty() && f.ide.file_list.paths().is_empty());
        assert!(f.ide.docs[0].dirty());
        // The next start asks for one, and saving goes on as before.
        let saved = Config::load(&f.ide.cfg_path).unwrap();
        assert_eq!((saved.last_folder, saved.open_files.len()), (None, 0));
        f.run(SAVE);
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "new text\n");
        let mut rt = crate::testing::window(f.ide);
        rt.frame(0.3);
        rt.update(|s, _| s.open_folder(f.dir.path().join("work")));
        rt.frame(0.3);
        assert!(rt.find("a.txt").is_some());
    }

    #[test]
    fn paths_are_copied_and_the_text_size_changes() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        f.open("a.txt");
        let path = f.ide.docs[0].path.clone();
        let copied = |p: &Path| Effect::Copy(p.to_string_lossy().into_owned());
        f.run("workbench.action.files.copyPathOfActiveFile");
        f.run("workbench.action.files.revealActiveFileInWindows");
        assert_eq!(f.ide.effects, [copied(&path), Effect::Reveal(path.clone())]);
        f.ide.effects.clear();
        f.ide.load_folder("dir");
        f.ide.files.select("dir/b.txt");
        f.run("copyFilePath");
        let below = path.with_file_name("dir").join("b.txt");
        assert_eq!(f.ide.effects, [copied(&below)]);
        // An untitled document has no path to tell.
        f.ide.new_untitled();
        f.ide.effects.clear();
        f.run("workbench.action.files.copyPathOfActiveFile");
        f.run("workbench.action.files.revealActiveFileInWindows");
        assert_eq!(f.ide.effects, []);

        let size = f.ide.cfg.editor.font_size;
        f.run("editor.action.fontZoomIn");
        assert_eq!(f.ide.cfg.editor.font_size, size + 1.0);
        for _ in 0..100 {
            f.run("editor.action.fontZoomOut");
        }
        assert_eq!(f.ide.cfg.editor.font_size, 8.0);
        f.run("editor.action.fontZoomReset");
        assert_eq!(f.ide.cfg.editor.font_size, size);
    }

    /// Each tab, with a `?` if the next file may take it.
    fn marked(ide: &Ide) -> Vec<String> {
        let mark = |d: &Doc| name(&d.path) + if d.is_preview() { "?" } else { "" };
        ide.docs.iter().map(mark).collect()
    }

    fn look(f: &mut Fixture, file: &str) {
        assert!(f.ide.preview_for_user(&f.path(file)), "{file}");
    }

    #[test]
    fn one_click_opens_a_preview_and_the_next_replaces_it() {
        use crate::testing::{click, live_window};
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        f.open("d.txt");
        let mut rt = live_window(f.ide);
        click(&mut rt, "a.txt");
        assert_eq!(marked(&rt.state), ["d.txt", "a.txt?"]);
        rt.update(|s, _| s.new_untitled());
        click(&mut rt, "b.txt");
        assert_eq!(marked(&rt.state), ["d.txt", "b.txt?", "Untitled-1"]);
        assert_eq!(rt.state.active, Some(1));
        // Nobody closed it: only what the user closed is opened again.
        rt.update(|s, tx| run_command(s, "workbench.action.reopenClosedEditor", tx));
        let all = ["d.txt", "b.txt?", "Untitled-1"];
        assert_eq!(marked(&rt.state), all);
        // A file that cannot be opened takes nothing's place.
        fs::write(f.dir.path().join("work/c.txt"), b"\0").unwrap();
        click(&mut rt, "c.txt");
        assert_eq!(marked(&rt.state), all);
        assert!(rt.state.notice.is_some());
    }

    #[test]
    fn the_explorer_keeps_the_keyboard_after_one_click() {
        use crate::testing::{click, live_window, place};
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        look(&mut f, "a.txt");
        let mut rt = live_window(f.ide);
        assert_eq!(place(&mut rt), Place::Editor);
        // The document with the caret goes, and the next takes its place.
        click(&mut rt, "b.txt");
        assert_eq!(marked(&rt.state), ["b.txt?"]);
        assert_eq!(place(&mut rt), Place::Explorer);
    }

    #[test]
    fn an_open_file_comes_forward_and_replaces_nothing() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        look(&mut f, "b.txt");
        look(&mut f, "a.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        assert_eq!(f.ide.active, Some(0));
        look(&mut f, "b.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        // Nor does going to its tab keep it.
        f.ide.go_to_tab(0);
        f.ide.go_to_tab(1);
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        // Opened to work in it, it stays.
        f.ide.open_for_user(&f.path("b.txt"));
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt"]);
    }

    #[test]
    fn typing_keeps_the_tab() {
        use crate::testing::live_window;
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        look(&mut f, "a.txt");
        let mut rt = live_window(f.ide);
        assert_eq!(marked(&rt.state), ["a.txt?"]);
        rt.key(KeyEvent {
            key: Key::Text("x".into()),
            mods: rune::Mods::NONE,
        });
        rt.frame(0.1);
        assert!(rt.state.docs[0].dirty());
        assert_eq!(marked(&rt.state), ["a.txt"]);
        // Also once the text is as before.
        rt.update(|s, _| {
            let doc = &mut s.docs[0];
            doc.text = rune::TextEdit::new(doc.saved.clone());
            doc.edited = None;
        });
        assert_eq!(marked(&rt.state), ["a.txt"]);
    }

    #[test]
    fn a_double_click_keeps_the_tab() {
        use crate::testing::{click, live_window, place};
        let files = ["a.txt", "b.txt", "c.txt", "d.txt"];
        let f = Fixture::new(&files);
        let mut rt = live_window(f.ide);
        click(&mut rt, "a.txt");
        assert_eq!(marked(&rt.state), ["a.txt?"]);
        click(&mut rt, "a.txt");
        assert_eq!(marked(&rt.state), ["a.txt"]);
        assert_eq!(place(&mut rt), Place::Editor);
        // Enter does too.
        click(&mut rt, "b.txt");
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: rune::Mods::NONE,
        });
        rt.frame(1.0);
        assert_eq!(marked(&rt.state), ["a.txt", "b.txt"]);
        // On the tab.
        click(&mut rt, "c.txt");
        rt.frame(1.0);
        click(&mut rt, "t-c.txt");
        assert_eq!(marked(&rt.state), ["a.txt", "b.txt", "c.txt?"]);
        click(&mut rt, "t-c.txt");
        assert_eq!(marked(&rt.state), ["a.txt", "b.txt", "c.txt"]);
    }

    #[test]
    fn the_command_and_a_drag_keep_the_tab() {
        use crate::testing::live_window;
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        look(&mut f, "a.txt");
        let mut rt = live_window(f.ide);
        let mods = rune::Mods {
            ctrl: true,
            cmd: true,
            ..rune::Mods::NONE
        };
        rt.key(KeyEvent {
            key: Key::Command('k'),
            mods,
        });
        rt.frame(0.1);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: rune::Mods::NONE,
        });
        rt.frame(0.1);
        assert_eq!(marked(&rt.state), ["a.txt"]);
        assert!(!rt.state.docs[0].dirty());
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        look(&mut f, "b.txt");
        f.ide.move_tab(0, 0, 1);
        assert_eq!(marked(&f.ide), ["b.txt?", "a.txt"]);
        f.ide.move_tab(0, 0, 1);
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt"]);
    }

    #[test]
    fn a_dirty_preview_is_never_replaced() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        look(&mut f, "a.txt");
        f.edit();
        look(&mut f, "b.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        assert_eq!(f.ide.docs[0].text.text, "new text\n");
        // Edited, though the text is the same again.
        f.ide.docs[1].edited = Some(Instant::now());
        look(&mut f, "c.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt", "c.txt?"]);
    }

    #[test]
    fn a_preview_edited_by_an_agent_is_never_replaced() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        look(&mut f, "a.txt");
        // Another text in the editor, of which nothing told but the text itself.
        let text = "by an agent\n".to_owned();
        f.ide.docs[0].text.replace_text_recorded(text.clone());
        look(&mut f, "b.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        assert_eq!(f.ide.docs[0].text.text, text);
        // What it writes to the disk is lost with no tab.
        fs::write(f.path("b.txt"), &text).unwrap();
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.docs[1].text.text, text);
        look(&mut f, "c.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "c.txt?"]);
        assert_eq!(fs::read_to_string(f.path("b.txt")).unwrap(), text);
    }

    #[test]
    fn a_preview_that_holds_the_only_copy_is_kept() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        look(&mut f, "a.txt");
        fs::remove_file(f.path("a.txt")).unwrap();
        f.ide.reload_clean_docs();
        look(&mut f, "b.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt?"]);
        assert_eq!(f.ide.docs[0].text.text, "text\n");
        // One that can no longer be read as a text.
        fs::write(f.path("b.txt"), b"\0\0\0").unwrap();
        f.ide.reload_clean_docs();
        look(&mut f, "c.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt", "c.txt?"]);
        assert_eq!(f.ide.docs[1].text.text, "text\n");
    }

    #[test]
    fn a_replaced_preview_is_not_a_closed_tab() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        f.open("c.txt");
        f.run("workbench.action.closeActiveEditor");
        for file in ["a.txt", "b.txt", "d.txt"] {
            look(&mut f, file);
        }
        f.run("workbench.action.reopenClosedEditor");
        assert_eq!(marked(&f.ide), ["d.txt?", "c.txt"]);
    }

    #[test]
    fn saving_keeps_the_tab() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        look(&mut f, "a.txt");
        f.run(SAVE); // with nothing to save
        assert_eq!(marked(&f.ide), ["a.txt"]);
        look(&mut f, "b.txt");
        f.edit();
        f.run(SAVE);
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt"]);
        look(&mut f, "c.txt");
        f.run("workbench.action.files.saveAs");
        // From the question on.
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt", "c.txt"]);
        let (from, to) = (f.ide.docs[2].path.clone(), f.path("new.txt"));
        f.ide.docs[2].preview = true;
        f.ide.save_as(&from, &to, Then::Stay);
        assert_eq!(marked(&f.ide), ["a.txt", "b.txt", "new.txt"]);
    }

    #[test]
    fn search_hits_open_previews_and_quick_open_does_not() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        f.ide.search.query = rune::TextEdit::new("text");
        f.run("openide.search.run");
        poll_until(&mut f.ide, |s| !s.search.running());
        f.ide.open_hit("a.txt:0:0");
        f.ide.open_hit("b.txt:0:0");
        assert_eq!(marked(&f.ide), ["b.txt?"]);
        let quick = |f: &mut Fixture, file: &str| {
            f.ide.overlay = Overlay::QuickOpen(Default::default());
            crate::quick_open::choose(&mut f.ide, file);
        };
        quick(&mut f, "c.txt");
        assert_eq!(marked(&f.ide), ["b.txt?", "c.txt"]);
        let json = r#"{"workbench.editor.enablePreviewFromQuickOpen": true}"#;
        fs::write(&f.ide.cfg_path, json).unwrap();
        f.ide.load_cfg();
        quick(&mut f, "a.txt");
        assert_eq!(marked(&f.ide), ["a.txt?", "c.txt"]);
    }

    #[test]
    fn restored_tabs_are_kept() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        look(&mut f, "b.txt");
        f.ide.shut_down();
        assert_eq!(marked(&start(&f, None)), ["a.txt", "b.txt"]);
        // So is what the command line names.
        let ide = start(&f, Some(&f.path("b.txt")));
        assert_eq!(marked(&ide), ["b.txt"]);
    }

    #[test]
    fn the_setting_turns_previews_off() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        look(&mut f, "a.txt");
        f.ide.open_settings_file();
        let set = |f: &mut Fixture, json: &str| {
            let i = f.ide.active.unwrap();
            f.ide.docs[i].replace_recorded(json.to_owned(), 0);
            f.run(SAVE);
            assert_eq!(f.ide.notice, None, "{json}");
        };
        // What is no switch counts as the default, and does not make the file unreadable.
        for odd in ["true", "null", "3", "\"off\""] {
            set(
                &mut f,
                &format!(r#"{{"workbench.editor.enablePreview": {odd}}}"#),
            );
            assert_eq!(marked(&f.ide), ["a.txt?", "config.json"], "{odd}");
        }
        assert!(f.ide.save_cfg());
        let kept = fs::read_to_string(&f.ide.cfg_path).unwrap();
        assert!(kept.contains(r#""workbench.editor.enablePreview": "off""#));
        f.ide.reload_clean_docs();
        set(&mut f, r#"{"workbench.editor.enablePreview": false}"#);
        assert_eq!(marked(&f.ide), ["a.txt", "config.json"]);
        look(&mut f, "b.txt");
        look(&mut f, "c.txt");
        assert_eq!(marked(&f.ide), ["a.txt", "config.json", "b.txt", "c.txt"]);
    }

    /// Drags what has this key by this much, and lets go.
    fn pull(rt: &mut rune::Runtime<Ide>, key: &str, dx: f32, dy: f32) {
        let (x, y) = rt.find(key).unwrap();
        rt.pointer_down(x, y);
        for i in 1..=10 {
            let part = i as f32 / 10.0;
            rt.pointer_move(x + dx * part, y + dy * part);
            rt.frame(0.05);
        }
        rt.pointer_up(x + dx, y + dy);
        rt.frame(0.5);
    }

    fn rect(rt: &rune::Runtime<Ide>, key: &str) -> [f32; 4] {
        let all = rt.elements();
        all.iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap()
            .rect
    }

    #[test]
    fn the_panel_opens_and_closes_by_its_edge() {
        use crate::testing::{live_window, place};
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let mut rt = live_window(f.ide);
        // A little is not meant.
        pull(&mut rt, "panel/resize", 0.0, -40.0);
        assert!(!rt.state.panel_open && rt.state.terminals.is_empty());
        for closed_by in [160.0, 400.0] {
            pull(&mut rt, "panel/resize", 0.0, -200.0);
            assert!(rt.state.panel_open && rt.state.terminals.len() == 1);
            assert_eq!(place(&mut rt), Place::Editor);
            let [_, y, _, h] = rect(&rt, "terminal/panel");
            assert!((h + GAP - 200.0).abs() < 1.0, "{h}");
            // The gap is the grip, and there is one below too.
            let [_, top, _, height] = rect(&rt, "editor/pane");
            assert!((top + height + GAP - y).abs() < 1.0);
            // Below its least height it stays at that until half of it.
            pull(&mut rt, "panel/resize", 0.0, 130.0);
            let low = rect(&rt, "terminal/panel")[3];
            assert!((low + GAP - MIN_PANEL).abs() < 1.0, "{low}");
            pull(&mut rt, "panel/resize", 0.0, -100.0);
            pull(&mut rt, "panel/resize", 0.0, closed_by);
            assert!(!rt.state.panel_open && rt.state.terminals.len() == 1);
            assert_eq!(place(&mut rt), Place::Editor);
        }
        // With the keyboard in the panel it goes where the command puts it.
        rt.update(|s, tx| run_command(s, "workbench.action.togglePanel", tx));
        assert_eq!(place(&mut rt), Place::Terminal);
        pull(&mut rt, "panel/resize", 0.0, 400.0);
        assert!(!rt.state.panel_open);
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn the_side_panes_open_and_close_by_their_edges() {
        use crate::testing::{live_window, place};
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let mut rt = live_window(f.ide);
        for (open, closed, way) in [
            ("sidebar-grip", "side/pull", 1.0),
            ("inspector-grip", "agent/pull", -1.0),
        ] {
            let pane = move |s: &Ide| if way > 0.0 { s.sidebar } else { s.right };
            pull(&mut rt, open, -350.0 * way, 0.0);
            assert!(!pane(&rt.state).is_open(), "{open}");
            assert_eq!(place(&mut rt), Place::Editor);
            pull(&mut rt, closed, 40.0 * way, 0.0);
            assert!(!pane(&rt.state).is_open() && !rt.state.pulling);
            pull(&mut rt, closed, 300.0 * way, 0.0);
            assert!(pane(&rt.state).is_open() && !rt.state.pulling);
            assert_eq!(pane(&rt.state).width(), 300.0);
            assert!(rt.find(closed).is_none());
            assert_eq!(place(&mut rt), Place::Editor);
        }
        // What the question about a command goes by.
        let panel = rect(&rt, "agent/panel")[2];
        assert_eq!(panel, rt.state.right.width() - 2.0 * GAP);
    }

    #[test]
    fn the_smallest_window_keeps_its_strip_of_the_editor() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let env = rune::Env::new(true, 1.0);
        let mut rt = rune::Runtime::new(f.ide, view, (640.0, 400.0), env);
        rt.frame(0.0);
        rt.frame(0.5);
        assert_eq!(rect(&rt, "editor/pane")[2], 12.0);
    }
}
