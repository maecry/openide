//! Find in the open document. The match the user is at is the document's selection, so there is
//! nothing to keep in step when the text or the tab changes.

use std::ops::Range;

use rune::{El, Key, KeyEvent, Mods, TextEdit, TextHighlight, Tx, col, row, text};
use rune_kit::{Button, ControlSize, FindBar, FindBarAppearance, Kit, TextInput};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, run_command};
use crate::bulk::{self, FileEdit, Left};
use crate::search::{Matcher, Query};
use crate::search_view::option_toggles;
use crate::text_pos::{Change, Spot, Unit};

/// The highlight that `Effect::ShowMatch` scrolls to.
pub const CURRENT: &str = "editor/match";

/// How many matches are drawn on each side of the current one.
const DRAWN: usize = 1000;

/// With less width than this the buttons go below the fields: a field without room for text loses
/// the keyboard to the editor.
const NARROW: f32 = 380.0;

const OPTIONS: [(&str, &str); 3] = [
    ("find/case", "toggleFindCaseSensitive"),
    ("find/word", "toggleFindWholeWord"),
    ("find/regex", "toggleFindRegex"),
];

#[derive(Default)]
pub struct Find {
    pub query: TextEdit,
    /// Its text is not used: that comes from `query`.
    pub options: Query,
    /// What to put in place of a match, while that field shows.
    pub replace: Option<TextEdit>,
    /// What is wrong with the expression.
    pub error: Option<String>,
}

impl Find {
    fn matcher(&self) -> Result<Matcher, String> {
        Matcher::new(&Query {
            text: self.query.text.clone(),
            ..self.options.clone()
        })
    }
}

impl Ide {
    pub fn open_find(&mut self) {
        if self.active.is_none() {
            return;
        }
        let query = &mut self.find.get_or_insert_default().query;
        query.set_selection(0, query.text.len());
        self.effects.push(Effect::Focus("find/query"));
    }

    /// The bar with the replace field. The keyboard goes to the query, as with `open_find`.
    pub fn open_replace(&mut self) {
        self.open_find();
        if let Some(find) = &mut self.find {
            find.replace.get_or_insert_default();
        }
    }

    pub fn close_find(&mut self) {
        self.find = None;
        self.effects.push(Effect::Focus("editor/code"));
    }

    // shortcut: builds the expression and searches the whole text on each redraw while the bar is
    // open; keep both if that shows in files near the size limit.
    pub fn find_matches(&self) -> Vec<Range<usize>> {
        match (&self.find, self.active_doc()) {
            (Some(find), Some(doc)) => find
                .matcher()
                .map_or(Vec::new(), |m| m.ranges(&doc.text.text)),
            _ => Vec::new(),
        }
    }

    pub fn set_find_option(&mut self, set: fn(&mut Query)) {
        if let Some(find) = &mut self.find {
            set(&mut find.options);
            self.find_first();
        }
    }

    /// For when what is searched for changed: goes to the first match at or after the selection's
    /// start.
    pub fn find_first(&mut self) {
        if let Some(find) = &mut self.find {
            find.error = find.matcher().err();
        }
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

    /// Replaces the match that is selected, if one is, and goes to the next.
    pub fn replace_one(&mut self) {
        if let Some(doc) = self.active_doc() {
            let at = selection(&doc.text);
            self.replace_matches(|m| *m == at);
            self.find_step(true);
        }
    }

    /// Replaces every match in the document. Nothing is saved, and one undo takes it all back.
    pub fn replace_in_doc(&mut self) {
        self.replace_matches(|_| true);
    }

    fn replace_matches(&mut self, wanted: impl Fn(&Range<usize>) -> bool) {
        let (Some(find), Some(i)) = (&self.find, self.active) else {
            return;
        };
        let (Some(with), Ok(matcher)) = (&find.replace, find.matcher()) else {
            return;
        };
        let doc = &self.docs[i];
        let text = &doc.text.text;
        let end = selection(&doc.text).end;
        let mut before = 0;
        let mut changes = Vec::new();
        for (range, hit) in matcher.ranges(text).iter().zip(matcher.hits(text)) {
            if wanted(range) {
                before += usize::from(range.end <= end);
                let at = |col| Spot {
                    line: hit.line,
                    col,
                };
                changes.push(Change {
                    start: at(hit.start),
                    end: at(hit.end),
                    new: with.text.clone(),
                });
            }
        }
        let mut edit = FileEdit {
            path: doc.path.clone(),
            stamp: (doc.disk_mtime, doc.disk_len),
            buffer: None,
            changes,
            unit: Unit::Bytes,
            matcher: Some(matcher),
        };
        let new = match bulk::change(text, &edit) {
            Ok((new, ..)) => new,
            Err(Left::Changed) => return, // there was no match
            Err(Left::Failed(why)) => {
                self.notice = Some(format!("Could not replace: {why}."));
                return;
            }
        };
        // The caret stays at what it was at: what goes in before it moves it along.
        edit.changes.truncate(before);
        let moved = bulk::change(text, &edit).map_or(text.len(), |(new, ..)| new.len());
        let caret = (moved + end).saturating_sub(text.len());
        self.docs[i].replace_recorded(new, caret);
        // Else follow mode's diff could cover text that is unsaved now.
        self.following.leave();
    }
}

fn selection(edit: &TextEdit) -> Range<usize> {
    edit.anchor.min(edit.focus)..edit.anchor.max(edit.focus)
}

/// The bar, if find is open, and the matches to draw in the editor. `width` is what the bar has.
pub fn view(s: &Ide, width: Option<f32>, k: &Kit) -> Option<(El, Vec<TextHighlight>)> {
    let (find, doc) = (s.find.as_ref()?, s.active_doc()?);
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
    let narrow = width.is_some_and(|w| w < NARROW);
    let options = option_toggles(&find.options, OPTIONS, k);
    let (options, below) = if narrow {
        (None, Some(row().px(8.0).py(4.0).gap(4.0).children(options)))
    } else {
        (Some(options), None)
    };
    let bar = FindBar::new(&find.query)
        .appearance(FindBarAppearance::Inline)
        .matches(current, matches.len())
        .key("find/bar")
        .input_key("find/query")
        .status_key("find/status")
        .previous_key("find/previous")
        .next_key("find/next")
        .close_key("find/close")
        .placeholder("Find")
        .options(options.into_iter().flatten())
        .on_edit_opt(|s: &mut Ide| s.find.as_mut().map(|f| &mut f.query))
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
    let error = find.error.as_ref().map(|e| {
        text(visible(e))
            .key("find/error")
            .font(k.ty.small)
            .color(k.c.danger.fg)
            .wrap_anywhere()
            .w_full()
            .px(12.0)
            .py(4.0)
    });
    let replace = find
        .replace
        .as_ref()
        .map(|with| replace_row(with, narrow, k));
    let all = col().w_full().fill(k.c.layer_01).child(bar);
    let all = all.children(below).children(error).children(replace);
    Some((all, marks))
}

/// For the replace field and what stands beside it.
fn close_on_escape(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let with = s.find.as_ref().and_then(|f| f.replace.as_ref());
    let composing = with.is_some_and(|w| w.preedit().is_some());
    let close = ev.key == Key::Escape && ev.mods == Mods::NONE && !composing;
    if close {
        run_command(s, "closeFindWidget", tx);
    }
    close
}

/// The replace field and its buttons, under the bar.
fn replace_row(with: &TextEdit, narrow: bool, k: &Kit) -> El {
    let field = TextInput::new(with)
        .plain()
        .leading_icon(&icons::PENCIL_LINE)
        .leading_icon_size(14.0)
        .label("Replace")
        .placeholder("Replace")
        .width(None)
        .on_edit_opt(|s: &mut Ide| s.find.as_mut()?.replace.as_mut())
        .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "editor.action.replaceOne", tx))
        // Without this one Escape only takes the keyboard from the field.
        .on_key(close_on_escape)
        .build(k)
        .key("find/replace")
        .min_w(0.0);
    let field = if narrow {
        field.w_full()
    } else {
        field.grow(1.0).shrink()
    };
    let button = |key: &'static str, label, id: &'static str| {
        Button::new(label)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .preserve_focus_on_press(true)
            .press_on_return()
            .key(key)
    };
    let buttons = row()
        .gap(6.0)
        .child(button(
            "find/replace-one",
            "Replace",
            "editor.action.replaceOne",
        ))
        .child(button(
            "find/replace-all",
            "Replace All",
            "editor.action.replaceAll",
        ));
    let all = if narrow { col() } else { row().center_y() };
    all.w_full()
        .px(8.0)
        .py(4.0)
        .gap(6.0)
        .border_sides([0.0, 0.0, 1.0, 0.0], k.c.border_base)
        .on_key(close_on_escape)
        .child(field)
        .child(buttons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Fixture;

    const NEXT: &str = "editor.action.nextMatchFindAction";
    const ONE: &str = "editor.action.replaceOne";
    const ALL: &str = "editor.action.replaceAll";

    /// A document with this text, the caret at its start, and the bar with these in its fields.
    fn fixture(text: &str, query: &str, with: &str) -> Fixture {
        let mut f = Fixture::new(&["a.txt"]);
        std::fs::write(f.path("a.txt"), text).unwrap();
        f.open("a.txt");
        f.run("editor.action.startFindReplaceAction");
        let find = f.ide.find.as_mut().unwrap();
        find.query = TextEdit::new(query);
        find.replace = Some(TextEdit::new(with));
        f.ide.find_first();
        f
    }

    fn regex(text: &str, query: &str, with: &str) -> Fixture {
        let mut f = fixture(text, query, with);
        f.run("toggleFindRegex");
        f
    }

    fn text(f: &Fixture) -> &str {
        &f.ide.docs[0].text.text
    }

    fn selected(f: &Fixture) -> Range<usize> {
        selection(&f.ide.docs[0].text)
    }

    fn undo(f: &mut Fixture) {
        f.ide.docs[0].text.undo();
    }

    #[test]
    fn find_options_narrow_the_matches() {
        let mut f = fixture("Ab ab abc", "ab", "");
        assert_eq!(f.ide.find_matches(), [0..2, 3..5, 6..8]);
        f.run("toggleFindCaseSensitive");
        assert_eq!(f.ide.find_matches(), [3..5, 6..8]);
        // The bar goes to a match of what is asked for now.
        assert_eq!(selected(&f), 3..5);
        f.run("toggleFindWholeWord");
        assert_eq!(f.ide.find_matches().len(), 1);
        f.run("toggleFindWholeWord");
        f.run("toggleFindCaseSensitive");
        assert_eq!(f.ide.find_matches().len(), 3);
    }

    #[test]
    fn open_replace_adds_the_field_and_keeps_what_is_there() {
        let mut f = Fixture::new(&["a.txt"]);
        f.run("editor.action.startFindReplaceAction");
        assert!(f.ide.find.is_none());
        f.open("a.txt");
        f.run("actions.find");
        assert!(f.ide.find.as_ref().unwrap().replace.is_none());
        // Without the field there is nothing to put in.
        f.ide.find.as_mut().unwrap().query = TextEdit::new("text");
        f.run(ALL);
        f.run(ONE);
        assert!(!f.ide.docs[0].dirty());
        f.ide.effects.clear();
        f.run("editor.action.startFindReplaceAction");
        assert_eq!(f.ide.effects, [Effect::Focus("find/query")]);
        let find = f.ide.find.as_mut().unwrap();
        assert_eq!(find.query.text, "text");
        find.replace.as_mut().unwrap().insert("x");
        f.run("editor.action.startFindReplaceAction");
        let find = f.ide.find.as_ref().unwrap();
        assert_eq!(find.replace.as_ref().unwrap().text, "x");
    }

    #[test]
    fn replace_one_then_next() {
        let mut f = fixture("ab ab ab", "ab", "x");
        assert_eq!(selected(&f), 0..2);
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("x ab ab", 2..4));
        assert!(f.ide.docs[0].dirty());
        f.run(ONE);
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("x x x", 5..5));
        undo(&mut f);
        assert_eq!(text(&f), "x x ab");
    }

    #[test]
    fn replace_one_only_goes_to_a_match_if_none_is_selected() {
        // Typed in the editor since: the caret is no match, nor is a part of one or more than one.
        for (anchor, focus) in [(1, 1), (0, 1), (0, 5)] {
            let mut f = fixture("ab ab ab", "ab", "x");
            f.ide.docs[0].text.set_selection(anchor, focus);
            f.run(ONE);
            assert_eq!(text(&f), "ab ab ab");
            assert!(f.ide.find_matches().contains(&selected(&f)));
        }
        // The text under the match is another now.
        let mut f = fixture("ab ab", "ab", "x");
        f.ide.docs[0].text.insert("cd");
        f.ide.docs[0].text.set_selection(0, 2);
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("cd ab", 3..5));
        // It overlaps the match before it, so it is not one of those that show.
        let mut f = fixture("aaa", "aa", "x");
        f.ide.docs[0].text.set_selection(1, 3);
        f.run(ONE);
        assert_eq!(text(&f), "aaa");
    }

    #[test]
    fn replace_one_passes_over_what_it_put_in() {
        let mut f = fixture("ab ab", "ab", "abab");
        // Selected from its end to its start.
        f.ide.docs[0].text.set_selection(2, 0);
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("abab ab", 5..7));
    }

    #[test]
    fn replace_all_is_one_undo() {
        let mut f = fixture("ab ab ab", "ab", "x");
        f.run(NEXT);
        f.run(ALL);
        assert_eq!(text(&f), "x x x");
        // After the replacement of the match it was at.
        assert_eq!(selected(&f), 3..3);
        assert!(f.ide.docs[0].dirty() && !f.asks() && f.ide.notice.is_none());
        let on_disk = std::fs::read_to_string(f.path("a.txt")).unwrap();
        assert_eq!(on_disk, "ab ab ab");
        undo(&mut f);
        assert_eq!(text(&f), "ab ab ab");
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn replace_all_with_groups() {
        let mut f = regex("ab xb", r"(\w)b", "$1c");
        f.run(ALL);
        assert_eq!(text(&f), "ac xc");
        let mut f = regex("ab xb", r"(\w)b", "$1c");
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("ac xb", 3..5));
        // Plain text is put in as it is.
        let mut f = fixture("ab", "ab", "$1");
        f.run(ALL);
        assert_eq!(text(&f), "$1");
    }

    #[test]
    fn a_bad_expression_matches_nothing_and_says_so() {
        let mut f = fixture("(a) (", "(", "x");
        assert_eq!(f.ide.find_matches().len(), 2);
        f.run("toggleFindRegex");
        let error = f.ide.find.as_ref().unwrap().error.clone().unwrap();
        assert!(!error.is_empty() && !error.contains('\n'), "{error:?}");
        assert!(f.ide.find_matches().is_empty());
        f.run(ALL);
        f.run(ONE);
        assert_eq!(text(&f), "(a) (");
        f.run("toggleFindRegex");
        assert!(f.ide.find.as_ref().unwrap().error.is_none());
    }

    #[test]
    fn a_replacement_that_holds_the_query_ends() {
        let mut f = fixture("a a", "a", "aa");
        f.run(ALL);
        assert_eq!(text(&f), "aa aa");
    }

    #[test]
    fn replace_passes_over_empty_matches() {
        let mut f = regex("ab\n\nxx", "x*", "y");
        f.run(ALL);
        assert_eq!(text(&f), "ab\n\ny");
        let mut f = regex("ab", "^", "y");
        f.run(ALL);
        f.run(ONE);
        assert_eq!(text(&f), "ab");
        assert!(!f.ide.docs[0].text.has_history());
    }

    #[test]
    fn replace_keeps_the_caret_in_text_of_many_bytes() {
        let mut f = fixture("ไทย é😀 ไทย\nไทย!", "ไทย", "ก");
        let end = text(&f).len();
        f.ide.docs[0].text.set_caret(end - 1);
        f.run(ALL);
        assert_eq!(text(&f), "ก é😀 ก\nก!");
        assert_eq!(selected(&f).start, text(&f).len() - 1);
        undo(&mut f);
        assert_eq!(text(&f), "ไทย é😀 ไทย\nไทย!");
        // Inside a match: some place in the text, never inside a character.
        f.ide.docs[0].text.set_caret(3);
        f.run(ALL);
        assert!(text(&f).is_char_boundary(selected(&f).start));
        // A byte order mark stays in front.
        let mut f = fixture("\u{feff}ab ab", "ab", "x");
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("\u{feff}x ab", 5..7));
    }

    #[test]
    fn replace_all_does_not_make_a_text_too_large_to_open() {
        let with = "y".repeat(crate::doc::MAX_LEN as usize / 2);
        let mut f = fixture("x x x", "x", &with);
        f.run(ALL);
        assert_eq!(text(&f), "x x x");
        assert!(f.ide.notice.as_ref().unwrap().contains("5 MB"));
    }
}
