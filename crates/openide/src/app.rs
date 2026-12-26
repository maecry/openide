//! The app's state, the window around the panes, and how commands reach both.

use std::io;
use std::path::{Path, PathBuf};

use openide_agent::config::Config;
use openide_agent::workspace::Workspace;
use rune::{CloseResponse, Cx, El, FileDialogOptions, KeyEvent, Tx, col, row, text};
use rune_kit::shell::{PaneState, SplitView, TabDragState};
use rune_kit::{Button, ButtonVariant, ControlSize, Dialog, IconButton, IconButtonVariant, Kit};
use rune_theme_opencode::icons;

use crate::commands::Commands;
use crate::doc::{Doc, Opened};
use crate::{editor, explorer};

pub struct Ide {
    cfg_path: PathBuf,
    pub cfg: Config,
    pub commands: Commands,
    pub folder: Option<PathBuf>,
    pub files: explorer::Files,
    pub docs: Vec<Doc>,
    pub active: Option<usize>,
    /// The document a tab command or an open question is about, if not the active one.
    pub target: Option<PathBuf>,
    /// One message above the editor: a file that cannot be edited, or an error.
    pub notice: Option<String>,
    pub overlay: Overlay,
    /// What commands asked of the window, until `run_effects`.
    pub effects: Vec<Effect>,
    pub sidebar: PaneState,
    pub right: PaneState,
    pub tab_drag: TabDragState,
}

pub enum Overlay {
    None,
    Confirm(Confirm),
}

/// A question. Each button runs a command; Escape runs `openide.confirm.cancel`.
pub struct Confirm {
    pub message: String,
    pub buttons: Vec<(&'static str, &'static str /* command id */)>,
}

/// Things only a `Tx` can do, so that commands need nothing but the state.
#[derive(Debug, PartialEq)]
pub enum Effect {
    PickFolder,
    CloseWindow,
    /// Give the keyboard to the element with this key.
    Focus(&'static str),
}

impl Ide {
    pub fn new(cfg_path: PathBuf) -> Ide {
        Ide {
            cfg: Config::load(&cfg_path),
            cfg_path,
            commands: Commands::default_set(),
            folder: None,
            files: explorer::Files::new(),
            docs: Vec::new(),
            active: None,
            target: None,
            notice: None,
            overlay: Overlay::None,
            effects: Vec::new(),
            sidebar: PaneState::new(260.0).range(180.0, 480.0),
            right: PaneState::new(320.0).range(240.0, 560.0),
            tab_drag: TabDragState::new(),
        }
    }

    /// Opens what the command line names (a folder, or a file and its folder), else the last folder.
    pub fn open_start(&mut self, arg: Option<&Path>) {
        match arg {
            Some(path) if path.is_dir() => self.open_folder(path.to_owned()),
            Some(path) => match canonical_file(path) {
                Ok(path) => {
                    if let Some(parent) = path.parent() {
                        self.open_folder(parent.to_owned());
                    }
                    self.open_file(&path);
                    // No `Tx` yet for an effect; a field that starts focused takes the keyboard.
                    if let Some(i) = self.active {
                        self.docs[i].text.focused = true;
                    }
                }
                Err(e) => self.notice = Some(format!("Could not open {}: {e}", path.display())),
            },
            None => {
                // A last folder that is gone is no error: the empty window asks for one.
                if let Some(last) = self.cfg.last_folder.clone().filter(|p| p.is_dir()) {
                    self.open_folder(last);
                }
            }
        }
    }

    /// Open documents stay open: they may hold unsaved text.
    pub fn open_folder(&mut self, path: PathBuf) {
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
        self.files = files;
        self.folder = Some(root.clone());
        self.cfg.last_folder = Some(root);
        self.notice = None;
        self.save_cfg();
    }

    /// Writes `cfg`; on failure `notice` says why.
    pub fn save_cfg(&mut self) {
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            self.notice = Some(format!("Could not save the settings: {e}"));
        }
    }

    /// Shows the file's tab, opening it first if need be. Leaves the keyboard where it is; a caller
    /// acting for the user pushes `Effect::Focus`.
    pub fn open_file(&mut self, path: &Path) {
        // If this fails, so does opening, which says why.
        let path = canonical_file(path).unwrap_or_else(|_| path.to_owned());
        if let Some(i) = self.docs.iter().position(|d| d.path == path) {
            return self.show_tab(i);
        }
        let problem = match Doc::open(&path) {
            Ok(Opened::Doc(doc)) => {
                self.docs.push(doc);
                return self.show_tab(self.docs.len() - 1);
            }
            Ok(Opened::TooLarge) => "it is larger than 5 MB".to_owned(),
            Ok(Opened::Binary) => "it is a binary file".to_owned(),
            Ok(Opened::NotUtf8) => "it is not UTF-8 text".to_owned(),
            Err(e) => e.to_string(),
        };
        self.notice = Some(format!("Can't edit {}: {problem}", name(&path)));
    }

    pub fn show_tab(&mut self, i: usize) {
        self.active = Some(i);
        self.notice = None;
    }

    pub fn move_tab(&mut self, from: usize, to: usize) {
        let active = self.active_doc().map(|d| d.path.clone());
        let doc = self.docs.remove(from);
        self.docs.insert(to, doc);
        self.active = active.and_then(|p| self.docs.iter().position(|d| d.path == p));
    }

    pub fn active_doc(&self) -> Option<&Doc> {
        self.docs.get(self.active?)
    }

    /// A tab's id: the path from the open folder, or the whole path of a file outside it.
    pub fn tab_id(&self, path: &Path) -> String {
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

    /// Saves, or asks first if the file changed on disk since it was read.
    pub fn save_active(&mut self) {
        let Some(i) = self.active else { return };
        let doc = &self.docs[i];
        if doc.changed_on_disk() {
            self.target = Some(doc.path.clone());
            self.overlay = Overlay::Confirm(Confirm {
                message: format!("{} changed on disk since you opened it.", name(&doc.path)),
                buttons: vec![
                    ("Overwrite", "openide.save.overwrite"),
                    ("Reload", "workbench.action.files.revert"),
                    ("Cancel", "openide.confirm.cancel"),
                ],
            });
        } else {
            self.write(i);
        }
    }

    fn write(&mut self, i: usize) {
        let doc = &mut self.docs[i];
        self.notice = doc
            .save()
            .err()
            .map(|e| format!("Could not save {}: {e}", name(&doc.path)));
    }

    /// Closes tab `i`, or asks first if it has unsaved changes.
    pub fn close_tab(&mut self, i: usize) {
        let doc = &self.docs[i];
        if doc.dirty() {
            self.target = Some(doc.path.clone());
            self.overlay = Overlay::Confirm(Confirm {
                message: format!("Save the changes to {}?", name(&doc.path)),
                buttons: vec![
                    ("Save", "openide.close.save"),
                    ("Don't Save", "openide.close.discard"),
                    ("Cancel", "openide.confirm.cancel"),
                ],
            });
        } else {
            self.remove_tab(i);
        }
    }

    fn remove_tab(&mut self, i: usize) {
        self.docs.remove(i);
        self.active = match self.active {
            Some(a) if a > i => Some(a - 1),
            Some(a) if a == i => self.docs.len().checked_sub(1).map(|last| i.min(last)),
            other => other,
        };
    }

    /// Closes the window, or asks once about all unsaved documents.
    pub fn close_window(&mut self) {
        let dirty: Vec<_> = self
            .docs
            .iter()
            .filter(|d| d.dirty())
            .map(|d| name(&d.path))
            .collect();
        if dirty.is_empty() {
            return self.effects.push(Effect::CloseWindow);
        }
        self.target = None;
        self.overlay = Overlay::Confirm(Confirm {
            message: format!("Save the changes to {} before closing?", dirty.join(", ")),
            buttons: vec![
                ("Save All", "openide.quit.saveAll"),
                ("Don't Save", "openide.quit.discard"),
                ("Cancel", "openide.confirm.cancel"),
            ],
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
        self.active = Some(i);
        self.save_active();
        // Still unsaved after an error or a conflict, both of which are now on screen.
        if !self.docs[i].dirty() {
            self.remove_tab(i);
        }
    }

    pub fn discard_and_close(&mut self) {
        if let Some(i) = self.take_target() {
            self.remove_tab(i);
        }
    }

    pub fn overwrite(&mut self) {
        if let Some(i) = self.take_target() {
            self.write(i);
        }
    }

    pub fn revert(&mut self) {
        let Some(i) = self.take_target_or_active() else {
            return;
        };
        let doc = &mut self.docs[i];
        self.notice = doc
            .reload()
            .err()
            .map(|e| format!("Could not reload {}: {e}", name(&doc.path)));
    }

    pub fn save_all_and_quit(&mut self) {
        for i in 0..self.docs.len() {
            if self.docs[i].dirty() {
                self.active = Some(i);
                self.save_active();
                if self.docs[i].dirty() {
                    return;
                }
            }
        }
        self.effects.push(Effect::CloseWindow);
    }

    pub fn run_effects(&mut self, tx: &mut Tx) {
        for effect in std::mem::take(&mut self.effects) {
            match effect {
                Effect::PickFolder => {
                    tx.open_folder(FileDialogOptions::new(), |s: &mut Ide, got, _| match got {
                        Ok(Some(dir)) => s.open_folder(dir),
                        Ok(None) => {}
                        Err(e) => s.notice = Some(format!("Could not show the folder dialog: {e}")),
                    })
                }
                Effect::CloseWindow => tx.close_window(),
                Effect::Focus(key) => tx.focus(key, false),
            }
        }
    }
}

fn name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// The real path of a file, in the form of `Workspace::root`: one file is one tab, however it was named.
fn canonical_file(path: &Path) -> io::Result<PathBuf> {
    let real = path.canonicalize()?;
    match (real.parent(), real.file_name()) {
        (Some(dir), Some(name)) => Ok(Workspace::new(dir)?.root().join(name)),
        _ => Ok(real),
    }
}

/// Runs a command and what it asks of the window. Every key, menu and button goes through here.
pub fn run_command(s: &mut Ide, id: &str, tx: &mut Tx) {
    let known = Commands::run(s, id);
    debug_assert!(known, "unknown command {id}");
    s.run_effects(tx);
}

pub fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // An overlay owns the keyboard.
    if !matches!(s.overlay, Overlay::None) {
        return false;
    }
    let Some(id) = s.commands.for_event(ev, tx) else {
        return false;
    };
    run_command(s, id, tx);
    true
}

pub fn on_close_request(s: &mut Ide, tx: &mut Tx) -> CloseResponse {
    if s.docs.iter().any(Doc::dirty) {
        run_command(s, "workbench.action.closeWindow", tx);
        CloseResponse::Defer
    } else {
        CloseResponse::Close
    }
}

pub fn view(s: &Ide, cx: &mut Cx<Ide>) -> El {
    let k = rune_theme_opencode::kit(s.cfg.dark.unwrap_or(cx.system_dark()));
    let mut layer = Vec::new();
    let editor = editor::view(
        s,
        cx.layout_size("tabs").map(|z| z[0]),
        cx.layout_size("editor/body").map(|z| z[1]),
        k,
    );
    let panes = SplitView::new(editor)
        .sidebar(
            &s.sidebar,
            |s: &mut Ide| &mut s.sidebar,
            explorer::view(s, k),
        )
        .inspector(&s.right, |s: &mut Ide| &mut s.right, right_panel(k))
        .titlebar(false)
        .flat_main(true)
        .sidebar_padding(0.0, 0.0)
        .region_labels("Explorer", "Agent")
        .build(k);
    let middle = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(activity_bar(s, k))
        .child(col().grow(1.0).min_w(0.0).h_full().child(panes));
    if let Overlay::Confirm(c) = &s.overlay {
        confirm(c, k, &mut layer);
    }
    rune_kit::root(
        col()
            .w_full()
            .h_full()
            .fill(k.c.bg_deep)
            .child(middle)
            .child(status_bar(s, k)),
        layer,
    )
}

fn activity_bar(s: &Ide, k: &Kit) -> El {
    let button = |icon, open, key, id: &'static str| {
        IconButton::new(icon)
            .control_size(ControlSize::Large)
            .variant(IconButtonVariant::GhostMuted)
            .label(s.commands.title(id))
            .expanded(open)
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .key(key)
    };
    col()
        .w(44.0)
        .h_full()
        .py(8.0)
        .gap(6.0)
        .items_center()
        .child(button(
            &icons::FILE_TREE,
            s.sidebar.is_open(),
            "activity/explorer",
            "workbench.action.toggleSidebarVisibility",
        ))
        .child(button(
            &icons::SPEECH_BUBBLE,
            s.right.is_open(),
            "activity/agent",
            "workbench.action.toggleAuxiliaryBar",
        ))
}

/// Placeholder until the agent panel exists.
fn right_panel(k: &Kit) -> El {
    col()
        .w_full()
        .h_full()
        .padding(10.0)
        .child(text("Agent").font(k.ty.small_medium).color(k.c.text_muted))
}

/// Placeholder: the folder's name.
fn status_bar(s: &Ide, k: &Kit) -> El {
    let folder = s.folder.as_deref().map(name).unwrap_or_default();
    row()
        .key("status/bar")
        .w_full()
        .h(24.0)
        .px(12.0)
        .center_y()
        .child(text(folder).font(k.ty.small).color(k.c.text_muted))
}

fn confirm(c: &Confirm, k: &Kit, layer: &mut Vec<El>) {
    let answer = |s: &mut Ide, id: &str, tx: &mut Tx| {
        s.overlay = Overlay::None;
        s.effects.push(Effect::Focus("editor/code"));
        run_command(s, id, tx);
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
    use std::fs;

    struct Fixture {
        dir: tempfile::TempDir,
        ide: Ide,
    }

    impl Fixture {
        fn new(files: &[&str]) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("work")).unwrap();
            for f in files {
                fs::write(dir.path().join("work").join(f), "text\n").unwrap();
            }
            let mut ide = Ide::new(dir.path().join("cfg/config.json"));
            ide.open_folder(dir.path().join("work"));
            Fixture { dir, ide }
        }

        fn path(&self, f: &str) -> PathBuf {
            self.dir.path().join("work").join(f)
        }

        fn open(&mut self, f: &str) {
            self.ide.open_file(&self.path(f));
        }

        fn edit(&mut self) {
            let i = self.ide.active.unwrap();
            self.ide.docs[i].text.insert("new ");
        }

        fn run(&mut self, id: &str) {
            assert!(Commands::run(&mut self.ide, id));
        }

        fn asks(&self) -> bool {
            matches!(self.ide.overlay, Overlay::Confirm(_))
        }

        /// Presses a button of the open question.
        fn answer(&mut self, id: &str) {
            let Overlay::Confirm(c) = std::mem::replace(&mut self.ide.overlay, Overlay::None)
            else {
                panic!("no question")
            };
            assert!(c.buttons.iter().any(|b| b.1 == id));
            self.run(id);
        }

        fn names(&self) -> Vec<String> {
            self.ide.docs.iter().map(|d| name(&d.path)).collect()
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
    fn failed_save_keeps_dirty() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        fs::remove_dir_all(f.dir.path().join("work")).unwrap();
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
        f.answer("openide.save.overwrite");
        f.run("workbench.action.closeWindow");
        assert_eq!(f.ide.effects, [Effect::CloseWindow]);
    }

    #[test]
    fn moving_a_tab_keeps_the_active_document() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for n in ["a.txt", "b.txt", "c.txt"] {
            f.open(n);
        }
        f.ide.move_tab(0, 2);
        assert_eq!(f.names(), ["b.txt", "c.txt", "a.txt"]);
        assert_eq!(name(&f.ide.active_doc().unwrap().path), "c.txt");
    }
}
