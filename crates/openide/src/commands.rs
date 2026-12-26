//! Every user action, by id. Keys, menus and buttons run commands and nothing else.

use openide_agent::agent::Decision;
use rune::{Chord, KeyEvent, Tx};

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

const PLACES: [Place; 4] = [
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
    keys: Vec<(&'static str, &'static str)>,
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
        add(
            "workbench.action.toggleAuxiliaryBar",
            "Toggle Agent Panel",
            |s| s.right.toggle(),
        );
        add("notifications.clearAll", "Dismiss Notice", |s| {
            s.notice = None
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
        add("openide.provider.deleteKey", "", Ide::forget_key);
        add("openide.provider.fetchModels", "", Ide::fetch_models);
        add("openide.provider.test", "", Ide::test_provider);
        add("openide.provider.addModel", "", Ide::add_model);
        add("openide.confirm.cancel", "", |s| {
            s.overlay = Overlay::None;
            s.target = None;
            s.bulk.asked = None;
            s.moving = None;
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
        let clash = |other| PLACES.iter().any(|&p| applies(id, p) && applies(other, p));
        let taken = self
            .keys
            .iter()
            .any(|&(k, other)| k == keys && clash(other));
        assert!(!taken, "{keys} bound twice");
        self.keys.push((keys, id));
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
        run(app);
        true
    }

    #[cfg(test)]
    pub fn for_keys(&self, keys: &str) -> Option<&'static str> {
        self.keys
            .iter()
            .find(|(k, _)| *k == keys)
            .map(|(_, id)| *id)
    }

    /// The command's key binding as `bind` got it; `chord_label` makes it readable.
    pub fn keys_for(&self, id: &str) -> Option<&'static str> {
        self.keys.iter().find(|(_, x)| *x == id).map(|(k, _)| *k)
    }

    /// The first command bound to this key that applies in `place`.
    pub fn for_event(&self, ev: &KeyEvent, tx: &Tx, place: Place) -> Option<&'static str> {
        self.keys
            .iter()
            .filter(|(_, id)| applies(id, place))
            .find(|(k, _)| Chord::parse(k).is_ok_and(|c| c.matches_tx(ev, tx)))
            .map(|(_, id)| *id)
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
    fn default_bindings_parse_and_name_a_command() {
        let commands = Commands::default_set();
        for (keys, id) in &commands.keys {
            assert!(Chord::parse(keys).is_ok(), "{keys}");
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
}
