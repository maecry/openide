//! Every user action, by id. Keys, menus and buttons run commands and nothing else.

use std::path::PathBuf;

use openide_agent::agent::Decision;
use openide_agent::config::EditorConfig;
use rune::{KeyEvent, Tx};

use crate::app::{EDITOR, Effect, Ide, Overlay, Side};
use crate::chord::{Keys, Step};
use crate::save::Then;
use crate::settings::Page;
use crate::terminal_view::KILL;
use crate::{lines, output, problems};

const TOGGLE_TERMINAL: &str = "workbench.action.terminal.toggleTerminal";
const FOCUS_EDITOR: &str = "workbench.action.focusActiveEditorGroup";
const FIRST_GROUP: &str = "workbench.action.focusFirstEditorGroup";
const SECOND_GROUP: &str = "workbench.action.focusSecondEditorGroup";
pub const SPLIT: &str = "workbench.action.splitEditor";
const COPY: &str = "workbench.action.terminal.copySelection";
const PASTE: &str = "workbench.action.terminal.paste";
const SUGGEST: &str = "editor.action.triggerSuggest";
const PARAMETERS: &str = "editor.action.triggerParameterHints";
const HOVER: &str = "editor.action.showHover";
pub const DEFINITION: &str = "editor.action.revealDefinition";
pub const REFERENCES: &str = "editor.action.goToReferences";
pub const RENAME: &str = "editor.action.rename";
pub const FORMAT: &str = "editor.action.formatDocument";
pub const BACK: &str = "workbench.action.navigateBack";
pub const KEEP: &str = "workbench.action.keepEditor";

/// What has the keyboard, as far as key bindings care.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Place {
    Editor,
    Explorer,
    /// The find bar.
    Find,
    Terminal,
    Elsewhere,
}

pub const PLACES: [Place; 5] = [
    Place::Editor,
    Place::Explorer,
    Place::Find,
    Place::Terminal,
    Place::Elsewhere,
];

/// Whether a bound key runs its command, or goes on to what has the keyboard. A terminal gets
/// every key but these few: the programs in it have their own use for the rest.
pub fn applies(id: &str, place: Place) -> bool {
    match id {
        COPY | PASTE => place == Place::Terminal,
        // VS Code's `terminal.integrated.commandsToSkipShell`, as far as there are such commands.
        TOGGLE_TERMINAL
        | FOCUS_EDITOR
        | FIRST_GROUP
        | SECOND_GROUP
        | "workbench.action.showCommands"
        | "workbench.action.quickOpen"
        | "workbench.action.terminal.new"
        | "workbench.action.togglePanel"
        | "workbench.action.toggleSidebarVisibility"
        | "workbench.view.explorer"
        | "workbench.action.findInFiles"
        | "workbench.view.scm"
        | "workbench.view.extensions"
        | "workbench.action.nextEditor"
        | "workbench.action.previousEditor" => true,
        "renameFile"
        | "deleteFile"
        | "filesExplorer.copy"
        | "filesExplorer.paste"
        | "copyFilePath" => place == Place::Explorer,
        "toggleFindCaseSensitive" | "toggleFindWholeWord" | "toggleFindRegex" => {
            place == Place::Find
        }
        SUGGEST | PARAMETERS | HOVER | DEFINITION | REFERENCES => place == Place::Editor,
        _ if edits(id) || is_field(id) => place == Place::Editor,
        _ => place != Place::Terminal,
    }
}

/// Whether a command works on the text at the caret. See `lines.rs` and `lsp/edits.rs`.
pub fn edits(id: &str) -> bool {
    matches!(
        id,
        "editor.action.commentLine"
            | "editor.action.blockComment"
            | "editor.action.moveLinesUpAction"
            | "editor.action.moveLinesDownAction"
            | "editor.action.copyLinesUpAction"
            | "editor.action.copyLinesDownAction"
            | "editor.action.deleteLines"
            | "editor.action.insertLineAfter"
            | "editor.action.insertLineBefore"
            | "editor.action.indentLines"
            | "editor.action.outdentLines"
            | "editor.action.jumpToBracket"
            | "expandLineSelection"
            | RENAME
            | FORMAT
    )
}

/// What each text field does by itself with the key that its menu row shows. As a command it is
/// for the field that had the keyboard before the menu.
pub fn is_field(id: &str) -> bool {
    matches!(
        id,
        "undo"
            | "redo"
            | "editor.action.clipboardCutAction"
            | "editor.action.clipboardCopyAction"
            | "editor.action.clipboardPasteAction"
            | "editor.action.selectAll"
    )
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
            | "editor.action.marker.nextInFiles"
            | "editor.action.marker.prevInFiles"
            | "openide.inlineEdit.start"
            | SUGGEST
            | PARAMETERS
            | HOVER
            | DEFINITION
            | REFERENCES
    )
}

/// Whether a command does something to the document in front that the user has to see before. While
/// a change covers that document, it only closes the change.
fn acts_unseen(id: &str) -> bool {
    edits(id)
        || matches!(
            id,
            "workbench.action.files.save"
                | "workbench.action.files.saveAs"
                | "workbench.action.files.saveAll"
                | "workbench.action.files.revert"
                | "workbench.action.closeActiveEditor"
                | "workbench.action.closeAllEditors"
                | "workbench.action.closeUnmodifiedEditors"
        )
}

/// Whether a command lets an agent, language servers or extensions do something. Only a click may.
fn approves(id: &str) -> bool {
    id.starts_with("openide.agent.allow")
        || matches!(
            id,
            "openide.lsp.allow"
                | "openide.extensions.allow"
                | "openide.extensions.install"
                | "openide.extensions.enable"
        )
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
    text: String,
    keys: Keys,
    id: &'static str,
    /// The key is only shown: the field that has the keyboard sees to it.
    shown: bool,
    /// A terminal keeps this key, although it lets the command have another.
    shells: bool,
}

impl Bound {
    /// `None` if the keys cannot be read.
    fn new(text: String, id: &'static str) -> Option<Bound> {
        let keys = Keys::parse(&text)?;
        Some(Bound {
            text,
            keys,
            id,
            shown: false,
            shells: false,
        })
    }

    /// Whether the keys count in this place. No chord starts in a terminal: its first key belongs to
    /// the program there.
    fn works(&self, place: Place) -> bool {
        let shells = self.keys.second.is_some() || self.shells;
        applies(self.id, place) && (!shells || place != Place::Terminal)
    }
}

fn copy_path(path: PathBuf) -> Effect {
    Effect::Copy(path.to_string_lossy().into_owned())
}

/// What a key does.
#[derive(Debug)]
pub enum Press {
    Run(&'static str),
    /// It is the first step of two.
    Wait(Step),
    Nothing,
}

impl Commands {
    /// The app's commands and default keys.
    pub fn default_set() -> Commands {
        let mut c = Commands::default();
        let mut add = |id, title, run| c.register(Command { id, title, run });
        add("workbench.action.files.openFolder", "Open Folder…", |s| {
            s.effects.push(Effect::PickFolder)
        });
        add(
            "workbench.action.files.newUntitledFile",
            "New Untitled File",
            Ide::new_untitled,
        );
        add("workbench.action.files.openFile", "Open File…", |s| {
            s.effects.push(Effect::PickFile)
        });
        add("workbench.action.files.save", "Save", Ide::save_active);
        add("workbench.action.files.saveAs", "Save As…", |s| {
            if let Some(i) = s.active {
                s.ask_save_as(i, Then::Stay);
            }
        });
        add("workbench.action.files.saveAll", "Save All", |s| {
            s.save_all(false)
        });
        add("workbench.action.files.revert", "Revert File", Ide::revert);
        add(
            "workbench.action.files.copyPathOfActiveFile",
            "Copy Path of Active File",
            |s| s.effects.extend(s.active_file().map(copy_path)),
        );
        add(
            "workbench.action.files.revealActiveFileInWindows",
            "Reveal Active File in File Explorer",
            |s| s.effects.extend(s.active_file().map(Effect::Reveal)),
        );
        add(
            "workbench.action.closeFolder",
            "Close Folder",
            Ide::close_folder,
        );
        add("workbench.action.closeActiveEditor", "Close Editor", |s| {
            match s.take_target_or_active() {
                Some(i) => s.close_tab(i),
                // An empty group goes with the key that closes its tabs.
                None if s.groups.split => s.close_if_empty(s.groups.focused),
                None => return,
            }
            // Elsewhere the next Delete is for a file, not for text.
            if matches!(s.overlay, Overlay::None) && s.keyboard == EDITOR {
                s.effects.push(Effect::Focus(EDITOR));
            }
        });
        add(
            "workbench.action.closeAllEditors",
            "Close All Editors",
            Ide::close_all_tabs,
        );
        add("openide.closeAll.save", "", |s| s.save_all(true));
        add("openide.closeAll.discard", "", |s| s.close_tabs(|_| true));
        add(
            "workbench.action.closeUnmodifiedEditors",
            "Close Saved Editors",
            |s| s.close_tabs(|d| !d.dirty()),
        );
        add(KEEP, "Keep Editor", |s| {
            if let Some(i) = s.take_target_or_active() {
                s.docs[i].preview = false;
            }
        });
        add(
            "workbench.action.reopenClosedEditor",
            "Reopen Closed Editor",
            Ide::reopen_tab,
        );
        add("workbench.action.nextEditor", "Open Next Editor", |s| {
            s.step_tab(1)
        });
        add(
            "workbench.action.previousEditor",
            "Open Previous Editor",
            |s| s.step_tab(-1),
        );
        // A command takes no argument.
        add(
            "workbench.action.openEditorAtIndex1",
            "Open Editor 1",
            |s| s.go_to_nth_tab(0),
        );
        add(
            "workbench.action.openEditorAtIndex2",
            "Open Editor 2",
            |s| s.go_to_nth_tab(1),
        );
        add(
            "workbench.action.openEditorAtIndex3",
            "Open Editor 3",
            |s| s.go_to_nth_tab(2),
        );
        add(
            "workbench.action.openEditorAtIndex4",
            "Open Editor 4",
            |s| s.go_to_nth_tab(3),
        );
        add(
            "workbench.action.openEditorAtIndex5",
            "Open Editor 5",
            |s| s.go_to_nth_tab(4),
        );
        add(
            "workbench.action.openEditorAtIndex6",
            "Open Editor 6",
            |s| s.go_to_nth_tab(5),
        );
        add(
            "workbench.action.openEditorAtIndex7",
            "Open Editor 7",
            |s| s.go_to_nth_tab(6),
        );
        add(
            "workbench.action.openEditorAtIndex8",
            "Open Editor 8",
            |s| s.go_to_nth_tab(7),
        );
        add(
            "workbench.action.openEditorAtIndex9",
            "Open Editor 9",
            |s| s.go_to_nth_tab(8),
        );
        add(
            "workbench.action.lastEditorInGroup",
            "Open Last Editor",
            |s| {
                let last = s.in_group(s.groups.focused).last();
                s.go_to_tab(last.unwrap_or(s.docs.len()));
            },
        );
        add(
            "workbench.action.closeWindow",
            "Close Window",
            Ide::close_window,
        );
        add("undo", "Undo", |s| s.edit_field('z'));
        add("redo", "Redo", |s| s.edit_field('y'));
        add("editor.action.clipboardCutAction", "Cut", |s| {
            s.edit_field('x')
        });
        add("editor.action.clipboardCopyAction", "Copy", |s| {
            s.edit_field('c')
        });
        add("editor.action.clipboardPasteAction", "Paste", |s| {
            s.edit_field('v')
        });
        add("editor.action.selectAll", "Select All", |s| {
            s.edit_field('a')
        });
        add(
            "editor.action.commentLine",
            "Toggle Line Comment",
            Ide::comment_lines,
        );
        add(
            "editor.action.blockComment",
            "Toggle Block Comment",
            Ide::comment_block,
        );
        add("editor.action.moveLinesUpAction", "Move Line Up", |s| {
            s.edit_text(|e| lines::move_lines(e, false))
        });
        add("editor.action.moveLinesDownAction", "Move Line Down", |s| {
            s.edit_text(|e| lines::move_lines(e, true))
        });
        add("editor.action.copyLinesUpAction", "Copy Line Up", |s| {
            s.edit_text(|e| Some(lines::copy_lines(e, false)))
        });
        add("editor.action.copyLinesDownAction", "Copy Line Down", |s| {
            s.edit_text(|e| Some(lines::copy_lines(e, true)))
        });
        add("editor.action.deleteLines", "Delete Line", |s| {
            s.edit_text(|e| Some(lines::delete_lines(e)))
        });
        add(
            "editor.action.insertLineAfter",
            "Insert Line Below",
            Ide::insert_line_below,
        );
        add("editor.action.insertLineBefore", "Insert Line Above", |s| {
            s.edit_text(|e| Some(lines::insert_above(e)))
        });
        add("editor.action.indentLines", "Indent Line", |s| {
            s.indent_lines(true)
        });
        add("editor.action.outdentLines", "Outdent Line", |s| {
            s.indent_lines(false)
        });
        add("expandLineSelection", "Expand Line Selection", |s| {
            s.edit_text(|e| Some(lines::select_lines(e)))
        });
        add("editor.action.jumpToBracket", "Go to Bracket", |s| {
            s.edit_text(lines::go_to_bracket)
        });
        add(SUGGEST, "Suggest", Ide::suggest);
        add(PARAMETERS, "Show Parameters", Ide::parameter_hints);
        add(HOVER, "Show Hover", Ide::show_hover);
        add(DEFINITION, "Go to Definition", Ide::go_to_definition);
        add(REFERENCES, "Go to References", Ide::find_references);
        add(RENAME, "Rename Symbol", Ide::start_rename_symbol);
        add(FORMAT, "Format Document", Ide::format_document);
        add(BACK, "Go Back", Ide::go_back);
        add("editor.action.toggleWordWrap", "Toggle Word Wrap", |s| {
            s.set_editor(|e| e.word_wrap ^= true)
        });
        add(
            "editor.action.fontZoomIn",
            "Increase Editor Font Size",
            |s| {
                s.set_editor(|e| {
                    e.font_size = (e.font_size + 1.0).min(*EditorConfig::FONT_SIZE.end())
                })
            },
        );
        add(
            "editor.action.fontZoomOut",
            "Decrease Editor Font Size",
            |s| {
                s.set_editor(|e| {
                    e.font_size = (e.font_size - 1.0).max(*EditorConfig::FONT_SIZE.start())
                })
            },
        );
        add(
            "editor.action.fontZoomReset",
            "Reset Editor Font Size",
            |s| s.set_editor(|e| e.font_size = EditorConfig::default().font_size),
        );
        add(
            "workbench.action.toggleFullScreen",
            "Toggle Full Screen",
            |s| s.effects.push(Effect::FullScreen),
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
        add("workbench.view.extensions", "Show Extensions", |s| {
            s.go_to_side(Side::Extensions)
        });
        add("openide.side.extensions", "", |s| {
            s.press_side(Side::Extensions)
        });
        add("workbench.action.focusSideBar", "Focus Side Bar", |s| {
            s.go_to_side(s.side)
        });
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
        add("toggleFindCaseSensitive", "Find: Match Case", |s| {
            s.set_find_option(|o| o.case ^= true)
        });
        add("toggleFindWholeWord", "Find: Whole Word", |s| {
            s.set_find_option(|o| o.word ^= true)
        });
        add("toggleFindRegex", "Find: Regular Expression", |s| {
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
        add("copyFilePath", "Copy Path", Ide::copy_entry_path);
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
            "Open User Settings (JSON)",
            Ide::open_settings_file,
        );
        add(
            "workbench.action.openGlobalKeybindingsFile",
            "Open Keyboard Shortcuts (JSON)",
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
        add("workbench.action.chat.open", "Open Chat", |s| {
            s.right.set_open(true);
            s.effects.push(Effect::Focus("agent/input"));
        });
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
        add("openide.provider.askRemove", "", |s| {
            s.settings.removing = true
        });
        add("openide.provider.keep", "", |s| s.settings.removing = false);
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
            s.saving_all = None;
            s.bulk.asked = None;
            s.moving = None;
            s.scm.discarding.clear();
            s.dismiss_servers();
            s.dismiss_extensions();
            s.forget_package();
        });
        add("openide.lsp.allow", "", |s| s.answer_servers(true));
        add("openide.lsp.deny", "", |s| s.answer_servers(false));
        add(
            "openide.lsp.restart",
            "Restart Language Server",
            Ide::restart_server,
        );
        add("openide.extensions.allow", "", |s| {
            s.answer_extensions(true)
        });
        add("openide.extensions.deny", "", |s| {
            s.answer_extensions(false)
        });
        add(
            "openide.extensions.changeFolder",
            "Change Extension Permission for This Folder",
            Ide::ask_about_extensions,
        );
        add(
            "workbench.action.restartExtensionHost",
            "Restart Extension Host",
            Ide::restart_extensions,
        );
        add(
            "openide.extensions.openSettings",
            "Open Extension Settings File",
            Ide::open_extension_settings,
        );
        add(
            "workbench.extensions.action.installVSIX",
            "Install Extension from VSIX",
            Ide::pick_vsix,
        );
        // They need a row, or answer a question.
        add("openide.extensions.install", "", Ide::install_package);
        add("openide.extensions.enable", "", |s| s.set_enabled(true));
        add("openide.extensions.disable", "", |s| s.set_enabled(false));
        add("openide.extensions.uninstall", "", Ide::ask_uninstall);
        add(
            "openide.extensions.confirmUninstall",
            "",
            Ide::uninstall_extension,
        );
        add("openide.extensions.stop", "", Ide::stop_extensions);
        add("openide.extensions.showLog", "", Ide::show_extension_log);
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
            "workbench.action.togglePanel",
            "Toggle Panel",
            Ide::toggle_panel,
        );
        add(
            "workbench.action.closePanel",
            "Close Panel",
            Ide::close_panel,
        );
        add(problems::SHOW, "Show Problems", Ide::toggle_problems);
        add(output::SHOW, "Toggle Output", Ide::toggle_output);
        add(output::CLEAR, "", Ide::clear_output);
        // The panel's tabs.
        add("openide.panel.problems", "", Ide::show_problems);
        add("openide.panel.output", "", |s| s.show_output(None));
        add("openide.panel.terminal", "", Ide::show_terminals);
        add(
            "editor.action.marker.nextInFiles",
            "Go to Next Problem",
            |s| s.step_problem(true),
        );
        add(
            "editor.action.marker.prevInFiles",
            "Go to Previous Problem",
            |s| s.step_problem(false),
        );
        add(
            "workbench.action.terminal.new",
            "New Terminal",
            Ide::new_terminal,
        );
        add(KILL, "Kill Terminal", Ide::kill_terminal);
        add(COPY, "", Ide::copy_terminal_selection);
        add(PASTE, "", Ide::paste_into_terminal);
        add(FOCUS_EDITOR, "Focus Editor", Ide::focus_editor);
        add(SPLIT, "Split Editor", Ide::split_editor);
        add(FIRST_GROUP, "Focus First Editor Group", |s| {
            s.go_to_group(0)
        });
        add(SECOND_GROUP, "Focus Second Editor Group", |s| {
            match s.groups.split {
                true => s.go_to_group(1),
                false => s.split_editor(),
            }
        });
        add(
            "workbench.action.focusLeftGroup",
            "Focus Left Editor Group",
            |s| s.go_to_group(0),
        );
        add(
            "workbench.action.focusRightGroup",
            "Focus Right Editor Group",
            |s| s.go_to_group(1),
        );
        add(
            "workbench.action.moveEditorToPreviousGroup",
            "Move Editor into Previous Group",
            |s| s.move_front(0),
        );
        add(
            "workbench.action.moveEditorToNextGroup",
            "Move Editor into Next Group",
            |s| s.move_front(1),
        );

        // VS Code's on Windows. The first key of a command is the one that shows.
        for (keys, id) in [
            ("mod+shift+p", "workbench.action.showCommands"),
            ("f1", "workbench.action.showCommands"),
            ("mod+p", "workbench.action.quickOpen"),
            ("mod+,", "workbench.action.openSettings"),
            ("mod+k mod+s", "workbench.action.openGlobalKeybindingsFile"),
            // Files and tabs. Alt+F4 is the window's own.
            ("mod+n", "workbench.action.files.newUntitledFile"),
            ("mod+o", "workbench.action.files.openFile"),
            ("mod+k mod+o", "workbench.action.files.openFolder"),
            ("mod+k f", "workbench.action.closeFolder"),
            ("mod+s", "workbench.action.files.save"),
            ("mod+shift+s", "workbench.action.files.saveAs"),
            ("mod+k s", "workbench.action.files.saveAll"),
            ("mod+k p", "workbench.action.files.copyPathOfActiveFile"),
            (
                "mod+k r",
                "workbench.action.files.revealActiveFileInWindows",
            ),
            ("mod+w", "workbench.action.closeActiveEditor"),
            ("mod+f4", "workbench.action.closeActiveEditor"),
            ("mod+k mod+w", "workbench.action.closeAllEditors"),
            ("mod+k u", "workbench.action.closeUnmodifiedEditors"),
            ("mod+k enter", KEEP),
            ("mod+shift+t", "workbench.action.reopenClosedEditor"),
            ("mod+shift+w", "workbench.action.closeWindow"),
            ("mod+pagedown", "workbench.action.nextEditor"),
            ("mod+tab", "workbench.action.nextEditor"),
            ("mod+pageup", "workbench.action.previousEditor"),
            ("mod+shift+tab", "workbench.action.previousEditor"),
            ("alt+1", "workbench.action.openEditorAtIndex1"),
            ("alt+2", "workbench.action.openEditorAtIndex2"),
            ("alt+3", "workbench.action.openEditorAtIndex3"),
            ("alt+4", "workbench.action.openEditorAtIndex4"),
            ("alt+5", "workbench.action.openEditorAtIndex5"),
            ("alt+6", "workbench.action.openEditorAtIndex6"),
            ("alt+7", "workbench.action.openEditorAtIndex7"),
            ("alt+8", "workbench.action.openEditorAtIndex8"),
            ("alt+9", "workbench.action.openEditorAtIndex9"),
            ("alt+0", "workbench.action.lastEditorInGroup"),
            // The parts of the window.
            ("mod+b", "workbench.action.toggleSidebarVisibility"),
            ("mod+alt+b", "workbench.action.toggleAuxiliaryBar"),
            ("mod+j", "workbench.action.togglePanel"),
            ("mod+`", TOGGLE_TERMINAL),
            ("mod+shift+`", "workbench.action.terminal.new"),
            ("mod+shift+c", COPY),
            ("mod+shift+v", PASTE),
            ("mod+shift+e", "workbench.view.explorer"),
            ("mod+shift+f", "workbench.action.findInFiles"),
            ("mod+shift+h", "workbench.action.replaceInFiles"),
            ("mod+shift+g", "workbench.view.scm"),
            ("mod+shift+x", "workbench.view.extensions"),
            ("mod+shift+m", problems::SHOW),
            ("mod+shift+u", output::SHOW),
            ("mod+0", "workbench.action.focusSideBar"),
            ("mod+1", FIRST_GROUP),
            ("mod+2", SECOND_GROUP),
            ("mod+\\", SPLIT),
            ("mod+k mod+left", "workbench.action.focusLeftGroup"),
            ("mod+k mod+right", "workbench.action.focusRightGroup"),
            ("mod+alt+left", "workbench.action.moveEditorToPreviousGroup"),
            ("mod+alt+right", "workbench.action.moveEditorToNextGroup"),
            ("mod+alt+i", "workbench.action.chat.open"),
            ("alt+z", "editor.action.toggleWordWrap"),
            ("mod+=", "editor.action.fontZoomIn"),
            // Also that of the number pad, and Ctrl+Shift+=.
            ("mod+plus", "editor.action.fontZoomIn"),
            ("mod+-", "editor.action.fontZoomOut"),
            ("mod+shift+-", "editor.action.fontZoomOut"),
            ("mod+numpad0", "editor.action.fontZoomReset"),
            ("f11", "workbench.action.toggleFullScreen"),
            // Finding.
            ("mod+g", "workbench.action.gotoLine"),
            ("mod+f", "actions.find"),
            ("mod+h", "editor.action.startFindReplaceAction"),
            ("f3", "editor.action.nextMatchFindAction"),
            ("shift+f3", "editor.action.previousMatchFindAction"),
            ("f8", "editor.action.marker.nextInFiles"),
            ("shift+f8", "editor.action.marker.prevInFiles"),
            ("f12", DEFINITION),
            ("shift+f12", REFERENCES),
            ("alt+left", BACK),
            ("alt+c", "toggleFindCaseSensitive"),
            ("alt+w", "toggleFindWholeWord"),
            ("alt+r", "toggleFindRegex"),
            // Editing.
            ("ctrl+space", SUGGEST),
            ("ctrl+shift+space", PARAMETERS),
            ("mod+k mod+i", HOVER),
            ("mod+i", "openide.inlineEdit.start"),
            ("mod+/", "editor.action.commentLine"),
            ("shift+alt+a", "editor.action.blockComment"),
            ("alt+up", "editor.action.moveLinesUpAction"),
            ("alt+down", "editor.action.moveLinesDownAction"),
            ("shift+alt+up", "editor.action.copyLinesUpAction"),
            ("shift+alt+down", "editor.action.copyLinesDownAction"),
            ("mod+shift+k", "editor.action.deleteLines"),
            ("mod+enter", "editor.action.insertLineAfter"),
            ("mod+shift+enter", "editor.action.insertLineBefore"),
            ("mod+]", "editor.action.indentLines"),
            ("mod+[", "editor.action.outdentLines"),
            ("mod+l", "expandLineSelection"),
            ("mod+shift+\\", "editor.action.jumpToBracket"),
            ("shift+alt+f", FORMAT),
            // The file tree.
            ("f2", "renameFile"),
            ("delete", "deleteFile"),
            ("mod+c", "filesExplorer.copy"),
            ("mod+v", "filesExplorer.paste"),
            ("shift+alt+c", "copyFilePath"),
            // In the editor.
            ("f2", RENAME),
        ] {
            c.bind(keys, id);
        }
        // In a shell it goes to the end of the line.
        c.bind("mod+e", "workbench.action.quickOpen");
        c.keys.last_mut().expect("just bound").shells = true;
        for (keys, id) in [
            ("mod+z", "undo"),
            ("mod+y", "redo"),
            ("mod+x", "editor.action.clipboardCutAction"),
            ("mod+c", "editor.action.clipboardCopyAction"),
            ("mod+v", "editor.action.clipboardPasteAction"),
            ("mod+a", "editor.action.selectAll"),
        ] {
            c.bind(keys, id);
            c.keys.last_mut().expect("just bound").shown = true;
        }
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

    /// `keys` as `chord::Keys` reads them: "mod+shift+p" or "mod+k mod+s", where `mod` is Ctrl, or
    /// Cmd on a Mac. Panics if they are bound already, or are a step of what is, to a command that
    /// applies in one of the same places.
    pub fn bind(&mut self, keys: &'static str, id: &'static str) {
        let bound = Bound::new(keys.to_owned(), id).expect("the app's own keys can be read");
        let taken = (self.keys.iter()).any(|b| b.keys.overlaps(&bound.keys) && clash(id, b.id));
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
        self.keys.iter().find(|b| b.text == keys).map(|b| b.id)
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
        (users.next().or_else(|| defaults.find(|b| !self.hidden(b)))).map(|b| b.text.as_str())
    }

    /// Whether the user's keys take this default one in every place where its command applies. One
    /// that is a first step takes all chords that begin with it, and a chord takes its first step.
    fn hidden(&self, default: &Bound) -> bool {
        let same = |b: &&Bound| b.keys.overlaps(&default.keys);
        let taken: Vec<_> = self.user.iter().filter(same).collect();
        let mut places = PLACES.iter().filter(|&&p| default.works(p));
        places.all(|&p| taken.iter().any(|b| b.works(p)))
    }

    /// What this key does in `place`, after `first` if that was the first step of two. The user's
    /// keys come first, then the defaults.
    pub fn press(&self, first: Option<&Step>, ev: &KeyEvent, tx: &Tx, place: Place) -> Press {
        let hit = |b: &&Bound| {
            !b.shown && b.works(place) && b.keys.next(first).is_some_and(|s| s.matches(ev, tx))
        };
        // Both lists hold no approval; this is for the day when one gets in.
        let mut users = (self.user.iter()).filter(|b| self.bindable(b.id).is_some() && hit(b));
        let mut defaults = self.keys.iter().filter(|b| !approves(b.id) && hit(b));
        match users.next().or_else(|| defaults.next()) {
            Some(b) if first.is_none() && b.keys.second.is_some() => Press::Wait(b.keys.first),
            Some(b) => Press::Run(b.id),
            None => Press::Nothing,
        }
    }

    /// The command that this key alone runs in `place`.
    #[cfg(test)]
    pub fn for_event(&self, ev: &KeyEvent, tx: &Tx, place: Place) -> Option<&'static str> {
        match self.press(None, ev, tx, place) {
            Press::Run(id) => Some(id),
            _ => None,
        }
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
    Keys::parse(keys).map_or_else(|| keys.to_owned(), |k| k.label())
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
        for id in [
            "openide.agent.allow",
            "openide.agent.allowSession",
            "openide.lsp.allow",
            "openide.lsp.deny",
            "openide.extensions.allow",
            "openide.extensions.deny",
            "openide.extensions.install",
            "openide.extensions.enable",
        ] {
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

    /// The keys that VS Code has on Windows for what this app can do.
    #[test]
    fn default_keys_are_vs_codes() {
        let commands = Commands::default_set();
        let table = [
            ("mod+shift+p", "workbench.action.showCommands"),
            ("f1", "workbench.action.showCommands"),
            ("mod+p", "workbench.action.quickOpen"),
            ("mod+e", "workbench.action.quickOpen"),
            ("mod+,", "workbench.action.openSettings"),
            ("mod+k mod+s", "workbench.action.openGlobalKeybindingsFile"),
            ("mod+w", "workbench.action.closeActiveEditor"),
            ("mod+f4", "workbench.action.closeActiveEditor"),
            ("mod+k mod+w", "workbench.action.closeAllEditors"),
            ("mod+k u", "workbench.action.closeUnmodifiedEditors"),
            ("mod+k enter", "workbench.action.keepEditor"),
            ("mod+shift+t", "workbench.action.reopenClosedEditor"),
            ("mod+k f", "workbench.action.closeFolder"),
            ("mod+shift+w", "workbench.action.closeWindow"),
            ("mod+n", "workbench.action.files.newUntitledFile"),
            ("mod+o", "workbench.action.files.openFile"),
            ("mod+k mod+o", "workbench.action.files.openFolder"),
            ("mod+s", "workbench.action.files.save"),
            ("mod+shift+s", "workbench.action.files.saveAs"),
            ("mod+k s", "workbench.action.files.saveAll"),
            ("mod+k p", "workbench.action.files.copyPathOfActiveFile"),
            (
                "mod+k r",
                "workbench.action.files.revealActiveFileInWindows",
            ),
            ("mod+b", "workbench.action.toggleSidebarVisibility"),
            ("mod+alt+b", "workbench.action.toggleAuxiliaryBar"),
            ("mod+j", "workbench.action.togglePanel"),
            ("mod+`", TOGGLE_TERMINAL),
            ("mod+shift+`", "workbench.action.terminal.new"),
            ("mod+shift+c", COPY),
            ("mod+shift+v", PASTE),
            ("mod+shift+e", "workbench.view.explorer"),
            ("mod+shift+f", "workbench.action.findInFiles"),
            ("mod+shift+h", "workbench.action.replaceInFiles"),
            ("mod+shift+g", "workbench.view.scm"),
            ("mod+shift+x", "workbench.view.extensions"),
            ("mod+shift+m", "workbench.actions.view.problems"),
            ("mod+shift+u", "workbench.action.output.toggleOutput"),
            ("mod+alt+i", "workbench.action.chat.open"),
            ("alt+z", "editor.action.toggleWordWrap"),
            ("mod+=", "editor.action.fontZoomIn"),
            ("mod+plus", "editor.action.fontZoomIn"),
            ("mod+-", "editor.action.fontZoomOut"),
            ("mod+shift+-", "editor.action.fontZoomOut"),
            ("mod+numpad0", "editor.action.fontZoomReset"),
            ("f11", "workbench.action.toggleFullScreen"),
            ("mod+g", "workbench.action.gotoLine"),
            ("mod+tab", "workbench.action.nextEditor"),
            ("mod+shift+tab", "workbench.action.previousEditor"),
            ("mod+pagedown", "workbench.action.nextEditor"),
            ("mod+pageup", "workbench.action.previousEditor"),
            ("alt+1", "workbench.action.openEditorAtIndex1"),
            ("alt+2", "workbench.action.openEditorAtIndex2"),
            ("alt+3", "workbench.action.openEditorAtIndex3"),
            ("alt+4", "workbench.action.openEditorAtIndex4"),
            ("alt+5", "workbench.action.openEditorAtIndex5"),
            ("alt+6", "workbench.action.openEditorAtIndex6"),
            ("alt+7", "workbench.action.openEditorAtIndex7"),
            ("alt+8", "workbench.action.openEditorAtIndex8"),
            ("alt+9", "workbench.action.openEditorAtIndex9"),
            ("alt+0", "workbench.action.lastEditorInGroup"),
            ("mod+0", "workbench.action.focusSideBar"),
            ("mod+1", "workbench.action.focusFirstEditorGroup"),
            ("mod+2", "workbench.action.focusSecondEditorGroup"),
            ("mod+\\", "workbench.action.splitEditor"),
            ("mod+k mod+left", "workbench.action.focusLeftGroup"),
            ("mod+k mod+right", "workbench.action.focusRightGroup"),
            ("mod+alt+left", "workbench.action.moveEditorToPreviousGroup"),
            ("mod+alt+right", "workbench.action.moveEditorToNextGroup"),
            ("mod+f", "actions.find"),
            ("mod+h", "editor.action.startFindReplaceAction"),
            ("f3", "editor.action.nextMatchFindAction"),
            ("shift+f3", "editor.action.previousMatchFindAction"),
            ("f8", "editor.action.marker.nextInFiles"),
            ("shift+f8", "editor.action.marker.prevInFiles"),
            ("alt+c", "toggleFindCaseSensitive"),
            ("alt+w", "toggleFindWholeWord"),
            ("alt+r", "toggleFindRegex"),
            ("ctrl+space", SUGGEST),
            ("ctrl+shift+space", PARAMETERS),
            ("mod+k mod+i", "editor.action.showHover"),
            ("f12", "editor.action.revealDefinition"),
            ("shift+f12", "editor.action.goToReferences"),
            ("alt+left", "workbench.action.navigateBack"),
            ("mod+i", "openide.inlineEdit.start"),
            ("mod+/", "editor.action.commentLine"),
            ("shift+alt+a", "editor.action.blockComment"),
            ("alt+up", "editor.action.moveLinesUpAction"),
            ("alt+down", "editor.action.moveLinesDownAction"),
            ("shift+alt+up", "editor.action.copyLinesUpAction"),
            ("shift+alt+down", "editor.action.copyLinesDownAction"),
            ("mod+shift+k", "editor.action.deleteLines"),
            ("mod+enter", "editor.action.insertLineAfter"),
            ("mod+shift+enter", "editor.action.insertLineBefore"),
            ("mod+]", "editor.action.indentLines"),
            ("mod+[", "editor.action.outdentLines"),
            ("mod+l", "expandLineSelection"),
            ("mod+shift+\\", "editor.action.jumpToBracket"),
            ("mod+z", "undo"),
            ("mod+y", "redo"),
            ("mod+x", "editor.action.clipboardCutAction"),
            ("mod+a", "editor.action.selectAll"),
            ("shift+alt+f", "editor.action.formatDocument"),
            ("delete", "deleteFile"),
            ("shift+alt+c", "copyFilePath"),
        ];
        for (keys, id) in table {
            assert_eq!(commands.for_keys(keys), Some(id), "{keys}");
        }
        // One key for two places.
        let twice = [
            (
                "mod+c",
                ["filesExplorer.copy", "editor.action.clipboardCopyAction"],
            ),
            (
                "mod+v",
                ["filesExplorer.paste", "editor.action.clipboardPasteAction"],
            ),
            ("f2", ["renameFile", "editor.action.rename"]),
        ];
        for (keys, ids) in twice {
            let bound = commands.keys.iter().filter(|b| b.text == keys);
            assert_eq!(bound.map(|b| b.id).collect::<Vec<_>>(), ids);
        }
        // And there is no other default.
        for b in &commands.keys {
            let known = table.contains(&(b.text.as_str(), b.id))
                || twice
                    .iter()
                    .any(|(keys, ids)| b.text == *keys && ids.contains(&b.id));
            assert!(known, "{} {}", b.text, b.id);
        }
        // Menus and the palette show the first.
        for (id, keys) in [
            ("workbench.action.showCommands", "mod+shift+p"),
            ("workbench.action.closeActiveEditor", "mod+w"),
            ("workbench.action.quickOpen", "mod+p"),
            ("workbench.action.nextEditor", "mod+pagedown"),
            ("editor.action.fontZoomIn", "mod+="),
            ("undo", "mod+z"),
            ("editor.action.clipboardCopyAction", "mod+c"),
        ] {
            assert_eq!(commands.keys_for(id), Some(keys));
        }
        // Kept for what is still to come. They do nothing, also as a step.
        for keys in [
            "alt+f12",
            "ctrl+.",
            "ctrl+k ctrl+f",
            "ctrl+3",
            "f5",
            "f9",
            "alt+right",
        ] {
            let kept = Keys::parse(keys).unwrap();
            assert!(
                !commands.keys.iter().any(|b| b.keys.overlaps(&kept)),
                "{keys}"
            );
        }
    }

    /// The shell goes to the end of the line with it.
    #[test]
    fn ctrl_e_goes_to_a_file_but_not_in_a_terminal() {
        let commands = Commands::default_set();
        let e = event(rune::Key::Command('e'), CTRL);
        for place in PLACES {
            let want = (place != Place::Terminal).then_some("workbench.action.quickOpen");
            assert_eq!(commands.for_event(&e, &Tx::default(), place), want);
        }
    }

    #[test]
    fn a_users_ctrl_e_works_in_a_terminal() {
        let mut commands = Commands::default_set();
        let e = event(rune::Key::Command('e'), CTRL);
        for keys in ["mod+e", "ctrl+e"] {
            commands.set_user_keys(vec![(keys.into(), TOGGLE_TERMINAL)]);
            let got = commands.for_event(&e, &Tx::default(), Place::Terminal);
            assert_eq!(got, Some(TOGGLE_TERMINAL), "{keys}");
        }
    }

    /// Their keys are shown, and pressed they go to the field, whichever it is.
    #[test]
    fn a_field_keeps_its_own_keys() {
        let commands = Commands::default_set();
        for key in ['z', 'y', 'x', 'c', 'v', 'a'] {
            for place in [
                Place::Editor,
                Place::Find,
                Place::Terminal,
                Place::Elsewhere,
            ] {
                let ev = event(rune::Key::Command(key), CTRL);
                assert_eq!(
                    commands.for_event(&ev, &Tx::default(), place),
                    None,
                    "{key}"
                );
            }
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
            let few = [
                TOGGLE_TERMINAL,
                FOCUS_EDITOR,
                FIRST_GROUP,
                SECOND_GROUP,
                "workbench.action.showCommands",
                "workbench.action.quickOpen",
                "workbench.action.terminal.new",
                "workbench.action.togglePanel",
                "workbench.action.toggleSidebarVisibility",
                "workbench.view.explorer",
                "workbench.action.findInFiles",
                "workbench.view.scm",
                "workbench.view.extensions",
                "workbench.action.nextEditor",
                "workbench.action.previousEditor",
            ]
            .contains(&id);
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
