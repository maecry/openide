//! The bar at the bottom of the window.

use rune::{El, TextEdit, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Ide, run_command};
use crate::bulk::count;
use crate::doc::Eol;
use crate::problems;

pub fn item(key: &str, t: String, k: &Kit) -> El {
    text(t)
        .key(format!("status/{key}"))
        .font(k.ty.small)
        .color(k.c.text_muted)
        .truncate()
        .shrink()
}

/// A language as people write it, from the name that the highlighter has for it.
fn language(id: &str) -> String {
    let known = match id {
        "text" | "auto" => "Plain Text",
        "typescript" => "TypeScript",
        "tsx" => "TypeScript JSX",
        "javascript" => "JavaScript",
        "jsx" => "JavaScript JSX",
        "cpp" | "c++" => "C++",
        "csharp" => "C#",
        "fsharp" => "F#",
        "php" => "PHP",
        "powershell" => "PowerShell",
        "html" | "css" | "scss" | "json" | "jsonc" | "json5" | "xml" | "yaml" | "toml" | "sql"
        | "svg" => return id.to_uppercase(),
        _ => {
            let mut rest = id.chars();
            let first = rest.next().into_iter().flat_map(char::to_uppercase);
            return first.chain(rest.by_ref()).collect();
        }
    };
    known.to_owned()
}

/// `right` goes at the right end: what other parts of the app have to show.
pub fn status_view(s: &Ide, right: Vec<El>, k: &Kit) -> El {
    let mut bar = row()
        .key("status/bar")
        .w_full()
        .h(22.0)
        .px(12.0)
        .gap(16.0)
        .center_y()
        .children(branch(s, k))
        .child(problems::status(s, k))
        .children(chord(s, k))
        .child(of_extensions(s, k));
    if let Some(job) = &s.copying {
        let items = count(job.to.len(), "item");
        bar = bar.child(item("copying", format!("Copying {items}"), k));
    }
    // Not of one that a change of Source Control covers.
    if let Some(doc) = s.active_doc().filter(|_| s.scm.shown.is_none()) {
        let (line, column) = place(&doc.text);
        let go = "workbench.action.gotoLine";
        let at = Button::new(format!("Ln {line}, Col {column}"))
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help(s.commands.title(go))
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, go, tx))
            .build(k)
            .key("status/place")
            // As for `status/changes`.
            .keyboard_focus_only()
            .preserve_focus_on_press(true);
        let e = &s.cfg.editor;
        let indent = match e.insert_spaces {
            true => format!("Spaces: {}", e.tab_size),
            false => format!("Tab Size: {}", e.tab_size),
        };
        let ends = match doc.eol {
            Eol::Lf => "LF",
            Eol::CrLf => "CRLF",
        };
        bar = bar
            .child(at)
            .child(item("indent", indent, k))
            .child(item("encoding", "UTF-8".to_owned(), k))
            .child(item("eol", ends.to_owned(), k))
            .children(s.server_status().map(|said| item("lsp", said, k)))
            .child(item("language", language(doc.language()), k));
    }
    bar.children(extensions(s, k)).children(right)
}

/// The items of extensions, at both ends of the room between our own. It takes only what those leave, and what does
/// not fit is cut off.
fn of_extensions(s: &Ide, k: &Kit) -> El {
    row()
        .key("status/items")
        .grow(1.0)
        .min_w(0.0)
        // Each has 8 points or more within it.
        .gap(2.0)
        .center_y()
        // For the ring around the one with the keyboard.
        .px(3.0)
        .clip_x()
        .on_layout_tx(|s: &mut Ide, [x, _, w, _], tx| {
            s.place_items(tx, |items| items.room = [x, x + w]);
        })
        .children(s.extension_items(true, k))
        .child(row().grow(1.0))
        .children(s.extension_items(false, k))
}

/// Opens the log of the extension host.
fn extensions(s: &Ide, k: &Kit) -> Option<El> {
    let button = Button::new(s.extension_status()?)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help("Show the log of the extension host")
        .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.extensions.showLog", tx))
        .build(k)
        .key("status/extensions")
        // As for `status/changes`.
        .keyboard_focus_only()
        .preserve_focus_on_press(true);
    Some(button)
}

/// The wait for the second step of a chord. A press anywhere ends it.
fn chord(s: &Ide, k: &Kit) -> Option<El> {
    let said = item("chord", s.chord.said()?.to_owned(), k);
    Some(said.on_any_press(|s: &mut Ide, _, _, _| s.chord.end()))
}

/// What is checked out, if the folder is in a repository. Opens the list of branches.
fn branch(s: &Ide, k: &Kit) -> Option<El> {
    let name = visible(s.scm.head.as_deref()?);
    let label = name.clone();
    let button = Button::new(name)
        .label_with(|font, color| text(label).font(font).color(color).truncate().shrink())
        .icon(&icons::BRANCH)
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .help(s.commands.title("git.checkout"))
        .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "git.checkout", tx))
        .build(k)
        .key("status/branch")
        // As for `status/changes`.
        .keyboard_focus_only()
        .preserve_focus_on_press(true);
    // A long name is cut, first of all in a narrow window.
    Some(button.shrink().min_w(48.0).max_w(240.0))
}

/// The caret's line and column, counted from 1.
fn place(edit: &TextEdit) -> (usize, usize) {
    let before = &edit.text[..edit.focus];
    let line = before.rsplit('\n').next().unwrap_or("");
    (
        before.bytes().filter(|b| *b == b'\n').count() + 1,
        line.chars().count() + 1,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, click, window};

    #[test]
    fn the_status_bar_tells_line_endings_and_indent() {
        let mut f = Fixture::new(&["a.txt", "main.rs"]);
        std::fs::write(f.path("main.rs"), "one\r\ntwo\r\n").unwrap();
        f.open("main.rs");
        f.open("a.txt");
        let mut rt = window(f.ide);
        let shown = |rt: &rune::Runtime<Ide>| {
            let keys = ["indent", "encoding", "eol", "language"];
            let all = rt.elements();
            keys.map(|key| {
                let key = format!("status/{key}");
                let found = all.iter().find(|e| e.key.as_ref() == Some(&key));
                found.and_then(|e| e.text.clone()).unwrap_or_default()
            })
        };
        assert_eq!(shown(&rt), ["Spaces: 4", "UTF-8", "LF", "Plain Text"]);
        rt.update(|s, _| {
            s.show_tab(0);
            s.cfg.editor.insert_spaces = false;
            s.cfg.editor.tab_size = 8;
        });
        rt.frame(0.3);
        assert_eq!(shown(&rt), ["Tab Size: 8", "UTF-8", "CRLF", "Rust"]);
        click(&mut rt, "status/place");
        assert!(matches!(rt.state.overlay, crate::app::Overlay::GoToLine(_)));
    }

    #[test]
    fn languages_are_written_with_a_capital() {
        for (id, name) in [
            ("rust", "Rust"),
            ("json", "JSON"),
            ("typescript", "TypeScript"),
            ("text", "Plain Text"),
        ] {
            assert_eq!(language(id), name);
        }
    }

    #[test]
    fn place_counts_characters_from_one() {
        let mut edit = TextEdit::new("one\ntwo \u{e9}\n");
        for (caret, at) in [
            (0, (1, 1)),
            (3, (1, 4)),
            (4, (2, 1)),
            (10, (2, 6)),
            (11, (3, 1)),
        ] {
            edit.set_caret(caret);
            assert_eq!(place(&edit), at, "{caret}");
        }
    }
}
