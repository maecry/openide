//! The menus at the top of the window, and what the window is about beside them.

use rune::{Chord, El, Key, KeyEvent, Mods, Span, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Menu, MenuItem, Menubar, MenubarMenu};

use crate::agent_panel::visible;
use crate::app::{EDITOR, Ide, Overlay, name, run_command};
use crate::commands::{BACK, DEFINITION, REFERENCES, SPLIT, chord_label, edits, is_field};
use crate::terminal_view::KILL;
use crate::{output, problems, scm_view};

pub const BAR: &str = "menu/bar";
/// Between two groups of rows.
const LINE: &str = "";

struct Entry {
    key: &'static str,
    label: &'static str,
    /// With Alt it opens the menu.
    letter: char,
    /// Ids of commands with a title, or `LINE`.
    rows: &'static [&'static str],
}

/// In VS Code's order. What it has and this app does not is left out.
const MENUS: [Entry; 7] = [
    Entry {
        key: "menu/file",
        label: "File",
        letter: 'f',
        rows: &[
            "workbench.action.files.newUntitledFile",
            "explorer.newFile",
            LINE,
            "workbench.action.files.openFile",
            "workbench.action.files.openFolder",
            LINE,
            "workbench.action.files.save",
            "workbench.action.files.saveAs",
            "workbench.action.files.saveAll",
            LINE,
            "workbench.action.openSettings",
            "workbench.action.openSettingsJson",
            "workbench.action.openGlobalKeybindingsFile",
            LINE,
            "workbench.action.files.revert",
            "workbench.action.closeActiveEditor",
            "workbench.action.closeAllEditors",
            "workbench.action.closeFolder",
            "workbench.action.closeWindow",
        ],
    },
    Entry {
        key: "menu/edit",
        label: "Edit",
        letter: 'e',
        rows: &[
            "undo",
            "redo",
            LINE,
            "editor.action.clipboardCutAction",
            "editor.action.clipboardCopyAction",
            "editor.action.clipboardPasteAction",
            LINE,
            "actions.find",
            "editor.action.startFindReplaceAction",
            LINE,
            "workbench.action.findInFiles",
            "workbench.action.replaceInFiles",
            LINE,
            "editor.action.commentLine",
            "editor.action.blockComment",
        ],
    },
    Entry {
        key: "menu/selection",
        label: "Selection",
        letter: 's',
        rows: &[
            "editor.action.selectAll",
            "expandLineSelection",
            LINE,
            "editor.action.copyLinesUpAction",
            "editor.action.copyLinesDownAction",
            "editor.action.moveLinesUpAction",
            "editor.action.moveLinesDownAction",
            LINE,
            "openide.inlineEdit.start",
        ],
    },
    Entry {
        key: "menu/view",
        label: "View",
        letter: 'v',
        rows: &[
            "workbench.action.showCommands",
            LINE,
            "workbench.action.toggleFullScreen",
            "workbench.action.toggleSidebarVisibility",
            "workbench.action.toggleAuxiliaryBar",
            "workbench.action.togglePanel",
            SPLIT,
            LINE,
            "editor.action.fontZoomIn",
            "editor.action.fontZoomOut",
            "editor.action.fontZoomReset",
            LINE,
            "workbench.view.explorer",
            "workbench.action.findInFiles",
            "workbench.view.scm",
            "workbench.view.extensions",
            "workbench.action.chat.open",
            LINE,
            problems::SHOW,
            output::SHOW,
            "workbench.action.terminal.toggleTerminal",
            LINE,
            "editor.action.toggleWordWrap",
            LINE,
            "openide.follow.toggle",
            "openide.follow.showChanges",
        ],
    },
    Entry {
        key: "menu/go",
        label: "Go",
        letter: 'g',
        rows: &[
            BACK,
            LINE,
            "workbench.action.nextEditor",
            "workbench.action.previousEditor",
            LINE,
            "workbench.action.quickOpen",
            LINE,
            DEFINITION,
            REFERENCES,
            LINE,
            "workbench.action.gotoLine",
            "editor.action.jumpToBracket",
            LINE,
            "editor.action.marker.nextInFiles",
            "editor.action.marker.prevInFiles",
        ],
    },
    Entry {
        key: "menu/terminal",
        label: "Terminal",
        letter: 't',
        rows: &["workbench.action.terminal.new", KILL],
    },
    Entry {
        key: "menu/help",
        label: "Help",
        letter: 'h',
        rows: &["workbench.action.showCommands"],
    },
];

/// Whether there is what the command is for. One that is not named here says so itself.
pub fn enabled(s: &Ide, id: &str) -> bool {
    match id {
        "workbench.action.files.save"
        | "workbench.action.files.saveAs"
        | "workbench.action.files.revert"
        | "actions.find"
        | "editor.action.startFindReplaceAction"
        | "openide.inlineEdit.start"
        | "workbench.action.gotoLine" => s.active.is_some(),
        // Also from an empty group.
        "workbench.action.files.saveAll"
        | "workbench.action.closeAllEditors"
        | "workbench.action.nextEditor"
        | "workbench.action.previousEditor" => !s.docs.is_empty(),
        "explorer.newFile" | "workbench.action.quickOpen" | "workbench.action.closeFolder" => {
            s.folder.is_some()
        }
        SPLIT => s.active.is_some() && !s.groups.split,
        // Also an empty group.
        "workbench.action.closeActiveEditor" => s.active.is_some() || s.groups.split,
        DEFINITION | REFERENCES => s.active.is_some(),
        BACK => !s.places_back.is_empty(),
        KILL => !s.terminals.is_empty(),
        "editor.action.marker.nextInFiles" | "editor.action.marker.prevInFiles" => {
            !s.problems.tree.is_empty()
        }
        _ if edits(id) => s.active.is_some(),
        // For the field that had the keyboard.
        _ if is_field(id) => s.active.is_some() || s.back != EDITOR,
        _ => true,
    }
}

/// The user opened a menu, went on to another, or closed the one that was open.
fn on_open(s: &mut Ide, menu: Option<&str>, tx: &mut Tx) {
    let menu = menu.and_then(|key| MENUS.iter().find(|m| m.key == key));
    s.note_back(tx);
    // The menu takes the keyboard next, and the tree would take the name.
    s.drop_typed_name();
    match (menu, &s.overlay) {
        (Some(menu), Overlay::None | Overlay::Menu(_)) => s.overlay = Overlay::Menu(menu.key),
        (None, Overlay::Menu(_)) => s.overlay = Overlay::None,
        _ => {}
    }
}

/// What gets the keyboard when a menu closes.
fn back(s: &Ide) -> &str {
    match (&s.back_at, s.back) {
        (Some(key), _) => key,
        // As `Effect::Focus` has it.
        (None, EDITOR) if s.scm.shown.is_some() => scm_view::CLOSE,
        (None, back) => s.editor_key(back),
    }
}

/// F10, and Alt with the letter of a menu. Rune asks here only for what neither `app::on_key` nor
/// the element with the keyboard took, so a chord, a user's key and a terminal come first.
///
/// `Menubar` has keys of its own, but gives the keyboard back to the first element with the key of the
/// one that had it: "input", which every field has.
fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let menu = if ev.key == Key::Function(10) && ev.mods == Mods::NONE {
        let open = matches!(s.overlay, Overlay::Menu(_));
        (!open).then_some(&MENUS[0])
    } else {
        let alt = |m: &&Entry| {
            let chord = Chord::parse(&format!("alt+{}", m.letter));
            chord.is_ok_and(|c| c.matches_tx(ev, tx))
        };
        let Some(menu) = MENUS.iter().find(alt) else {
            return false;
        };
        Some(menu)
    };
    if tx.key_repeat() {
        return true;
    }
    on_open(s, menu.map(|m| m.key), tx);
    match menu {
        Some(menu) => tx.focus_when_shown(format!("{}-menu", menu.key), true),
        None => tx.focus(back(s), false),
    }
    true
}

/// A menu's name, with a line below the letter that opens it while Alt shows these.
fn trigger(entry: &Entry, open: bool, k: &Kit) -> El {
    let (label, letter) = (entry.label, entry.letter);
    Button::new(label)
        .label_with(move |font, color| {
            let at = label.to_lowercase().find(letter);
            let at = at.filter(|_| rune::runtime::keyboard_cues_visible());
            let line = at.map(|at| Span::new(at, at + 1).underline(color));
            text(label)
                .font(font)
                .color(color)
                .spans(Vec::from_iter(line))
        })
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .expanded(open)
        .build(k)
        .key(entry.key)
}

fn menu(s: &Ide, entry: &Entry) -> Menu {
    let menu = Menu::new(entry.key).min_width(240.0);
    entry.rows.iter().fold(menu, |menu, &id| {
        if id == LINE {
            return menu.separator();
        }
        let mut item = MenuItem::new(s.commands.title(id))
            .key(format!("menu/{id}"))
            .aria_disabled(!enabled(s, id))
            .on_select_tx(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx));
        if let Some(keys) = s.commands.keys_for(id) {
            item = item.shortcut(chord_label(keys));
        }
        menu.item(item)
    })
}

/// "main.rs — demo".
fn title(s: &Ide) -> String {
    let doc = s.active_doc().map(|d| visible(&name(&d.path)));
    let folder = s.folder.as_deref().map(|f| visible(&name(f)));
    let parts: Vec<_> = doc.into_iter().chain(folder).collect();
    parts.join(" — ")
}

pub fn view(s: &Ide, k: &Kit, layer: &mut Vec<El>) -> El {
    let open = match s.overlay {
        Overlay::Menu(key) => Some(key),
        _ => None,
    };
    let menus = MENUS
        .iter()
        .map(|m| MenubarMenu::new(m.label, menu(s, m)).trigger(trigger(m, open == Some(m.key), k)));
    let bar = Menubar::new(BAR)
        .label("Menu bar")
        .menus(menus)
        .open(open)
        .on_open_change_tx(on_open)
        .focus_return(back(s))
        .alt_activation(false)
        .build(k, layer)
        .on_menu_bar_key(on_key);
    // Another overlay has the window for itself.
    let other = s.menu.is_some() || !matches!(s.overlay, Overlay::None | Overlay::Menu(_));
    let bar = row().child(if other { bar.inert() } else { bar });
    let title = text(title(s))
        .key("menu/title")
        .font(k.ty.small)
        .color(k.c.text_muted)
        .truncate()
        .shrink();
    row()
        .key("menu/top")
        .w_full()
        .h(30.0)
        .px(6.0)
        .gap(12.0)
        .center_y()
        .child(bar)
        .child(row().grow(1.0).min_w(0.0).center().child(title))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Commands, Place, applies};
    use crate::testing::{Fixture, click, place, window};
    use rune::Runtime;
    use std::fs;

    fn press(rt: &mut Runtime<Ide>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(0.3);
    }

    fn editing(files: &[&str]) -> (Fixture, Runtime<Ide>) {
        let mut f = Fixture::new(files);
        let path = f.path(files[0]);
        f.ide.open_for_user(&path);
        let ide = std::mem::replace(&mut f.ide, Ide::new(path.with_file_name("no.json")));
        let mut rt = window(ide);
        rt.hooks.on_key_capture = Some(crate::app::on_key);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        (f, rt)
    }

    fn open(rt: &mut Runtime<Ide>, key: &'static str) {
        click(rt, key);
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::Menu(k) if k == key));
    }

    #[test]
    fn menus_list_only_real_commands() {
        let commands = Commands::default_set();
        for menu in &MENUS {
            for &id in menu.rows.iter().filter(|id| **id != LINE) {
                // It is there, has a title, and approves nothing.
                assert_eq!(commands.bindable(id), Some(id), "{id}");
                assert!(!id.starts_with("openide.agent.allow"), "{id}");
                assert!(!id.starts_with("openide.lsp."), "{id}");
                assert!(!id.starts_with("openide.extensions."), "{id}");
                assert!(!id.to_lowercase().contains("confirm"), "{id}");
                // Not one of the file tree or a terminal only: a menu is for all of the window.
                let places = [Place::Elsewhere, Place::Editor];
                assert!(places.iter().any(|p| applies(id, *p)), "{id}");
            }
        }
        // As the window has them.
        let mut rt = window(Fixture::new(&[]).ide);
        for menu in &MENUS {
            click(&mut rt, menu.key);
            rt.frame(0.3);
            for id in menu.rows.iter().filter(|id| **id != LINE) {
                assert!(rt.find(&format!("menu/{id}")).is_some(), "{id}");
            }
            press(&mut rt, Key::Escape, Mods::NONE);
            assert!(matches!(rt.state.overlay, Overlay::None));
        }
    }

    #[test]
    fn a_menu_row_runs_its_command() {
        let (f, mut rt) = editing(&["a.txt"]);
        press(&mut rt, Key::Text("new ".into()), Mods::NONE);
        assert!(rt.state.docs[0].dirty());
        open(&mut rt, "menu/file");
        click(&mut rt, "menu/workbench.action.files.save");
        assert!(matches!(rt.state.overlay, Overlay::None));
        let written = fs::read_to_string(f.path("a.txt")).unwrap();
        assert!(written.contains("new "), "{written}");
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn a_menu_shows_the_users_key() {
        let mut f = Fixture::new(&["a.txt"]);
        let keys = r#"[{"key": "ctrl+alt+f9", "command": "workbench.action.files.save"}]"#;
        fs::write(f.ide.keys_path(), keys).unwrap();
        f.ide.load_keys();
        let mut rt = window(f.ide);
        open(&mut rt, "menu/file");
        let row = |id: &str| {
            let all = rt.elements();
            let row = all.iter().find(|e| e.key.as_deref() == Some(id)).unwrap();
            let texts = all.iter().filter(|e| e.path.starts_with(&row.path));
            texts.filter_map(|e| e.text.clone()).collect::<Vec<_>>()
        };
        let save = row("menu/workbench.action.files.save");
        assert!(save.contains(&chord_label("ctrl+alt+f9")), "{save:?}");
        let as_new = row("menu/workbench.action.files.saveAs");
        assert!(as_new.contains(&chord_label("mod+shift+s")), "{as_new:?}");
    }

    #[test]
    fn a_row_without_its_document_does_nothing() {
        let mut rt = window(Fixture::new(&["a.txt"]).ide);
        open(&mut rt, "menu/file");
        click(&mut rt, "menu/workbench.action.files.save");
        assert!(matches!(rt.state.overlay, Overlay::Menu(_)));
        click(&mut rt, "menu/workbench.action.files.newUntitledFile");
        assert_eq!(rt.state.docs.len(), 1);
    }

    #[test]
    fn a_closed_menu_gives_the_keyboard_back() {
        let (_f, mut rt) = editing(&["a.txt"]);
        for (key, at) in [
            ("editor/code", Place::Editor),
            ("explorer/tree", Place::Explorer),
        ] {
            for escape in [true, false] {
                rt.update(|_, tx| tx.focus(key, false));
                assert_eq!(place(&mut rt), at);
                open(&mut rt, "menu/view");
                assert_eq!(place(&mut rt), Place::Elsewhere);
                match escape {
                    true => press(&mut rt, Key::Escape, Mods::NONE),
                    false => {
                        rt.pointer_down(900.0, 500.0);
                        rt.pointer_up(900.0, 500.0);
                        rt.frame(0.3);
                    }
                }
                assert!(matches!(rt.state.overlay, Overlay::None));
                assert_eq!(place(&mut rt), at, "{escape}");
            }
        }
        // To a field that no command keeps the keyboard in.
        rt.update(|s, tx| run_command(s, "workbench.action.findInFiles", tx));
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus("search/include", false));
        rt.frame(0.3);
        open(&mut rt, "menu/view");
        press(&mut rt, Key::Escape, Mods::NONE);
        rt.update(|_, tx| assert!(tx.focus_within("search/include")));
        // The side bar closes with the keyboard in it.
        open(&mut rt, "menu/view");
        click(&mut rt, "menu/workbench.action.toggleSidebarVisibility");
        assert!(!rt.state.sidebar.is_open());
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn a_menu_opens_with_alt_but_not_over_a_question() {
        let (_f, mut rt) = editing(&["a.txt"]);
        let alt = Mods {
            alt: true,
            ..Mods::NONE
        };
        press(&mut rt, Key::Text("f".into()), alt);
        assert!(matches!(rt.state.overlay, Overlay::Menu("menu/file")));
        press(&mut rt, Key::Escape, Mods::NONE);
        assert_eq!(place(&mut rt), Place::Editor);

        press(&mut rt, Key::Text("x".into()), Mods::NONE);
        rt.update(|s, tx| run_command(s, "workbench.action.closeActiveEditor", tx));
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        press(&mut rt, Key::Text("f".into()), alt);
        press(&mut rt, F10, Mods::NONE);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        // A click beside the question ends it, and opens nothing.
        click(&mut rt, "menu/file");
        assert!(matches!(rt.state.overlay, Overlay::None));
    }

    const ALT: Mods = Mods {
        alt: true,
        ..Mods::NONE
    };
    const F10: Key = Key::Function(10);

    fn within(rt: &mut Runtime<Ide>, key: &str) -> bool {
        let is = std::cell::Cell::new(false);
        rt.update(|_, tx| is.set(tx.focus_within(key)));
        is.get()
    }

    /// A press and a release of Alt alone.
    fn tap_alt(rt: &mut Runtime<Ide>) {
        for pressed in [true, false] {
            let modifier = rune::Modifier::AltLeft;
            let mods = if pressed { ALT } else { Mods::NONE };
            press(rt, Key::Modifier { modifier, pressed }, mods);
        }
    }

    #[test]
    fn typing_goes_on_in_the_field_that_a_menu_was_opened_from() {
        type Step = fn(&mut Runtime<Ide>);
        let f10: Step = |rt| press(rt, F10, Mods::NONE);
        let escape: Step = |rt| press(rt, Key::Escape, Mods::NONE);
        let letter: Step = |rt| press(rt, Key::Text("v".into()), ALT);
        let mouse: Step = |rt| open(rt, "menu/view");
        for (i, steps) in [
            [tap_alt as Step, tap_alt as Step],
            [f10, f10],
            [f10, escape],
            [letter, escape],
            [letter, f10],
            [mouse, f10],
        ]
        .iter()
        .enumerate()
        {
            let (_f, mut rt) = editing(&["a.txt"]);
            rt.update(|s, tx| {
                s.show_side(crate::app::Side::Search);
                tx.focus("agent/input", false);
            });
            rt.frame(0.3);
            assert!(within(&mut rt, "agent/input"));
            for step in steps {
                step(&mut rt);
            }
            assert!(!rt.state.has_overlay(), "{i}");
            assert!(within(&mut rt, "agent/input"), "{i}");
            press(&mut rt, Key::Text("hello".into()), Mods::NONE);
            assert_eq!(rt.state.agent.input.text, "hello", "{i}");
            assert!(!rt.state.docs[0].dirty(), "{i}");
        }
    }

    #[test]
    fn f10_and_alt_with_a_letter_open_menus() {
        let (_f, mut rt) = editing(&["a.txt"]);
        let shown = |rt: &Runtime<Ide>| match rt.state.overlay {
            Overlay::Menu(key) => key,
            _ => "",
        };
        press(&mut rt, F10, Mods::NONE);
        assert_eq!(shown(&rt), "menu/file");
        press(&mut rt, Key::Text("g".into()), ALT);
        assert_eq!(shown(&rt), "menu/go");
        press(&mut rt, F10, Mods::NONE);
        assert_eq!(place(&mut rt), Place::Editor);
        // Typed with AltGr, and no letter of a menu.
        let alt_gr = Mods {
            ctrl: true,
            cmd: true,
            ..ALT
        };
        press(&mut rt, Key::Text("f".into()), alt_gr);
        press(&mut rt, Key::Text("j".into()), ALT);
        press(&mut rt, F10, Mods::SHIFT);
        assert_eq!(shown(&rt), "");
        // The second key of a chord.
        let ctrl = Mods {
            ctrl: true,
            cmd: true,
            ..Mods::NONE
        };
        for (key, mods) in [(F10, Mods::NONE), (Key::Text("f".into()), ALT)] {
            press(&mut rt, Key::Command('k'), ctrl);
            assert!(rt.state.chord.first().is_some());
            press(&mut rt, key, mods);
            assert_eq!(shown(&rt), "");
        }
        // The user's own key comes first.
        let keys = r#"[{"key": "alt+f", "command": "workbench.action.files.newUntitledFile"}]"#;
        fs::write(rt.state.keys_path(), keys).unwrap();
        rt.update(|s, _| s.load_keys());
        press(&mut rt, Key::Text("f".into()), ALT);
        assert_eq!((shown(&rt), rt.state.docs.len()), ("", 2));
    }

    #[test]
    fn a_terminal_keeps_the_keys_of_the_menus() {
        let (f, mut rt) = editing(&["a.txt"]);
        rt.update(|s, tx| {
            let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
            let wake = s.wake_handle();
            let t = crate::terminal::Terminal::spawn_program(
                program.as_ref(),
                &[],
                f.dir.path(),
                80,
                24,
                wake,
            );
            s.add_terminal(t.unwrap());
            s.run_effects(tx);
        });
        assert_eq!(place(&mut rt), Place::Terminal);
        press(&mut rt, F10, Mods::NONE);
        press(&mut rt, Key::Text("f".into()), ALT);
        tap_alt(&mut rt);
        assert!(!rt.state.has_overlay());
        assert_eq!(place(&mut rt), Place::Terminal);
    }

    #[test]
    fn a_closed_menu_gives_the_keyboard_back_to_a_button() {
        let (_f, mut rt) = editing(&["a.txt"]);
        rt.update(|s, tx| {
            s.scm.used = true;
            s.show_side(crate::app::Side::Scm);
            tx.focus("scm/refresh", false);
        });
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus("scm/refresh", false));
        rt.frame(0.3);
        for key in ["scm/refresh", "activity/agent"] {
            rt.update(|_, tx| tx.focus(key, false));
            rt.frame(0.3);
            assert!(within(&mut rt, key));
            open(&mut rt, "menu/view");
            press(&mut rt, Key::Escape, Mods::NONE);
            assert!(within(&mut rt, key), "{key}");
            press(&mut rt, Key::Text("x".into()), Mods::NONE);
            assert!(!rt.state.docs[0].dirty(), "{key}");
        }
        // Not to one that its row took away.
        rt.update(|_, tx| tx.focus("scm/refresh", false));
        rt.frame(0.3);
        open(&mut rt, "menu/view");
        click(&mut rt, "menu/workbench.action.toggleSidebarVisibility");
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn a_menu_opens_over_an_empty_folder() {
        let mut f = Fixture::new(&[]);
        f.ide.new_untitled();
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        for _ in 0..3 {
            for menu in &MENUS {
                open(&mut rt, menu.key);
                for _ in 0..5 {
                    rt.frame(0.02);
                }
                press(&mut rt, Key::Escape, Mods::NONE);
                press(&mut rt, Key::Text("x".into()), Mods::NONE);
            }
        }
        assert_eq!(rt.state.docs[0].text.text.len(), 21);
    }

    #[test]
    fn the_title_names_the_file_and_the_folder() {
        let mut f = Fixture::new(&["a.txt"]);
        assert_eq!(title(&f.ide), "work");
        f.open("a.txt");
        assert_eq!(title(&f.ide), "a.txt — work");
        f.ide.folder = None;
        assert_eq!(title(&f.ide), "a.txt");
        f.ide.active = None;
        assert_eq!(title(&f.ide), "");
    }
}
