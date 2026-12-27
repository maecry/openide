//! Every user action, by id. Keys, menus and buttons run commands and nothing else.

use openide_agent::agent::Decision;
use rune::{Chord, Key, KeyEvent, KeyPlatform, Tx};

use crate::app::{EDITOR, Effect, Ide, Overlay, Side};
use crate::save::Then;
use crate::settings::Page;
use crate::terminal_view::KILL;

const TOGGLE_TERMINAL: &str = "workbench.action.terminal.toggleTerminal";
const FOCUS_EDITOR: &str = "workbench.action.focusActiveEditorGroup";
const COPY: &str = "workbench.action.terminal.copySelection";
const PASTE: &str = "workbench.action.terminal.paste";

/// What has the keyboard, as far as key bindings care.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Editor,
    Explorer,
    Terminal,
    Elsewhere,
}

pub const PLACES: [Place; 4] = [
    Place::Editor,
    Place::Explorer,
    Place::Terminal,
    Place::Elsewhere,
];

/// Whether a bound key runs its command, or goes on to what has the keyboard. A terminal gets
/// every key but these few: the programs in it have their own use for the rest.
pub fn applies(id: &str, place: Place) -> bool {
    match id {
        COPY | PASTE => place == Place::Terminal,
        TOGGLE_TERMINAL | FOCUS_EDITOR => true,
        "renameFile" | "deleteFile" | "filesExplorer.copy" | "filesExplorer.paste" => {
            place == Place::Explorer
        }
        _ => place != Place::Terminal,
    }
}

/// Whether the two on one key would be in each other's way somewhere.
pub fn clash(a: &str, b: &str) -> bool {
    PLACES.iter().any(|&p| applies(a, p) && applies(b, p))
}

/// Whether a command is about the text in front, so that a change over the editor has to go first.
/// Not for one that writes or loses text, see `acts_unseen`.
fn about_text(id: &str) -> bool {
    matches!(
        id,
        "actions.find"
            | "editor.action.startFindReplaceAction"
            | "editor.action.nextMatchFindAction"
            | "editor.action.previousMatchFindAction"
            | "workbench.action.gotoLine"
            | "openide.inlineEdit.start"
    )
}

/// Whether a command does something to the document in front that the user has to see before. While
/// a change covers that document, it only closes the change.
fn acts_unseen(id: &str) -> bool {
    matches!(
        id,
        "workbench.action.files.save"
            | "workbench.action.files.saveAs"
            | "workbench.action.files.revert"
            | "workbench.action.closeActiveEditor"
    )
}

/// Whether a command approves what an agent asks for. Only a click may.
fn approves(id: &str) -> bool {
    id.starts_with("openide.agent.allow")
}

pub struct Command {
    /// VS Code's id where it has one, else `openide.*`.
    pub id: &'static str,
    /// Empty for an answer to a question: a command list must not offer it.
    pub title: &'static str,
    pub run: fn(&mut Ide),
}

#[derive(Default)]
pub struct Commands {
    list: Vec<Command>,
    keys: Vec<Bound>,
    /// The user's, from `keybindings.json`. They come before `keys`.
    user: Vec<Bound>,
}

struct Bound {
    keys: String,
    chord: Chord,
    id: &'static str,
}

impl Bound {
    /// `None` if Rune cannot read the keys.
    fn new(keys: String, id: &'static str) -> Option<Bound> {
        let chord = Chord::parse(&keys).ok()?;
        Some(Bound { keys, chord, id })
    }
}

impl Commands {
    /// The app's commands and default keys.
    pub fn default_set() -> Commands {
        let mut c = Commands::default();
        let mut add = |id, title, run| c.register(Command { id, title, run });
        add("workbench.action.files.openFolder", "Open Folder", |s| {
            s.effects.push(Effect::PickFolder)
        });
        add(
            "workbench.action.files.newUntitledFile",
            "New Untitled File",
            Ide::new_untitled,
        );
        add("workbench.action.files.openFile", "Open File", |s| {
            s.effects.push(Effect::PickFile)
        });
        add("workbench.action.files.save", "Save", Ide::save_active);
        add("workbench.action.files.saveAs", "Save As", |s| {
            if let Some(i) = s.active {
                s.ask_save_as(i, Then::Stay);
            }
        });
        add("workbench.action.files.revert", "Revert File", Ide::revert);
        add("workbench.action.closeActiveEditor", "Close Editor", |s| {
            if let Some(i) = s.take_target_or_active() {
                s.close_tab(i);
                // Elsewhere the next Delete is for a file, not for text.
                if matches!(s.overlay, Overlay::None) && s.keyboard == EDITOR {
                    s.effects.push(Effect::Focus(EDITOR));
                }
            }
        });
        add(
            "workbench.action.closeWindow",
            "Close Window",
            Ide::close_window,
        );
        add(
            "workbench.action.toggleSidebarVisibility",
            "Toggle Side Bar",
            Ide::toggle_side_bar,
        );
        add("workbench.view.explorer", "Show Explorer", |s| {
            s.go_to_side(Side::Explorer)
        });
        add("openide.side.explorer", "", |s| {
            s.press_side(Side::Explorer)
        });
        add("openide.side.search", "", |s| s.press_side(Side::Search));
        add(
            "workbench.action.findInFiles",
            "Find in Files",
            Ide::find_in_files,
        );
        add("openide.search.run", "", Ide::run_search);
        add("workbench.action.replaceInFiles", "Replace in Files", |s| {
            s.find_in_files();
            s.search.show_replace = true;
        });
        add("openide.search.toggleReplace", "", |s| {
            s.search.show_replace ^= true
        });
        add("search.action.replace", "", Ide::replace_match);
        add("search.action.replaceAllInFile", "", Ide::replace_in_file);
        add("search.action.replaceAll", "", Ide::replace_in_files);
        add("openide.bulk.confirm", "", Ide::confirm_bulk);
        add("search.action.cancel", "Stop Search", |s| s.search.stop());
        add("toggleSearchCaseSensitive", "", |s| {
            s.search.options.case ^= true;
            s.run_search();
        });
        add("toggleSearchWholeWord", "", |s| {
            s.search.options.word ^= true;
            s.run_search();
        });
        add("toggleSearchRegex", "", |s| {
            s.search.options.regex ^= true;
            s.run_search();
        });
        add("workbench.view.scm", "Show Source Control", Ide::show_scm);
        add("openide.side.scm", "", |s| s.press_side(Side::Scm));
        add("git.refresh", "Refresh Source Control", Ide::refresh_scm);
        add("git.openChange", "", Ide::open_selected_change);
        add("openide.git.closeChange", "", Ide::close_change);
        add("git.openFile", "", Ide::open_changed_file);
        add("git.stage", "", Ide::stage_row);
        add("git.unstage", "", Ide::unstage_row);
        add("git.clean", "", Ide::ask_discard);
        // Without a title: only a click may answer that.
        add("openide.git.confirmDiscard", "", Ide::confirm_discard);
        add("git.stageAll", "Stage All Changes", Ide::stage_all);
        add("git.unstageAll", "Unstage All Changes", Ide::unstage_all);
        add("git.commit", "Commit", Ide::commit);
        add("git.checkout", "Switch Branch", Ide::pick_branch);
        add(
            "workbench.action.toggleAuxiliaryBar",
            "Toggle Agent Panel",
            |s| s.right.toggle(),
        );
        add("notifications.clearAll", "Dismiss Notice", |s| {
            s.notice = None
        });
        add("openide.kept.dismiss", "", |s| s.kept.clear());
        add("openide.keys.dismissProblems", "", |s| {
            s.key_problems = None
        });
        add("workbench.action.quickOpen", "Go to File", Ide::quick_open);
        add("workbench.action.showCommands", "Show All Commands", |s| {
            s.show_picker(Overlay::Palette)
        });
        add("workbench.action.gotoLine", "Go to Line", |s| {
            s.show_picker(Overlay::GoToLine)
        });
        add("workbench.action.closeQuickOpen", "", Ide::close_picker);
        add("actions.find", "Find", Ide::open_find);
        add("editor.action.nextMatchFindAction", "Find Next", |s| {
            s.find_step(true)
        });
        add(
            "editor.action.previousMatchFindAction",
            "Find Previous",
            |s| s.find_step(false),
        );
        add("closeFindWidget", "Close Find", Ide::close_find);
        add(
            "editor.action.startFindReplaceAction",
            "Replace",
            Ide::open_replace,
        );
        add("editor.action.replaceOne", "", Ide::replace_one);
        add("editor.action.replaceAll", "", Ide::replace_in_doc);
        add("toggleFindCaseSensitive", "", |s| {
            s.set_find_option(|o| o.case ^= true)
        });
        add("toggleFindWholeWord", "", |s| {
            s.set_find_option(|o| o.word ^= true)
        });
        add("toggleFindRegex", "", |s| {
            s.set_find_option(|o| o.regex ^= true)
        });
        add("explorer.newFile", "New File", Ide::new_file);
        add("explorer.newFolder", "New Folder", Ide::new_folder);
        add(
            "workbench.files.action.refreshFilesExplorer",
            "Refresh Explorer",
            Ide::refresh_explorer,
        );
        add(
            "workbench.files.action.collapseExplorerFolders",
            "Collapse Folders in Explorer",
            Ide::collapse_folders,
        );
        add("openide.explorer.toggleSection", "", Ide::toggle_files);
        add("openide.move.confirm", "", Ide::confirm_move);
        add("filesExplorer.copy", "Copy File", Ide::copy_entry);
        add("filesExplorer.paste", "Paste File", |s| {
            s.effects.push(Effect::PasteFiles)
        });
        add("renameFile", "Rename", Ide::start_rename);
        add("deleteFile", "Delete", Ide::ask_delete);
        add("openide.delete.confirm", "", Ide::confirm_delete);
        add(
            "workbench.action.openSettings",
            "Open Settings",
            Ide::open_settings,
        );
        add(
            "workbench.action.openSettingsJson",
            "Open Settings File",
            Ide::open_settings_file,
        );
        add(
            "workbench.action.openGlobalKeybindingsFile",
            "Open Key Bindings File",
            Ide::open_keys_file,
        );
        add("openide.settings.close", "", Ide::close_settings);
        add("openide.settings.models", "", |s| {
            s.show_settings_page(Page::Models)
        });
        add("openide.settings.editor", "", |s| {
            s.show_settings_page(Page::Editor)
        });
        add("openide.model.pick", "Select Model", |s| {
            s.show_picker(Overlay::Models)
        });
        // The panel also sends what is typed on Enter. Only a click runs an answer: no key is bound
        // to one, and without a title no list offers it.
        add("openide.agent.send", "", Ide::send_to_agent);
        add("openide.agent.stop", "Stop Agent", |s| s.agent.stop());
        add("openide.agent.retry", "Retry Agent", Ide::retry_agent);
        add("openide.agent.newChat", "New Agent Chat", |s| {
            s.agent.new_chat()
        });
        add("openide.agent.toggleSelection", "", Ide::toggle_selection);
        add("openide.agent.allow", "", |s| {
            s.answer_agent(Decision::Allow)
        });
        add("openide.agent.allowSession", "", |s| {
            s.answer_agent(Decision::AllowSession)
        });
        add("openide.agent.deny", "", |s| s.answer_agent(Decision::Deny));
        add(
            "openide.inlineEdit.start",
            "Edit Selection",
            Ide::start_inline_edit,
        );
        add("openide.inlineEdit.submit", "", Ide::submit_inline_edit);
        add("openide.inlineEdit.accept", "", Ide::accept_inline_edit);
        // Also closes the prompt and cancels the request: whatever Escape means at that point.
        add("openide.inlineEdit.reject", "", Ide::close_inline_edit);
        add("openide.provider.add", "Add Model Provider", Ide::start_add);
        add("openide.provider.confirmAdd", "", Ide::confirm_add);
        add("openide.provider.cancelAdd", "", Ide::cancel_add);
        add("openide.provider.remove", "", Ide::remove_provider);
        add("openide.provider.saveKey", "", Ide::save_key);
        add("openide.provider.confirmServer", "", Ide::confirm_server);
        add("openide.provider.deleteKey", "", Ide::forget_key);
        add("openide.provider.fetchModels", "", Ide::fetch_models);
        add("openide.provider.test", "", Ide::test_provider);
        add("openide.provider.addModel", "", Ide::add_model);
        add("openide.confirm.cancel", "", |s| {
            s.overlay = Overlay::None;
            s.target = None;
            s.bulk.asked = None;
            s.moving = None;
            s.scm.discarding.clear();
        });
        add("openide.close.save", "", Ide::save_and_close);
        add("openide.close.discard", "", Ide::discard_and_close);
        add("openide.save.overwrite", "", Ide::overwrite);
        add("openide.quit.saveAll", "", Ide::save_all_and_quit);
        add("openide.quit.discard", "", |s| {
            s.effects.push(Effect::CloseWindow)
        });

        add(
            "openide.follow.toggle",
            "Toggle Follow Mode",
            Ide::toggle_follow,
        );
        add(
            "openide.follow.showChanges",
            "Show Changes",
            Ide::show_changes,
        );
        add("openide.follow.closeChanges", "", |s| {
            s.overlay = Overlay::None
        });
        add("openide.follow.clearChanges", "", |s| {
            s.follow.clear_session()
        });
        add("openide.follow.revert", "", Ide::ask_revert_change);
        add("openide.follow.confirmRevert", "", Ide::revert_change);
        add("openide.follow.cancelRevert", "", Ide::cancel_revert);

        add(TOGGLE_TERMINAL, "Toggle Terminal", Ide::toggle_terminal);
        add(
            "workbench.action.terminal.new",
            "New Terminal",
            Ide::new_terminal,
        );
        add(KILL, "Kill Terminal", Ide::kill_terminal);
        add(COPY, "", Ide::copy_terminal_selection);
        add(PASTE, "", Ide::paste_into_terminal);
        add(FOCUS_EDITOR, "Focus Editor", Ide::focus_editor);

        c.bind("mod+o", "workbench.action.files.openFolder");
        c.bind("mod+n", "workbench.action.files.newUntitledFile");
        c.bind("mod+s", "workbench.action.files.save");
        c.bind("mod+shift+s", "workbench.action.files.saveAs");
        c.bind("mod+w", "workbench.action.closeActiveEditor");
        c.bind("mod+shift+w", "workbench.action.closeWindow");
        c.bind("mod+b", "workbench.action.toggleSidebarVisibility");
        c.bind("mod+shift+e", "workbench.view.explorer");
        c.bind("mod+shift+f", "workbench.action.findInFiles");
        c.bind("mod+shift+h", "workbench.action.replaceInFiles");
        c.bind("mod+shift+g", "workbench.view.scm");
        c.bind("mod+alt+b", "workbench.action.toggleAuxiliaryBar");
        c.bind("mod+p", "workbench.action.quickOpen");
        c.bind("mod+shift+p", "workbench.action.showCommands");
        c.bind("mod+g", "workbench.action.gotoLine");
        c.bind("mod+f", "actions.find");
        c.bind("mod+h", "editor.action.startFindReplaceAction");
        c.bind("mod+k", "openide.inlineEdit.start");
        c.bind("mod+,", "workbench.action.openSettings");
        c.bind("f3", "editor.action.nextMatchFindAction");
        c.bind("shift+f3", "editor.action.previousMatchFindAction");
        c.bind("f2", "renameFile");
        c.bind("delete", "deleteFile");
        c.bind("mod+c", "filesExplorer.copy");
        c.bind("mod+v", "filesExplorer.paste");
        c.bind("mod+`", TOGGLE_TERMINAL);
        c.bind("mod+1", FOCUS_EDITOR);
        c.bind("mod+shift+c", COPY);
        c.bind("mod+shift+v", PASTE);
        c
    }

    /// Panics on a duplicate id.
    pub fn register(&mut self, c: Command) {
        assert!(
            self.list.iter().all(|x| x.id != c.id),
            "command {} registered twice",
            c.id
        );
        self.list.push(c);
    }

    /// `keys` as `rune::Chord` reads them: "mod+shift+p", where `mod` is Ctrl, or Cmd on a Mac.
    /// Panics if they are bound already to a command that applies in one of the same places.
    pub fn bind(&mut self, keys: &'static str, id: &'static str) {
        let bound = Bound::new(keys.to_owned(), id).expect("the app's own keys can be read");
        let same = |b: &Bound| b.chord.same_keys(&bound.chord, KeyPlatform::current());
        let taken = self.keys.iter().any(|b| same(b) && clash(id, b.id));
        assert!(!taken, "{keys} bound twice");
        self.keys.push(bound);
    }

    /// Runs a command's state change. Views and key handlers call `app::run_command`, which also
    /// carries out the effects. False if the id is unknown.
    pub fn run(app: &mut Ide, id: &str) -> bool {
        let Some(run) = app
            .commands
            .all()
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.run)
        else {
            return false;
        };
        // With a target it is the answer to a question, which names the document.
        if acts_unseen(id) && app.target.is_none() && app.scm.shown.is_some() {
            app.close_change();
            return true;
        }
        if about_text(id) {
            app.scm.shown = None;
        }
        run(app);
        true
    }

    #[cfg(test)]
    pub fn for_keys(&self, keys: &str) -> Option<&'static str> {
        self.keys.iter().find(|b| b.keys == keys).map(|b| b.id)
    }

    /// Takes the place of the user's keys before. Whatever may not have one is left out.
    pub fn set_user_keys(&mut self, keys: Vec<(String, &'static str)>) {
        let may = keys
            .into_iter()
            .filter(|(_, id)| self.bindable(id).is_some());
        self.user = may.filter_map(|(keys, id)| Bound::new(keys, id)).collect();
    }

    /// The registered id, if the user may bind a key to it: a command with a title. The others
    /// answer a question or need the button they belong to, and some approve what an agent does.
    pub fn bindable(&self, id: &str) -> Option<&'static str> {
        self.list
            .iter()
            .find(|c| c.id == id && !c.title.is_empty() && !approves(id))
            .map(|c| c.id)
    }

    /// A key that runs the command, the user's before the default; `chord_label` makes it readable.
    /// `None` also if the user's keys have taken the default one everywhere.
    pub fn keys_for(&self, id: &str) -> Option<&str> {
        let bindable = self.bindable(id).is_some();
        let mut users = self.user.iter().filter(|b| bindable && b.id == id);
        let mut defaults = self.keys.iter().filter(|b| b.id == id);
        (users.next().or_else(|| defaults.find(|b| !self.hidden(b)))).map(|b| b.keys.as_str())
    }

    /// Whether the user's keys take this default one in every place where its command applies.
    fn hidden(&self, default: &Bound) -> bool {
        let same = |b: &&Bound| b.chord.same_keys(&default.chord, KeyPlatform::current());
        let taken: Vec<_> = self.user.iter().filter(same).collect();
        let mut places = PLACES.iter().filter(|&&p| applies(default.id, p));
        places.all(|&p| taken.iter().any(|b| applies(b.id, p)))
    }

    /// The command that this key runs in `place`: the user's keys first, then the defaults.
    pub fn for_event(&self, ev: &KeyEvent, tx: &Tx, place: Place) -> Option<&'static str> {
        // With AltGr, which is Ctrl+Alt to Windows, it is a character being typed.
        if ev.mods.ctrl && ev.mods.alt && matches!(&ev.key, Key::Text(t) if t != " ") {
            return None;
        }
        let hit = |b: &&Bound| applies(b.id, place) && b.chord.matches_tx(ev, tx);
        // Both lists hold no approval; this is for the day when one gets in.
        let mut users = (self.user.iter().filter(hit)).filter_map(|b| self.bindable(b.id));
        let mut defaults = self.keys.iter().filter(|b| !approves(b.id) && hit(b));
        users.next().or_else(|| defaults.next().map(|b| b.id))
    }

    #[cfg(test)]
    pub fn has_user_keys(&self) -> bool {
        !self.user.is_empty()
    }

    /// Past every check, as a mistake elsewhere might.
    #[cfg(test)]
    pub fn force_user_key(&mut self, keys: &str, id: &'static str) {
        let bound = Bound::new(keys.to_owned(), id).unwrap();
        self.user.insert(0, bound);
    }

    /// The command's title, for a button's label. Empty if the id is unknown.
    pub fn title(&self, id: &str) -> &'static str {
        self.list
            .iter()
            .find(|c| c.id == id)
            .map_or("", |c| c.title)
    }

    pub fn all(&self) -> &[Command] {
        &self.list
    }
}

/// "mod+shift+p" as this system writes it: "Ctrl+Shift+P".
pub fn chord_label(keys: &str) -> String {
    Chord::parse(keys).map_or_else(|_| keys.to_owned(), |c| c.label())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noop(id: &'static str) -> Command {
        Command {
            id,
            title: "",
            run: |_| (),
        }
    }

    #[test]
    fn run_unknown_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        assert!(!Commands::run(&mut ide, "no.such.command"));
        assert!(Commands::run(
            &mut ide,
            "workbench.action.toggleSidebarVisibility"
        ));
    }

    #[test]
    fn bound_key_resolves() {
        let mut commands = Commands::default();
        commands.register(noop("workbench.action.files.save"));
        commands.bind("ctrl+s", "workbench.action.files.save");
        assert_eq!(
            commands.for_keys("ctrl+s"),
            Some("workbench.action.files.save")
        );
        assert_eq!(commands.for_keys("ctrl+w"), None);
    }

    #[test]
    #[should_panic]
    fn duplicate_id_panics() {
        let mut commands = Commands::default();
        commands.register(noop("a"));
        commands.register(noop("a"));
    }

    /// Only a click on the question may approve what the agent wants to do.
    #[test]
    fn no_key_and_no_list_approves_an_agent_action() {
        let commands = Commands::default_set();
        for id in ["openide.agent.allow", "openide.agent.allowSession"] {
            let command = commands.all().iter().find(|c| c.id == id).unwrap();
            assert_eq!(command.title, "", "{id}");
            assert_eq!(commands.keys_for(id), None);
            assert!(!applies(id, Place::Terminal));
        }
    }

    #[test]
    fn default_bindings_name_a_command() {
        let commands = Commands::default_set();
        for Bound { id, .. } in &commands.keys {
            assert!(commands.all().iter().any(|c| c.id == *id), "{id}");
        }
    }

    #[test]
    fn keys_apply_by_place() {
        use Place::*;
        let save = "workbench.action.files.save";
        assert!(!applies(save, Terminal));
        assert!(
            [Editor, Explorer, Elsewhere]
                .iter()
                .all(|p| applies(save, *p))
        );
        // From the find field too.
        assert!(applies("editor.action.nextMatchFindAction", Elsewhere));
        // Ctrl+H is a backspace to a shell.
        let commands = Commands::default_set();
        let replace = commands.for_keys("mod+h").unwrap();
        assert_eq!(replace, "editor.action.startFindReplaceAction");
        assert!(!applies(replace, Terminal) && applies(replace, Elsewhere));
        assert!(applies(TOGGLE_TERMINAL, Terminal));
        assert!(applies(COPY, Terminal) && !applies(COPY, Editor));
        for id in ["renameFile", "deleteFile"] {
            assert!(applies(id, Explorer));
            assert!(
                [Editor, Terminal, Elsewhere]
                    .iter()
                    .all(|p| !applies(id, *p))
            );
        }
    }

    #[test]
    fn explorer_keys_count_only_in_the_explorer() {
        let commands = Commands::default_set();
        for (keys, id) in [
            ("f2", "renameFile"),
            ("delete", "deleteFile"),
            ("mod+c", "filesExplorer.copy"),
            ("mod+v", "filesExplorer.paste"),
        ] {
            assert_eq!(commands.for_keys(keys), Some(id));
            assert!(applies(id, Place::Explorer));
            for place in [Place::Editor, Place::Terminal, Place::Elsewhere] {
                assert!(!applies(id, place), "{id}");
            }
        }
    }

    #[test]
    fn a_key_runs_the_command_of_the_place() {
        let mut commands = Commands::default();
        commands.bind("f2", "renameFile");
        commands.bind("f2", COPY);
        let f2 = KeyEvent {
            key: rune::Key::Function(2),
            mods: rune::Mods::NONE,
        };
        let at = |place| commands.for_event(&f2, &Tx::default(), place);
        assert_eq!(at(Place::Explorer), Some("renameFile"));
        assert_eq!(at(Place::Terminal), Some(COPY));
        assert_eq!(at(Place::Elsewhere), None);
    }

    #[test]
    fn one_key_for_two_places() {
        let mut commands = Commands::default();
        commands.bind("f2", "renameFile");
        commands.bind("f2", COPY);
        // Saving works in the explorer too.
        let third = std::panic::AssertUnwindSafe(|| {
            commands.bind("f2", "workbench.action.files.save");
        });
        assert!(std::panic::catch_unwind(third).is_err());
    }

    fn event(key: rune::Key, mods: rune::Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    const CTRL: rune::Mods = rune::Mods {
        ctrl: true,
        cmd: true,
        ..rune::Mods::NONE
    };

    #[test]
    fn a_user_key_hides_the_default() {
        let save = "workbench.action.files.save";
        let close = "workbench.action.closeWindow";
        let mut commands = Commands::default_set();
        commands.set_user_keys(vec![("ctrl+s".into(), close)]);
        assert_eq!(commands.keys_for(save), None);
        assert_eq!(commands.keys_for(close), Some("ctrl+s"));
        let ctrl_s = event(rune::Key::Command('s'), CTRL);
        let at = |c: &Commands, ev: &KeyEvent, place| c.for_event(ev, &Tx::default(), place);
        assert_eq!(at(&commands, &ctrl_s, Place::Editor), Some(close));
        // The terminal gets it as before.
        assert_eq!(at(&commands, &ctrl_s, Place::Terminal), None);
        // The other key of the command stays.
        let ctrl_shift_w = event(rune::Key::Command('w'), CTRL | rune::Mods::SHIFT);
        assert_eq!(at(&commands, &ctrl_shift_w, Place::Editor), Some(close));

        // Without the user's keys everything is as it was.
        commands.set_user_keys(Vec::new());
        assert_eq!(commands.keys_for(save), Some("mod+s"));
        assert_eq!(at(&commands, &ctrl_s, Place::Editor), Some(save));
    }

    #[test]
    fn a_user_key_hides_a_default_only_where_it_works_itself() {
        let mut commands = Commands::default();
        commands.register(Command {
            title: "Rename",
            ..noop("renameFile")
        });
        commands.register(noop(COPY));
        commands.bind("f2", COPY);
        commands.set_user_keys(vec![("F2".into(), "renameFile")]);
        let f2 = event(rune::Key::Function(2), rune::Mods::NONE);
        let at = |place| commands.for_event(&f2, &Tx::default(), place);
        assert_eq!(at(Place::Explorer), Some("renameFile"));
        assert_eq!(at(Place::Terminal), Some(COPY));
        assert_eq!(at(Place::Editor), None);
        assert_eq!(commands.keys_for(COPY), Some("f2"));

        // In a terminal the default is still the only one.
        let mut commands = Commands::default_set();
        commands.set_user_keys(vec![("ctrl+`".into(), "workbench.action.files.save")]);
        assert_eq!(commands.keys_for(TOGGLE_TERMINAL), Some("mod+`"));
        let key = event(rune::Key::Command('`'), CTRL);
        let at = |place| commands.for_event(&key, &Tx::default(), place);
        assert_eq!(at(Place::Terminal), Some(TOGGLE_TERMINAL));
        assert_eq!(at(Place::Editor), Some("workbench.action.files.save"));
    }

    /// Whatever the user binds, a terminal keeps each key but those of its few commands.
    #[test]
    fn a_user_key_changes_no_place() {
        let defaults = Commands::default_set();
        let titled = defaults.all().iter().filter(|c| !c.title.is_empty());
        for id in titled.map(|c| c.id) {
            let mut commands = Commands::default_set();
            commands.set_user_keys(vec![("f9".into(), id)]);
            let f9 = event(rune::Key::Function(9), rune::Mods::NONE);
            for place in PLACES {
                let got = commands.for_event(&f9, &Tx::default(), place);
                assert_eq!(got, applies(id, place).then_some(id), "{id} {place:?}");
            }
            let few = [TOGGLE_TERMINAL, FOCUS_EDITOR].contains(&id);
            assert_eq!(applies(id, Place::Terminal), few, "{id}");
        }
    }

    /// AltGr is Ctrl+Alt to Windows: the "\u{20ac}" of a German keyboard is no key press for a command.
    #[test]
    fn a_character_typed_with_alt_gr_is_text() {
        let mut commands = Commands::default_set();
        let quick = "workbench.action.quickOpen";
        let keys = ["ctrl+alt+\u{20ac}", "ctrl+alt+x"];
        commands.set_user_keys(keys.map(|k| (k.to_owned(), quick)).to_vec());
        let mods = CTRL | rune::Mods::ALT;
        let at = |key| commands.for_event(&event(key, mods), &Tx::default(), Place::Editor);
        assert_eq!(at(rune::Key::Text("\u{20ac}".into())), None);
        assert_eq!(at(rune::Key::Command('x')), Some(quick));
    }
}
