//! The bar at the bottom of the window.

use rune::{El, TextEdit, row, text};
use rune_kit::Kit;

use crate::app::{Ide, name};
use crate::bulk::count;

pub fn item(key: &str, t: String, k: &Kit) -> El {
    text(t)
        .key(format!("status/{key}"))
        .font(k.ty.small)
        .color(k.c.text_muted)
}

/// `right` goes at the right end: what other parts of the app have to show.
pub fn status_view(s: &Ide, right: Vec<El>, k: &Kit) -> El {
    let mut bar = row()
        .key("status/bar")
        .w_full()
        .h(24.0)
        .px(12.0)
        .gap(16.0)
        .center_y()
        .child(item(
            "folder",
            s.folder.as_deref().map(name).unwrap_or_default(),
            k,
        ))
        .child(row().grow(1.0));
    if let Some(job) = &s.copying {
        let items = count(job.to.len(), "item");
        bar = bar.child(item("copying", format!("Copying {items}"), k));
    }
    if let Some(doc) = s.active_doc() {
        let (line, column) = place(&doc.text);
        bar = bar
            .child(item("place", format!("Ln {line}, Col {column}"), k))
            .child(item("language", doc.language().to_owned(), k));
    }
    bar.children(right)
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
