//! Find in the open document. The match the user is at is the document's selection, so there is
//! nothing to keep in step when the text or the tab changes.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use rune::{El, Key, KeyEvent, Label, Mods, TextEdit, TextHighlight, Tx, col, row, text};
use rune_kit::{Button, ControlSize, FindBar, FindBarAppearance, Kit, TextInput};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, run_command};
use crate::bulk::{self, FileEdit, Left};
use crate::search::{Hit, Matcher, Query};
use crate::search_view::option_toggles;
use crate::text_pos::{Change, Spot, Unit};

/// The highlight that `Effect::ShowMatch` scrolls to.
pub const CURRENT: &str = "editor/match";

pub const QUERY: &str = "find/query";

/// How many matches are drawn on each side of the current one.
const DRAWN: usize = 1000;

/// How many matches are kept to count and to step through. Replacing looks for all of them itself.
const MAX_KEPT: usize = 100_000;

/// With less width than this the count and the buttons go below the fields: a field without room
/// for text cannot have the keyboard. Enough for a count of two long numbers beside the field.
const NARROW: f32 = 440.0;

/// Leaves the query some 40 points. In a pane with less, the close button is cut instead.
const MIN_WIDTH: f32 = 160.0;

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
    cache: RefCell<Option<Cache>>,
}

/// The first `MAX_KEPT` matches in a text, as offsets and by line.
struct Kept {
    list: Vec<(Range<usize>, Hit)>,
    /// The text has more.
    more: bool,
}

type Places = Rc<Kept>;

struct Cache {
    query: Query,
    matcher: Result<Matcher, String>,
    /// The text that was searched. A copy, since a revision of `TextEdit` starts over with each
    /// document that is opened; comparing costs nothing beside a search.
    found: Option<(String, Places)>,
}

impl Find {
    /// The matches in `text`, searched for only if it or the query is another than the last time.
    fn look(&self, text: &str) -> Result<(Matcher, Places), String> {
        let query = Query {
            text: self.query.text.clone(),
            ..self.options.clone()
        };
        let mut cache = self.cache.borrow_mut();
        let cache = match &mut *cache {
            Some(cache) if cache.query == query => cache,
            cache => cache.insert(Cache {
                matcher: Matcher::new(&query),
                query,
                found: None,
            }),
        };
        let matcher = cache.matcher.clone()?;
        if let Some((old, places)) = &cache.found
            && old == text
        {
            return Ok((matcher, places.clone()));
        }
        let mut all = matcher.places(text);
        let list = all.by_ref().take(MAX_KEPT).collect();
        let more = all.next().is_some();
        drop(all);
        let places = Rc::new(Kept { list, more });
        cache.found = Some((text.to_owned(), places.clone()));
        Ok((matcher, places))
    }
}

impl Ide {
    pub fn open_find(&mut self) {
        if self.active.is_none() {
            return;
        }
        let query = &mut self.find.get_or_insert_default().query;
        query.set_selection(0, query.text.len());
        self.effects.push(Effect::Focus(QUERY));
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

    // shortcut: searches the whole text again after each change while the bar is open; search on a
    // thread if that shows in files near the size limit.
    fn find_places(&self) -> Option<(Matcher, Places)> {
        let (find, doc) = (self.find.as_ref()?, self.active_doc()?);
        find.look(&doc.text.text).ok()
    }

    #[cfg(test)]
    pub fn find_matches(&self) -> Vec<Range<usize>> {
        let places = self.find_places().map(|(_, places)| places);
        let places = places.iter().flat_map(|p| p.list.iter());
        places.map(|(at, _)| at.clone()).collect()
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
        let text = self.active_doc().map_or("", |d| &d.text.text);
        let error = self.find.as_ref().and_then(|f| f.look(text).err());
        if let Some(find) = &mut self.find {
            find.error = error;
        }
        self.find_go(|at, m| m.iter().find(|m| m.0.start >= at.start).or(m.first()));
    }

    pub fn find_step(&mut self, forward: bool) {
        self.find_go(|at, m| {
            if forward {
                let next = |(m, _): &&(Range<usize>, Hit)| m.start >= at.end && *m != at;
                m.iter().find(next).or(m.first())
            } else {
                let previous = |(m, _): &&(Range<usize>, Hit)| m.end <= at.start && *m != at;
                m.iter().rev().find(previous).or(m.last())
            }
        });
    }

    fn find_go(
        &mut self,
        pick: impl Fn(Range<usize>, &[(Range<usize>, Hit)]) -> Option<&(Range<usize>, Hit)>,
    ) {
        let (Some((_, places)), Some(i)) = (self.find_places(), self.active) else {
            return;
        };
        let edit = &mut self.docs[i].text;
        if let Some((to, _)) = pick(selection(edit), &places.list) {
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
        let (Some((matcher, _)), Some(i)) = (self.find_places(), self.active) else {
            return;
        };
        let Some(with) = self.find.as_ref().and_then(|f| f.replace.as_ref()) else {
            return;
        };
        let doc = &self.docs[i];
        let text = &doc.text.text;
        let end = selection(&doc.text).end;
        let mut before = 0;
        let mut changes = Vec::new();
        for (range, hit) in matcher.places(text) {
            if wanted(&range) {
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
            Err(Left::Failed(why) | Left::Damaged(why)) => {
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
    let places = s.find_places().map(|(_, places)| places);
    let more = places.as_ref().is_some_and(|p| p.more);
    let matches = places.as_ref().map_or(&[][..], |p| &p.list);
    let at = selection(&doc.text);
    let current = matches.iter().position(|(m, _)| *m == at);
    // shortcut: only the matches around the current one are drawn; a text with more shows the
    // others as one steps through.
    let marks = matches
        .iter()
        .enumerate()
        .skip(current.unwrap_or(0).saturating_sub(DRAWN))
        .take(2 * DRAWN)
        .map(|(i, (m, _))| {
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
        let status = (!find.query.text.is_empty()).then(|| status(current, matches.len(), more, k));
        let below = row().px(8.0).py(4.0).gap(4.0).center_y().flex_wrap();
        (None, Some(below.children(options).children(status)))
    } else {
        (Some(options), None)
    };
    let mut bar = FindBar::new(&find.query);
    if narrow {
        bar = bar.show_search_icon(false).status_text("");
    } else if more {
        bar = bar.status_text(count_label(current, matches.len(), more));
    }
    let bar = bar
        .appearance(FindBarAppearance::Inline)
        .matches(current, matches.len())
        .key("find/bar")
        .input_key(QUERY)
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
        .build(k)
        .min_w(MIN_WIDTH);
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
    let all = col()
        .w_full()
        .radius(k.radius.md)
        .clip_rounded(k.radius.md)
        .fill(k.c.layer_01)
        .child(bar);
    let all = all.children(below).children(error).children(replace);
    Some((all.on_key(close_on_escape), marks))
}

fn count_label(current: Option<usize>, total: usize, more: bool) -> String {
    let at = current.map_or(0, |i| i + 1);
    let label = rune::labels::label(match total {
        0 => Label::NoMatches,
        _ => Label::MatchCount(at, total),
    });
    if more { label + "+" } else { label }
}

/// The count, as `FindBar` shows it.
fn status(current: Option<usize>, total: usize, more: bool, k: &Kit) -> El {
    let label = count_label(current, total, more);
    let color = match total {
        0 => k.c.danger.fg,
        _ => k.c.text_muted,
    };
    row()
        .key("find/status")
        .role("status")
        .label(label.clone())
        .child(text(label).font(k.ty.small).color(color).a11y_hidden())
}

/// For the replace field and the buttons outside the bar.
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
        .flex_wrap()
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
    fn find_searches_again_only_for_another_query_or_text() {
        let mut f = fixture("ab ab", "ab", "x");
        let places = |f: &Fixture| f.ide.find_places().unwrap().1;
        let first = places(&f);
        f.run(NEXT);
        assert!(Rc::ptr_eq(&first, &places(&f)));
        f.ide.docs[0].text.insert("ab ab ");
        let second = places(&f);
        assert!(!Rc::ptr_eq(&first, &second));
        assert_eq!(f.ide.find_matches(), [0..2, 3..5, 6..8]);
        f.run("toggleFindWholeWord");
        assert!(!Rc::ptr_eq(&second, &places(&f)));
        // The same file with another text, opened again: its revision is that of the first.
        f.ide.docs.clear();
        std::fs::write(f.path("a.txt"), "xx ab").unwrap();
        f.open("a.txt");
        assert_eq!(f.ide.find_matches().first(), Some(&(3..5)));
    }

    #[test]
    fn only_so_many_matches_are_kept_but_all_are_replaced() {
        let n = MAX_KEPT + 50;
        let mut f = fixture(&"a\n".repeat(n), "a", "b");
        assert_eq!(f.ide.find_matches().len(), MAX_KEPT);
        let more = f.ide.find_places().unwrap().1.more;
        assert_eq!(count_label(Some(0), MAX_KEPT, more), "1 of 100000+");
        // One that is not kept can be replaced too.
        f.ide.docs[0].text.set_selection(2 * n - 2, 2 * n - 1);
        f.run(ONE);
        assert!(text(&f).ends_with("a\nb\n"));
        f.run(ALL);
        assert_eq!(text(&f), "b\n".repeat(n));
        undo(&mut f);
        undo(&mut f);
        assert_eq!(text(&f), "a\n".repeat(n));
        // As many as are kept are counted in full.
        let f = fixture(&"a\n".repeat(MAX_KEPT), "a", "b");
        assert!(!f.ide.find_places().unwrap().1.more);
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
    fn the_file_loses_the_keyboard_before_the_field_gets_it() {
        use crate::testing::{place, window};
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.open_for_user(&f.path("a.txt"));
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), crate::commands::Place::Editor);
        rt.update(|s, tx| run_command(s, "actions.find", tx));
        rt.frame(0.02);
        // The first frame with the bar: neither has it, as the field may turn out to have no room.
        let has = |rt: &mut rune::Runtime<Ide>| {
            let has = std::cell::Cell::new((true, true));
            rt.update(|_, tx| {
                has.set((tx.focus_within("editor/code"), tx.focus_within(QUERY)));
            });
            has.get()
        };
        assert_eq!(has(&mut rt), (false, false));
        // Here no window says that the frame was shown.
        for id in rt.core_mut().take_after_presented() {
            let shown = rune::PresentedOutcome::Presented(None);
            rt.core_mut().answer_after_presented(id, shown);
        }
        rt.frame(0.02);
        assert_eq!(has(&mut rt), (false, true));
        rt.key(KeyEvent {
            key: Key::Text("q".into()),
            mods: Mods::NONE,
        });
        rt.frame(0.1);
        assert_eq!(rt.state.find.as_ref().unwrap().query.text, "q");
        assert_eq!(rt.state.docs[0].text.text, "text\n");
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
    fn replace_one_with_an_anchor() {
        // What follows the first match is at the start of the line once that is gone.
        let mut f = regex("aa\naa", "^a", "");
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("a\naa", 0..1));
        let mut f = regex("aa\naa", "^a", "x");
        f.run(ONE);
        assert_eq!((text(&f), selected(&f)), ("xa\naa", 3..4));
        f.run(ONE);
        assert_eq!(text(&f), "xa\nxa");
    }

    #[test]
    fn undo_of_replace_all_puts_the_selection_back() {
        let mut f = fixture("ab ab ab", "ab", "long");
        f.run(NEXT);
        assert_eq!(selected(&f), 3..5);
        f.run(ALL);
        undo(&mut f);
        assert_eq!((text(&f), selected(&f)), ("ab ab ab", 3..5));
    }

    #[test]
    fn replace_takes_away_a_diff_that_covers_the_text() {
        for id in [ONE, ALL] {
            let mut f = fixture("ab ab", "ab", "x");
            f.ide.following.cover(&f.ide.docs[0].path);
            // A replace that changes nothing leaves it.
            f.ide.docs[0].text.set_caret(1);
            f.run(ONE);
            assert!(f.ide.following.covers(&f.ide.docs[0].path));
            f.run(id);
            assert!(!f.ide.following.covers(&f.ide.docs[0].path), "{id}");
        }
    }

    #[test]
    fn replace_all_does_not_make_a_text_too_large_to_open() {
        let with = "y".repeat(crate::doc::MAX_LEN as usize / 2);
        let mut f = fixture("x x x", "x", &with);
        f.run(ALL);
        assert_eq!(text(&f), "x x x");
        assert!(f.ide.notice.as_ref().unwrap().contains("5 MB"));
    }
    #[test]
    fn alt_and_a_letter_change_the_search_in_the_bar_only() {
        use crate::testing::window;
        let mut f = fixture("ab AB", "ab", "x");
        f.run("editor.action.startFindReplaceAction");
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(crate::app::on_key);
        let alt = Mods {
            alt: true,
            ..Mods::NONE
        };
        let mut press = |at: &'static str, key: &str| {
            rt.update(move |_, tx| tx.focus(at, false));
            rt.frame(0.1);
            rt.key(KeyEvent {
                key: Key::Text(key.into()),
                mods: alt,
            });
            rt.frame(0.1);
            let o = &rt.state.find.as_ref().unwrap().options;
            (o.case, o.word, o.regex)
        };
        assert_eq!(press("editor/code", "c"), (false, false, false));
        assert_eq!(press(QUERY, "c"), (true, false, false));
        assert_eq!(press("find/replace", "w"), (true, true, false));
        assert_eq!(press(QUERY, "r"), (true, true, true));
        assert_eq!(press(QUERY, "c"), (false, true, true));
    }
}
