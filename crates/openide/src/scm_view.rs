//! Source Control in the side bar, and the change that is shown over the editor.

use rune::{Color, El, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, TextRole, Tree,
    TreeItem, file_icon,
};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Ide, new_diff, run_command};
use crate::follow::diff_font;
use crate::git::{Entry, State};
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

pub fn view(s: &Ide, k: &'static Kit) -> El {
    let title = text("Source Control")
        .font(k.ty.small_medium)
        .color(k.c.text_muted);
    let mut title = row()
        .w_full()
        .h(36.0)
        .px(10.0)
        .center_y()
        .child(title)
        .child(row().grow(1.0));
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
    title = title.child(refresh.key("scm/refresh"));
    let pane = pane.child(title);
    if let Some(e) = &scm.error {
        return pane.child(line(e.clone(), k.c.danger.fg).key("scm/error"));
    }
    if !scm.seen {
        return pane.child(muted("Looking for changes"));
    }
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
    .row(|node, row| match row.id {
        STAGED => TreeItem::new("Staged Changes").badge(node.entry.to_string()),
        CHANGES => TreeItem::new("Changes").badge(node.entry.to_string()),
        id => {
            let (name, dir) = split(id.split_once(':').map_or(id, |(_, path)| path));
            TreeItem::new(format!("{name}  {dir}").trim_end()).icon(file_icon(&name))
        }
    })
    // The state is not in the node, and `row` does not get more.
    .row_el(move |s: &Ide, node, row, el| {
        let entry = s.scm.status.entries.get(node.entry);
        match entry.filter(|_| row.id.contains(':')) {
            Some(entry) => match badge_view(entry, node.staged, k) {
                Some((letter, words)) => el.description(words).child(letter),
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
