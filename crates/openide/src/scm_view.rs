//! Source Control in the side bar, and the change that is shown over the editor.

use rune::{Color, El, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, MenuItem, TextArea,
    TextRole, Tree, TreeItem, context_menu,
};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Ide, Side, new_diff, run_command, side_title};
use crate::bulk::count;
use crate::follow::diff_font;
use crate::git::{Entry, State};
use crate::icons::for_file;
use crate::scm::{CHANGES, Row, STAGED};

/// What gets the keyboard in place of the editor while a change covers that.
pub const CLOSE: &str = "scm/close-diff";

/// The letter for a state, its words and its colour.
fn badge(state: State, k: &Kit) -> (&'static str, &'static str, Color) {
    let added = k.role_color(TextRole::Added);
    let removed = k.role_color(TextRole::Removed);
    match state {
        State::Modified => ("M", "Modified", k.c.info.icon),
        State::Added => ("A", "Added", added),
        State::Deleted => ("D", "Deleted", removed),
        State::Renamed => ("R", "Renamed", k.c.info.icon),
        State::TypeChanged => ("T", "Type changed", k.c.info.icon),
        State::Untracked => ("U", "Untracked", added),
        State::Conflict => ("!", "Conflict", k.role_color(TextRole::Error)),
    }
}

/// `path` as it is shown: the name, and the folder it is in.
fn split(path: &str) -> (String, String) {
    let path = visible(path.trim_end_matches('/'));
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", &path));
    (name.to_owned(), dir.to_owned())
}

fn badge_view(entry: &Entry, staged: bool, k: &Kit) -> Option<(El, String)> {
    let state = if staged { entry.staged } else { entry.unstaged };
    let (letter, words, color) = badge(state?, k);
    let words = match &entry.from {
        Some(from) if state == Some(State::Renamed) => format!("{words} from {}", visible(from)),
        _ => words.to_owned(),
    };
    let letter = text(letter).key("badge").font(k.ty.small_medium);
    let letter = letter.color(color).a11y_hidden().help(words.clone());
    Some((letter, words))
}

/// A button that leaves the keyboard where it is.
fn icon_button(icon: &'static rune::Icon, label: &str, id: &'static str, k: &Kit) -> El {
    IconButton::new(icon)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(label)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .preserve_focus_on_press(true)
}

/// The buttons of a row, `idle`: git may be given something to do. None for another repository in
/// the folder, whose path ends in `/`.
fn row_buttons(id: &str, staged: bool, idle: bool, k: &Kit) -> Vec<El> {
    type Act = (
        &'static rune::Icon,
        &'static str,
        &'static str,
        &'static str,
    );
    let acts: &[Act] = match (id, staged) {
        (STAGED, _) => &[(
            &icons::MINUS,
            "Unstage All",
            "git.unstageAll",
            "unstage-all",
        )],
        (CHANGES, _) => &[(&icons::PLUS, "Stage All", "git.stageAll", "stage-all")],
        _ if id.ends_with('/') => &[],
        (_, true) => &[(&icons::MINUS, "Unstage", "git.unstage", "unstage")],
        (_, false) => &[
            (&icons::RESET, "Discard", "git.clean", "discard"),
            (&icons::PLUS, "Stage", "git.stage", "stage"),
        ],
    };
    let button = |&(icon, label, command, key): &Act| {
        let row = id.to_owned();
        let key = match id {
            STAGED | CHANGES => format!("scm/{key}"),
            _ => format!("scm/{key}/{id}"),
        };
        IconButton::new(icon)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label(label)
            .disabled(!idle)
            .on_press(move |s: &mut Ide, tx: &mut Tx| {
                s.scm.tree.select(&row);
                run_command(s, command, tx)
            })
            .build(k)
            .preserve_focus_on_press(true)
            .key(key)
    };
    acts.iter().map(button).collect()
}

/// The message and the button for the next commit.
fn commit_form(s: &Ide, idle: bool, k: &Kit) -> El {
    let commit = |s: &mut Ide, tx: &mut Tx| run_command(s, "git.commit", tx);
    let message = TextArea::new(&s.scm.message)
        .width(None)
        .auto_grow(2, 8)
        .scroll_bar(true)
        .placeholder("Message (Ctrl+Enter commits)")
        .label("Commit message")
        .return_inserts_newline(true)
        .on_edit(|s: &mut Ide| &mut s.scm.message)
        .on_submit(commit)
        .build(k)
        .key("scm/message");
    let button = Button::new(s.scm.busy.unwrap_or("Commit"))
        .variant(ButtonVariant::Contrast)
        .control_size(ControlSize::Small)
        .disabled(!idle)
        .on_press(commit)
        .build(k)
        .preserve_focus_on_press(true)
        .key("scm/commit");
    let outside = match s.scm.status.outside {
        0 => None,
        n => Some(count(n, "staged file")),
    };
    let outside = outside.map(|files| {
        text(format!("Commit also takes {files} outside this folder."))
            .key("scm/outside")
            .font(k.ty.small)
            .color(k.c.text_muted)
            .wrap_anywhere()
            .w_full()
    });
    let form = col().w_full().px(10.0).pb(8.0).gap(6.0);
    form.child(message).children(outside).child(button)
}

pub fn view(s: &Ide, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let item = |label: &'static str, id: &'static str| {
        MenuItem::new(label)
            .key(format!("scm/menu/{id}"))
            .on_select_tx(move |s: &mut Ide, tx: &mut Tx| {
                s.menu = None;
                run_command(s, id, tx);
            })
    };
    let tree = &s.scm.tree;
    let picked = tree.selected().next().and_then(|id| tree.get(id));
    // Around the pane in every state: Rune takes the keyboard from an element whose place changes.
    let menu = context_menu("scm/menu", pane(s, k), s.menu_of(Side::Scm));
    let menu = match picked.is_some_and(|row| row.staged) {
        true => menu.item(item("Unstage", "git.unstage")),
        false => menu
            .item(item("Stage", "git.stage"))
            .item(item("Discard", "git.clean").danger(true)),
    };
    let menu = menu.on_close(|s: &mut Ide| s.menu = None);
    menu.build(k, layer).grow(1.0).min_h(0.0)
}

fn pane(s: &Ide, k: &'static Kit) -> El {
    let mut title = side_title("Source Control", k);
    let pane = col().w_full().h_full();
    let line = |t: String, color| {
        let t = text(t).font(k.ty.ui).color(color);
        t.wrap_anywhere().w_full().px(10.0).pb(8.0)
    };
    let muted = |t: &str| line(t.to_owned(), k.c.text_muted);
    let scm = &s.scm;
    if s.folder.is_none() {
        return pane.child(title).child(muted("No folder open"));
    }
    if !scm.used {
        let show = Button::new("Show Changes")
            .control_size(ControlSize::Small)
            .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "workbench.view.scm", tx))
            .build(k)
            .key("scm/show");
        let why = "Looking for changes can run programs that this folder's git settings name.";
        return pane
            .child(title)
            .child(muted(why))
            .child(row().px(10.0).child(show));
    }
    let refresh = icon_button(&icons::REFRESH, "Refresh", "git.refresh", k);
    title = title
        .child(row().grow(1.0))
        .child(refresh.key("scm/refresh"));
    let pane = pane.child(title);
    if let Some(e) = &scm.error {
        return pane.child(line(e.clone(), k.c.danger.fg).key("scm/error"));
    }
    if !scm.seen {
        return pane.child(muted("Looking for changes"));
    }
    let idle = scm.busy.is_none() && !s.writing();
    let pane = pane.child(commit_form(s, idle, k));
    let more = match scm.status.more {
        0 => None,
        n => Some(muted(&format!("{n} more are not listed.")).key("scm/more")),
    };
    // Rune's own check stops a debug build that opens a dialog over a tree without rows.
    if scm.status.entries.is_empty() {
        let none = more.unwrap_or_else(|| muted("No changes."));
        return pane.child(none);
    }
    let tree = Tree::new(
        |s: &Ide| &s.scm.tree,
        |s: &mut Ide| &mut s.scm.tree,
        |_: &Row| "",
    )
    .name("Changes")
    .row(move |node, row| match row.id {
        STAGED | CHANGES => {
            let name = if node.staged {
                "Staged Changes"
            } else {
                "Changes"
            };
            let item = TreeItem::new(name).badge(node.entry.to_string());
            let buttons = row_buttons(row.id, node.staged, idle, k);
            buttons.into_iter().fold(item, TreeItem::trailing)
        }
        id => {
            let (name, dir) = split(id.split_once(':').map_or(id, |(_, path)| path));
            TreeItem::new(format!("{name}  {dir}").trim_end()).icon(for_file(&name))
        }
    })
    // The state is not in the node, and `row` does not get more.
    .row_el(move |s: &Ide, node, row, el| {
        let entry = s.scm.status.entries.get(node.entry);
        match entry.filter(|_| row.id.contains(':')) {
            Some(entry) => match badge_view(entry, node.staged, k) {
                Some((letter, words)) => el
                    .description(words)
                    .children(row_buttons(row.id, node.staged, idle, k))
                    .child(letter),
                None => el,
            },
            None => el,
        }
    })
    .scroll_bar(true)
    .open_on_click(true)
    .on_open(|s: &mut Ide, id, tx| {
        s.scm.tree.select(id);
        run_command(s, "git.openChange", tx);
    })
    .on_menu(|s: &mut Ide, id, at, _| {
        s.scm.tree.select(id);
        // The others have nothing in it.
        s.menu = (!id.ends_with('/')).then_some(at);
    })
    .build(s, k)
    .grow(1.0)
    .min_h(0.0);
    pane.child(tree).children(more)
}

/// The change over the editor. `bars`: the messages above the editor, which must stay in sight.
pub fn change_view(s: &Ide, bars: Vec<El>, k: &Kit) -> Option<El> {
    let shown = s.scm.shown.as_ref()?;
    let (name, dir) = split(&shown.path);
    let part = |t: String, color| text(t).font(k.ty.ui).color(color).shrink().truncate();
    let side = if shown.staged {
        "Staged"
    } else {
        "Working tree"
    };
    let open = Button::new("Open File")
        .variant(ButtonVariant::Ghost)
        .control_size(ControlSize::Small)
        .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "git.openFile", tx))
        .build(k)
        .preserve_focus_on_press(true)
        .key("scm/open-file");
    let close = icon_button(&icons::XMARK_SMALL, "Close", "openide.git.closeChange", k).key(CLOSE);
    let header = row()
        .w_full()
        .h(40.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .fill(k.c.bg_deep)
        .child(part(name, k.c.text_base).min_w(0.0))
        .child(part(dir, k.c.text_muted).min_w(0.0))
        .child(part(side.to_owned(), k.c.text_faint).key("scm/side"))
        .child(row().grow(1.0))
        .child(open)
        .child(close);
    let waits = s
        .scm
        .diff
        .files()
        .is_empty()
        .then_some("Reading the change");
    let note = shown.note.as_deref().or(waits).map(|note| {
        text(note.to_owned())
            .key("scm/note")
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .wrap_anywhere()
            .w_full()
            .padding(12.0)
    });
    let diff = (!s.scm.diff.files().is_empty()).then(|| {
        let diff = new_diff(|s: &Ide| &s.scm.diff, |s: &mut Ide| &mut s.scm.diff)
            .key("scm/diff")
            .code_font(diff_font(s, k))
            .scroll_bar(true)
            .build(s, k);
        col().w_full().grow(1.0).min_h(0.0).child(diff)
    });
    let cover = col()
        .key("scm/change")
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(k.c.bg_base)
        .children(bars)
        .child(header)
        .children(note)
        .children(diff);
    Some(cover)
}
