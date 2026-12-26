//! Find in the open document. The match the user is at is the document's selection, so there is
//! nothing to keep in step when the text or the tab changes.

use std::ops::Range;

use rune::{El, TextEdit, TextHighlight, Tx};
use rune_kit::search::Fold;
use rune_kit::{FindBar, FindBarAppearance, Kit};

use crate::app::{Effect, Ide, run_command};

/// The highlight that `Effect::ShowMatch` scrolls to.
pub const CURRENT: &str = "editor/match";

/// How many matches are drawn on each side of the current one.
const DRAWN: usize = 1000;

impl Ide {
    pub fn open_find(&mut self) {
        if self.active.is_none() {
            return;
        }
        let query = self.find.get_or_insert_with(TextEdit::default);
        query.set_selection(0, query.text.len());
        self.effects.push(Effect::Focus("find/query"));
    }

    pub fn close_find(&mut self) {
        self.find = None;
        self.effects.push(Effect::Focus("editor/code"));
    }

    // shortcut: searches the whole text on each redraw while the bar is open; keep the matches if
    // that shows in files near the size limit.
    pub fn find_matches(&self) -> Vec<Range<usize>> {
        match (&self.find, self.active_doc()) {
            (Some(query), Some(doc)) => Fold::default().find(&doc.text.text, &query.text),
            _ => Vec::new(),
        }
    }

    /// Goes to the first match at or after the selection's start.
    pub fn find_first(&mut self) {
        self.find_go(|at, m| m.iter().find(|m| m.start >= at.start).or(m.first()));
    }

    pub fn find_step(&mut self, forward: bool) {
        self.find_go(|at, m| {
            if forward {
                let next = |m: &&Range<usize>| m.start >= at.end && **m != at;
                m.iter().find(next).or(m.first())
            } else {
                let previous = |m: &&Range<usize>| m.end <= at.start && **m != at;
                m.iter().rev().find(previous).or(m.last())
            }
        });
    }

    fn find_go(&mut self, pick: impl Fn(Range<usize>, &[Range<usize>]) -> Option<&Range<usize>>) {
        let matches = self.find_matches();
        let Some(i) = self.active else { return };
        let edit = &mut self.docs[i].text;
        if let Some(to) = pick(selection(edit), &matches) {
            edit.set_selection(to.start, to.end);
            self.effects.push(Effect::ShowMatch);
        }
    }
}

fn selection(edit: &TextEdit) -> Range<usize> {
    edit.anchor.min(edit.focus)..edit.anchor.max(edit.focus)
}

/// The bar, if find is open, and the matches to draw in the editor.
pub fn view(s: &Ide, k: &Kit) -> Option<(El, Vec<TextHighlight>)> {
    let (query, doc) = (s.find.as_ref()?, s.active_doc()?);
    let matches = s.find_matches();
    let at = selection(&doc.text);
    let current = matches.iter().position(|m| *m == at);
    // shortcut: only the matches around the current one are drawn; a text with more shows the
    // others as one steps through.
    let marks = matches
        .iter()
        .enumerate()
        .skip(current.unwrap_or(0).saturating_sub(DRAWN))
        .take(2 * DRAWN)
        .map(|(i, m)| {
            let mark = k.find_highlight(m.clone(), Some(i) == current);
            if Some(i) == current {
                mark.key(CURRENT)
            } else {
                mark
            }
        })
        .collect();
    let bar = FindBar::new(query)
        .appearance(FindBarAppearance::Inline)
        .matches(current, matches.len())
        .key("find/bar")
        .input_key("find/query")
        .status_key("find/status")
        .previous_key("find/previous")
        .next_key("find/next")
        .close_key("find/close")
        .placeholder("Find")
        .on_edit_opt(|s: &mut Ide| s.find.as_mut())
        .on_change(|s: &mut Ide, tx: &mut Tx| {
            s.find_first();
            s.run_effects(tx);
        })
        .on_step(|s: &mut Ide, forward, tx: &mut Tx| {
            let id = if forward {
                "editor.action.nextMatchFindAction"
            } else {
                "editor.action.previousMatchFindAction"
            };
            run_command(s, id, tx);
        })
        .on_close(|s: &mut Ide, tx: &mut Tx| run_command(s, "closeFindWidget", tx))
        .build(k);
    Some((bar, marks))
}
