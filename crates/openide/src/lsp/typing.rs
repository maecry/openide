//! Completion and parameter hints. A server answers about the text that it had, so what it says is
//! looked at again in the text there is now, both as it comes and as it is accepted.

use std::cmp::Reverse;
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use lsp_types::{CompletionItem, CompletionTextEdit, InsertTextFormat, Position};
use rune::{Align, Cx, El, Key, KeyEvent, Mods, ScrollSpec, Side, Span, TextEdit, Tx, col, text};
use rune_kit::headless::score_combobox_match;
use rune_kit::list_nav::{NavAction, NavPolicy};
use rune_kit::{HoverCard, Kit, Placement, PopupItem, PopupList};
use serde_json::{Value, json};

use super::client::{Ask, Client};
use super::transport::fit;
use super::uri::uri_of;
use crate::app::{EDITOR, Ide};
use crate::doc::Doc;
use crate::lines::Part;
use crate::text_pos::{Change, Lines, Spot, Unit, apply};

const LIMIT: Duration = Duration::from_secs(10);
/// Of a server's list. What comes after them is asked for again with the next letter.
const MAX_ITEMS: usize = 2000;
/// Rows that show.
const MAX_SHOWN: usize = 100;
/// Of a label, a detail and what an item is found and sorted by, in bytes.
const MAX_NAME: usize = 200;
/// Of a text that goes into the document, in bytes. An item with a longer one is left out.
const MAX_NEW: usize = 64 * 1024;
/// Of the further changes that an item makes. One with more is left out.
const MAX_EDITS: usize = 100;
/// Of a signature, and of what is said about it, in bytes.
const MAX_SIGNATURE: usize = 2000;
/// Of the characters that a server wants to be asked after.
const MAX_TRIGGERS: usize = 50;

/// The list of completions. Everything around the word must stay as it was when it was asked for.
pub struct Completion {
    pub path: PathBuf,
    /// The byte where the typed word begins.
    pub start: usize,
    /// The text up to `start`.
    pub before: String,
    /// The text after the caret at the time.
    pub after: String,
    /// The caret's column at the time, in UTF-16.
    pub asked: usize,
    /// Their labels and details are fit to be shown.
    pub items: Vec<CompletionItem>,
    /// Those that go with what is typed, the best first.
    pub shown: Vec<usize>,
    /// A place in `shown`.
    pub active: usize,
    pub incomplete: bool,
    /// What `shown` was made for.
    query: Option<String>,
}

pub struct Signature {
    pub path: PathBuf,
    pub caret_line: usize,
    /// Fit to be shown, like `doc`.
    pub label: String,
    /// The parameter being typed, in `label`.
    pub active: Option<Range<usize>>,
    pub doc: String,
}

/// What the last key of the editor does. A change without one is a paste, an undo or the like.
#[derive(Clone, Copy, PartialEq)]
pub enum Typing {
    Text,
    Erase,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Completion,
    Signature,
}

impl Kind {
    fn is(self, ask: &Ask) -> bool {
        match self {
            Kind::Completion => matches!(ask, Ask::Completion { .. }),
            Kind::Signature => matches!(ask, Ask::Signature { .. }),
        }
    }
}

/// Why a server is asked.
#[derive(Clone, Copy)]
enum Why {
    /// A word began, or the user wants it.
    Invoked,
    Character(char),
    /// For more, or for the change of a hint that shows.
    Again,
}

pub(super) fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn word_start(text: &str, at: usize) -> usize {
    text[..at].trim_end_matches(is_word).len()
}

fn cut(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].to_owned()
}

/// Fit to be shown in one row.
fn name(text: &str) -> String {
    fit(text, MAX_NAME, 8 * MAX_NAME).replace('\n', " ")
}

impl Completion {
    /// For the tests of what else shows then.
    #[cfg(test)]
    pub(super) fn empty() -> Completion {
        Completion {
            path: PathBuf::new(),
            start: 0,
            before: String::new(),
            after: String::new(),
            asked: 0,
            items: Vec::new(),
            shown: Vec::new(),
            active: 0,
            incomplete: false,
            query: None,
        }
    }

    /// What is typed of the word up to the caret. `None` if anything else changed, or if the caret
    /// is somewhere else.
    fn typed<'a>(&self, text: &'a str, caret: usize) -> Option<&'a str> {
        let word = text.strip_prefix(&*self.before)?;
        let word = word.strip_suffix(&*self.after)?;
        let typed = word.get(..caret.checked_sub(self.start)?)?;
        word.chars().all(is_word).then_some(typed)
    }

    fn filter(&mut self, query: String) {
        let low = query.to_lowercase();
        let all = self.items.iter().enumerate();
        let mut found: Vec<_> = all
            .filter_map(|(i, item)| {
                let name = item.filter_text.as_ref().unwrap_or(&item.label);
                let score = match low.is_empty() {
                    true => 0,
                    false => score_combobox_match(&low, name)?,
                };
                let order = item.sort_text.as_ref().unwrap_or(&item.label);
                // The score knows no capitals.
                let as_typed = name.starts_with(&query);
                Some((Reverse((as_typed, score)), order, i))
            })
            .collect();
        found.sort_unstable();
        self.shown = found.iter().take(MAX_SHOWN).map(|f| f.2).collect();
        let preselected = |&i: &usize| self.items[i].preselect == Some(true);
        self.active = self.shown.iter().position(preselected).unwrap_or(0);
        self.query = Some(query);
    }
}

/// The new text and caret. `None` if the text is not the one that the item is for, or the item's
/// places do not fit it: nothing is put near where a server may have meant it.
pub fn accept(
    text: &str,
    caret: usize,
    c: &Completion,
    item: &CompletionItem,
) -> Option<(String, usize)> {
    c.typed(text, caret)?;
    let lines = Lines::new(text);
    let spot = |at: Position| Spot {
        line: at.line as usize,
        col: at.character as usize,
    };
    let caret_spot = lines.spot(caret, Unit::Utf16);
    let edit = item.text_edit.as_ref().map(|edit| match edit {
        CompletionTextEdit::Edit(e) => (e.range, &e.new_text),
        CompletionTextEdit::InsertAndReplace(e) => (e.insert, &e.new_text),
    });
    let (start, new) = match edit {
        None => {
            let new = item.insert_text.as_ref().unwrap_or(&item.label);
            (lines.spot(c.start, Unit::Utf16), new)
        }
        Some((range, new)) => {
            // In the line as it was then, around the caret of then.
            let rest = c.after.split('\n').next().unwrap_or_default();
            let last = c.asked + rest.encode_utf16().count();
            let (from, to) = (range.start.character as usize, range.end.character as usize);
            let one_line = [range.start.line, range.end.line].map(|l| l as usize);
            if one_line != [caret_spot.line; 2] || from > c.asked || !(c.asked..=last).contains(&to)
            {
                return None;
            }
            (spot(range.start), new)
        }
    };
    let clean = |new: &str| {
        let new = new.replace("\r\n", "\n").replace('\r', "\n");
        new.replace('\0', "")
    };
    let more = item.additional_text_edits.iter().flatten();
    let mut changes: Vec<_> = more
        .map(|e| Change {
            start: spot(e.range.start),
            end: spot(e.range.end),
            new: clean(&e.new_text),
        })
        .collect();
    let spots = changes.iter().flat_map(|c| [c.start, c.end]);
    let spots: Vec<_> = spots.chain([start]).collect();
    let bytes = lines.exact(&spots, Unit::Utf16)?;
    let (first, more) = bytes.split_last()?;
    let fits = |[from, to]: &[usize; 2]| from <= to && *to <= c.start.min(*first);
    if *first > caret || !more.as_chunks::<2>().0.iter().all(fits) {
        return None;
    }
    let mut new = clean(new);
    if item.insert_text_format == Some(InsertTextFormat::SNIPPET) {
        new = without_marks(&new);
    }
    changes.push(Change {
        start,
        end: caret_spot,
        new,
    });
    let after = text.len() - caret;
    let text = apply(text, &changes, Unit::Utf16).ok()?;
    let caret = text.len() - after;
    Some((text, caret))
}

/// A snippet as plain text: of `$1`, `${1:x}` and `${1|x,y|}` only an `x` stays.
fn without_marks(snippet: &str) -> String {
    let mut out = String::new();
    let (mut rest, mut open) = (snippet, 0);
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\\' if rest.starts_with(['$', '}', '\\']) => {
                out += &rest[..1];
                rest = &rest[1..];
            }
            '}' if open > 0 => open -= 1,
            '$' => {
                let inner = rest.strip_prefix('{').unwrap_or(rest);
                let number = inner.starts_with(|c: char| c.is_ascii_digit());
                let name = |c: char| c.is_ascii_digit() || !number && (is_word(c) && c.is_ascii());
                let after = inner.trim_start_matches(name);
                if after.len() == inner.len() {
                    out.push('$');
                } else if inner.len() == rest.len() {
                    rest = after;
                } else if let Some(after) = after.strip_prefix(':') {
                    open += 1;
                    rest = after;
                } else {
                    // The end, the choices, or a rule that changes a variable.
                    let (inside, after) = after.split_once('}').unwrap_or((after, ""));
                    if let Some(choices) = inside.strip_prefix('|') {
                        out += choices.split([',', '|']).next().unwrap_or_default();
                    }
                    rest = after;
                }
            }
            _ => out.push(c),
        }
    }
    out
}

/// The items that can be used, and whether there may be more.
fn read_items(mut reply: Value) -> (Vec<CompletionItem>, bool) {
    let mut incomplete = reply["isIncomplete"] == true;
    let list = match reply.get_mut("items") {
        Some(items) => items.take(),
        None => reply,
    };
    let Value::Array(mut list) = list else {
        return (Vec::new(), false);
    };
    incomplete |= list.len() > MAX_ITEMS;
    list.truncate(MAX_ITEMS);
    (list.into_iter().filter_map(read_item).collect(), incomplete)
}

fn read_item(item: Value) -> Option<CompletionItem> {
    const USED: [&str; 9] = [
        "label",
        "detail",
        "preselect",
        "sortText",
        "filterText",
        "insertText",
        "insertTextFormat",
        "textEdit",
        "additionalTextEdits",
    ];
    let Value::Object(mut item) = item else {
        return None;
    };
    item.retain(|name, _| USED.contains(&name.as_str()));
    let edits = item.get("additionalTextEdits").and_then(Value::as_array);
    if edits.is_some_and(|all| all.len() > MAX_EDITS) {
        return None;
    }
    let mut item: CompletionItem = serde_json::from_value(Value::Object(item)).ok()?;
    let given = |text: Option<String>| text.filter(|t| !t.is_empty());
    item.insert_text = given(item.insert_text);
    let new = match &item.text_edit {
        Some(CompletionTextEdit::Edit(e)) => &e.new_text,
        Some(CompletionTextEdit::InsertAndReplace(e)) => &e.new_text,
        None => item.insert_text.as_ref().unwrap_or(&item.label),
    };
    let more = item.additional_text_edits.iter().flatten();
    if more
        .map(|e| &e.new_text)
        .chain([new])
        .any(|new| new.len() > MAX_NEW)
    {
        return None;
    }
    // Before the label is made fit to be shown: these take it as it is.
    if item.text_edit.is_none() && item.insert_text.is_none() {
        item.insert_text = Some(item.label.clone());
    }
    for text in [&mut item.filter_text, &mut item.sort_text] {
        let given = given(text.take());
        *text = Some(cut(given.as_ref().unwrap_or(&item.label), MAX_NAME));
    }
    item.label = name(&item.label);
    item.detail = item.detail.map(|d| name(&d));
    (!item.label.is_empty()).then_some(item)
}

/// The signature that counts: its label, the parameter being typed, and what is said about it.
fn read_signature(reply: &Value) -> Option<(String, Option<Range<usize>>, String)> {
    let show = |text: &str| fit(text, MAX_SIGNATURE, 8 * MAX_SIGNATURE);
    let index = |v: &Value| usize::try_from(v.as_u64()?).ok();
    let all = reply["signatures"].as_array()?;
    let one = index(&reply["activeSignature"]).and_then(|n| all.get(n));
    let one = one.or(all.first())?;
    let raw = one["label"].as_str()?;
    let label = show(raw);
    // Without a number it is the first. Null is none of them.
    let given = one.get("activeParameter").or(reply.get("activeParameter"));
    let n = given.map_or(Some(0), index);
    let raw = &raw[..raw.floor_char_boundary(8 * MAX_SIGNATURE)];
    let all = one["parameters"].as_array();
    let active = all.zip(n).and_then(|(all, n)| {
        let at = parameter(raw, all, n)?;
        // What is shown may have other lengths.
        let rest = label.get(show(&raw[..at.start]).len()..)?;
        let start = label.len() - rest.trim_start().len();
        let shown = show(&raw[at]);
        let there = !shown.is_empty() && label[start..].starts_with(&shown);
        there.then(|| start..start + shown.len())
    });
    let doc = &one["documentation"];
    let doc = doc.as_str().or(doc["value"].as_str()).unwrap_or_default();
    (!label.is_empty()).then(|| (label, active, show(doc)))
}

/// Where the parameter is in the label.
fn parameter(label: &str, all: &[Value], n: usize) -> Option<Range<usize>> {
    if let Some(two) = all.get(n)?["label"].as_array() {
        let byte = |n: &Value| {
            let (mut left, n) = (label, n.as_u64()?);
            let mut units = 0;
            while units < n {
                let c = left.chars().next()?;
                units += c.len_utf16() as u64;
                left = &left[c.len_utf8()..];
            }
            (units == n).then_some(label.len() - left.len())
        };
        let (start, end) = (byte(two.first()?)?, byte(two.get(1)?)?);
        return (start < end).then_some(start..end);
    }
    // Each comes after the one before: a short name may also be a part of another.
    let mut at = label.find('(').map_or(0, |at| at + 1);
    let mut found = None;
    for one in &all[..=n] {
        let name = one["label"].as_str()?;
        let start = at + label[at..].find(name)?;
        at = start + name.len();
        found = Some(start..at);
    }
    found
}

/// Whether a server wants to be asked after this character.
fn is_trigger(all: &Option<Vec<String>>, c: char) -> bool {
    let mut all = all.iter().flatten().take(MAX_TRIGGERS);
    all.any(|t| t.chars().eq([c]))
}

fn line_of(doc: &Doc) -> usize {
    let before = &doc.text.text.as_bytes()[..doc.text.focus];
    before.iter().filter(|b| **b == b'\n').count()
}

impl Ide {
    /// The document in front, if the user sees its text and nothing lies over that.
    pub(super) fn shown_doc(&self) -> Option<&Doc> {
        self.active_doc().filter(|doc| self.is_uncovered(doc))
    }

    /// Whether nothing lies over the text of a document in front.
    pub(super) fn is_uncovered(&self, doc: &Doc) -> bool {
        !self.has_overlay()
            && self.scm.shown.is_none()
            && !self.following.covers(&doc.path)
            && !doc.text.is_composing()
    }

    /// The same, if a list or a hint may come up at its one caret.
    fn typed_in(&self) -> Option<&Doc> {
        let one = |edit: &TextEdit| edit.anchor == edit.focus && edit.carets().len() == 1;
        self.shown_doc().filter(|doc| one(&doc.text))
    }

    fn ask(&mut self, kind: Kind, why: Why) {
        if self.lsp.clients.is_empty() {
            return;
        }
        let Some(doc) = self.typed_in() else {
            return;
        };
        let (path, at) = (doc.path.clone(), doc.text.focus);
        let able = |c: &Client| match kind {
            Kind::Completion => c.caps.completion_provider.is_some(),
            Kind::Signature => c.caps.signature_help_provider.is_some(),
        };
        // Before the text is copied and sent. A document that is not open there yet has no server.
        if self.server_for(&path).is_some_and(|c| !able(c)) {
            return;
        }
        let Some(sent) = self.active_doc().map(|d| d.text.text.clone()) else {
            return;
        };
        let now = Instant::now();
        let retrigger = self.lsp.signature.is_some();
        let Some(client) = self.server_to_ask(&path, &sent, now) else {
            return;
        };
        if !able(client) {
            return;
        }
        let spot = Lines::new(&sent).spot(at, Unit::Utf16);
        let mut context = match why {
            Why::Invoked => json!({"triggerKind": 1}),
            Why::Character(c) => json!({"triggerKind": 2, "triggerCharacter": c}),
            Why::Again => json!({"triggerKind": 3}),
        };
        let uri = uri_of(&path);
        let (method, ask) = match kind {
            Kind::Completion => (
                "textDocument/completion",
                Ask::Completion { path, sent, at },
            ),
            Kind::Signature => {
                context["isRetrigger"] = json!(retrigger);
                (
                    "textDocument/signatureHelp",
                    Ask::Signature { path, sent, at },
                )
            }
        };
        client.cancel(|ask| kind.is(ask));
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": spot.line, "character": spot.col},
            "context": context,
        });
        client.request(method, params, ask, LIMIT, now);
    }

    /// A hint shows, or is on its way: the call may end before the answer comes.
    fn has_hint(&self) -> bool {
        let mut all = self.lsp.clients.iter();
        self.lsp.signature.is_some() || all.any(|c| c.is_waiting(|ask| Kind::Signature.is(ask)))
    }

    /// Asks for completions at the caret.
    pub fn suggest(&mut self) {
        self.ask(Kind::Completion, Why::Invoked);
    }

    pub fn parameter_hints(&mut self) {
        self.ask(Kind::Signature, Why::Invoked);
    }

    /// For each change that the editor makes to its text.
    pub fn text_changed(&mut self) {
        match self.lsp.typing.take() {
            Some(Typing::Text) => self.typed(),
            Some(Typing::Erase) => {
                self.filter_completion();
                if self.lsp.completion.as_ref().is_some_and(|c| c.incomplete) {
                    self.ask(Kind::Completion, Why::Again);
                }
                if self.has_hint() {
                    self.ask(Kind::Signature, Why::Again);
                }
            }
            None => self.close_completion(),
        }
    }

    /// The user has typed the character before the caret.
    pub fn typed(&mut self) {
        let Some(doc) = self.typed_in() else {
            return self.close_completion();
        };
        let before = &doc.text.text[..doc.text.focus];
        let Some(c) = before.chars().next_back() else {
            return;
        };
        let begins = !is_word(c) || word_start(before, before.len()) + c.len_utf8() == before.len();
        let path = doc.path.clone();
        let caps = self.server_for(&path).map(|client| &client.caps);
        let complete = caps.and_then(|c| c.completion_provider.as_ref());
        let complete = complete.is_some_and(|o| is_trigger(&o.trigger_characters, c));
        let signature = caps.and_then(|c| c.signature_help_provider.as_ref());
        let [hint, hint_again] = signature.map_or([false; 2], |o| {
            [&o.trigger_characters, &o.retrigger_characters].map(|all| is_trigger(all, c))
        });

        let was = self.lsp.completion.as_ref().map(|c| c.incomplete);
        if is_word(c) {
            self.filter_completion();
        } else {
            self.close_completion();
        }
        match was {
            Some(true) if is_word(c) => self.ask(Kind::Completion, Why::Again),
            Some(false) if is_word(c) => {}
            _ if complete => self.ask(Kind::Completion, Why::Character(c)),
            // A number is no name.
            _ if is_word(c) && begins && !c.is_numeric() => self.suggest(),
            _ => {}
        }

        let shows = self.has_hint();
        if hint || shows && hint_again {
            self.ask(Kind::Signature, Why::Character(c));
        } else if shows && !is_word(c) {
            // Such as the bracket that ends the call.
            self.ask(Kind::Signature, Why::Again);
        }
    }

    /// Takes in an answer, if it is about the text and the place there are now.
    pub fn take_typing_answer(&mut self, ask: Ask, reply: Value) {
        match ask {
            Ask::Completion { path, sent, at } => {
                let start = word_start(&sent, at);
                let (items, incomplete) = read_items(reply);
                self.lsp.completion = Some(Completion {
                    path,
                    start,
                    before: sent[..start].to_owned(),
                    after: sent[at..].to_owned(),
                    asked: Lines::new(&sent).spot(at, Unit::Utf16).col,
                    items,
                    shown: Vec::new(),
                    active: 0,
                    incomplete,
                    query: None,
                });
                // Letters typed since: the names for them may be among those left out.
                let more = incomplete && self.is_past(at);
                self.filter_completion();
                if more {
                    self.ask(Kind::Completion, Why::Again);
                }
            }
            Ask::Signature { path, sent, at } => {
                let line = self.typed_in().and_then(|doc| {
                    let now = doc.text.text.get(at..doc.text.focus)?;
                    let same = doc.path == path && doc.text.text[..at] == sent[..at];
                    (same && !now.contains('\n')).then(|| line_of(doc))
                });
                let found = line.zip(read_signature(&reply));
                self.lsp.signature = found.map(|(caret_line, (label, active, doc))| Signature {
                    path,
                    caret_line,
                    label,
                    active,
                    doc,
                });
            }
            _ => {}
        }
    }

    /// Whether the caret is in the word of the list, but no longer at this byte.
    fn is_past(&self, at: usize) -> bool {
        let list = self.lsp.completion.as_ref();
        let both = list.zip(self.typed_in()).filter(|(c, d)| c.path == d.path);
        both.is_some_and(|(c, d)| {
            let word = c.typed(&d.text.text, d.text.focus);
            d.text.focus != at && word.is_some_and(|w| !w.is_empty() || self.opens_list(c))
        })
    }

    /// Makes the list go with what is typed now, or closes it. Whether it changed.
    fn filter_completion(&mut self) -> bool {
        let Some(mut c) = self.lsp.completion.take() else {
            return false;
        };
        let doc = self.typed_in().filter(|d| d.path == c.path);
        let query = doc.and_then(|d| c.typed(&d.text.text, d.text.focus));
        let old = c.query.as_deref();
        if query.is_some() && query == old {
            self.lsp.completion = Some(c);
            return false;
        }
        // One that is erased is left, but after a trigger character the list is there without one.
        let erased = query == Some("") && old.is_some();
        let left = erased && !self.opens_list(&c);
        if let Some(query) = query.filter(|_| !left).map(str::to_owned) {
            c.filter(query);
            if !c.shown.is_empty() {
                self.lsp.completion = Some(c);
                return true;
            }
        }
        self.close_completion();
        true
    }

    /// Whether the character before the word is one that opens a list.
    fn opens_list(&self, c: &Completion) -> bool {
        let mut all = self.lsp.clients.iter();
        let caps = all.find(|s| s.docs.contains_key(&c.path)).map(|s| &s.caps);
        let caps = caps.and_then(|caps| caps.completion_provider.as_ref());
        let before = c.before.chars().next_back();
        caps.zip(before)
            .is_some_and(|(o, c)| is_trigger(&o.trigger_characters, c))
    }

    /// For `app::timers`: closes the list and the hint once the caret or the keyboard has left them,
    /// also before anything of a dialog shows. Whether something changed.
    pub fn check_typing(&mut self, in_editor: bool) -> bool {
        // The key changed nothing, and the next change is not its.
        self.lsp.typing = None;
        let mut hit = false;
        if !in_editor && self.lsp.completion.is_some() {
            self.close_completion();
            hit = true;
        }
        hit |= self.filter_completion();
        if let Some(sign) = &self.lsp.signature {
            let is_there = |d: &Doc| d.path == sign.path && line_of(d) == sign.caret_line;
            if !in_editor || !self.typed_in().is_some_and(is_there) {
                self.close_signature();
                hit = true;
            }
        }
        hit
    }

    /// And no answer that is on its way opens it again.
    pub fn close_completion(&mut self) {
        self.lsp.completion = None;
        self.forget_asked(Kind::Completion);
    }

    pub fn close_signature(&mut self) {
        self.lsp.signature = None;
        self.forget_asked(Kind::Signature);
    }

    fn forget_asked(&mut self, kind: Kind) {
        for client in &mut self.lsp.clients {
            client.cancel(|ask| kind.is(ask));
        }
    }

    /// Puts the active row into the text, as one undo step.
    pub fn accept_completion(&mut self) {
        let completion = self.lsp.completion.take();
        self.close_completion();
        let front = self.typed_in().map(|d| &d.path);
        let Some(c) = completion.filter(|c| front == Some(&c.path)) else {
            return;
        };
        let Some(&i) = c.shown.get(c.active) else {
            return;
        };
        self.edit_text(|e| {
            let (text, at) = accept(e.text, e.focus, &c, &c.items[i])?;
            Some(Part {
                text,
                anchor: at,
                focus: at,
            })
        });
    }
}

/// Before the editor gets the key: the keys of the open list, and Escape.
pub fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    // With Ctrl and Alt it is AltGr.
    let types = ev.mods.alt || !ev.mods.ctrl && !ev.mods.cmd;
    s.lsp.typing = match ev.key {
        Key::Text(_) if types => Some(Typing::Text),
        Key::Backspace => Some(Typing::Erase),
        _ => None,
    };
    // An input method has its own list, and the same keys for it.
    if ev.mods != Mods::NONE || s.active_doc().is_none_or(|d| d.text.is_composing()) {
        return false;
    }
    let Some(c) = &mut s.lsp.completion else {
        let hint = s.lsp.signature.is_some();
        if ev.key != Key::Escape || !hint && s.lsp.hover.is_none() {
            return false;
        }
        match hint {
            true => s.close_signature(),
            false => s.close_hover(),
        }
        return true;
    };
    match NavPolicy::search_list(false).decode(ev, 10) {
        _ if ev.key == Key::Tab => s.accept_completion(),
        Some(NavAction::Activate) => s.accept_completion(),
        Some(NavAction::Escape) => s.close_completion(),
        Some(NavAction::Move { step, .. }) => {
            if let Some(to) = step.target(Some(c.active), c.shown.len(), true) {
                c.active = to;
            }
        }
        _ => return false,
    }
    s.run_effects(tx);
    true
}

/// The list below the caret, and the signature above it.
pub fn view(s: &Ide, cx: &Cx<Ide>, k: &Kit, layer: &mut Vec<El>) {
    if s.lsp.completion.is_none() && s.lsp.signature.is_none() {
        return;
    }
    let Some(caret) = cx.caret(s.editor_key(EDITOR)) else {
        return;
    };
    if let Some(sign) = &s.lsp.signature {
        // With the list below the caret it must fit above it, also in the first line of a file.
        let alone = s.lsp.completion.is_none();
        let part = |key: &str, max: f32, text: El| {
            let scroll = ScrollSpec {
                stick_bottom: false,
            };
            col()
                .key(format!("lsp/signature-{key}"))
                .w_full()
                .max_h(max)
                .scroll(scroll)
                .child(text.wrap_anywhere())
        };
        let mut label = text(sign.label.clone())
            .font(k.ty.mono)
            .color(k.c.text_base);
        if let Some(at) = &sign.active {
            let bold = Span::new(at.start, at.end).bold().color(k.c.text_accent);
            label = label.spans(vec![bold]);
        }
        let doc = (alone && !sign.doc.is_empty()).then(|| {
            let doc = text(sign.doc.clone()).font(k.ty.small);
            part("doc", 120.0, doc.color(k.c.text_muted))
        });
        let label = part("label", if alone { 120.0 } else { 50.0 }, label);
        HoverCard::new("lsp/signature")
            .label("Parameters")
            .role("note")
            .anchor_rect(caret)
            .placement(Placement::TopStart)
            // Not the body alone: above the first line there is no room in it.
            .boundary(s.editor_key("editor/group"))
            .max_width(560.0)
            .open(true)
            .child(col().gap(6.0).padding(4.0).child(label).children(doc))
            .build_overlay(k, layer);
    }
    if let Some(c) = &s.lsp.completion {
        let rows = c.shown.iter().enumerate().map(|(n, &i)| {
            let item = &c.items[i];
            let detail = item.detail.as_deref().unwrap_or_default();
            PopupItem::new(n.to_string(), &item.label).description(detail)
        });
        PopupList::new("suggest/list", "")
            .anchored_rect(caret, Side::Bottom, Align::Start, 4.0)
            .boundary(s.editor_key("editor/body"))
            .width(420.0)
            .max_height(240.0)
            .label("Suggestions")
            .items(rows)
            .active(Some(c.active))
            .non_blocking_dismiss(true)
            .on_close(Ide::close_completion)
            .on_choose(|s: &mut Ide, n: &str, tx: &mut Tx| {
                if let (Some(c), Ok(n)) = (&mut s.lsp.completion, n.parse()) {
                    c.active = n;
                }
                s.accept_completion();
                s.run_effects(tx);
            })
            .build(k, layer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Confirm, Effect, Overlay};
    use crate::commands::{Place, applies};
    use crate::lsp::client::State;
    use crate::quick_open::Picker;
    use crate::testing::{Fixture, click, live_window, place, poll_until, told};
    use rune::{Ime, Runtime};
    use std::sync::{Arc, Mutex};

    const COMPLETION: &str = "textDocument/completion";
    const SIGNATURE: &str = "textDocument/signatureHelp";
    const SUGGEST: &str = "editor.action.triggerSuggest";
    const PARAMETERS: &str = "editor.action.triggerParameterHints";

    type Log = Arc<Mutex<Vec<String>>>;

    fn item(value: Value) -> CompletionItem {
        read_item(value).expect("it can be used")
    }

    /// The list for the word before the caret at the end of `text`.
    fn list(text: &str) -> Completion {
        list_at(text, text.len())
    }

    fn list_at(text: &str, at: usize) -> Completion {
        let start = word_start(text, at);
        Completion {
            start,
            before: text[..start].into(),
            after: text[at..].into(),
            asked: Lines::new(text).spot(at, Unit::Utf16).col,
            ..Completion::empty()
        }
    }

    fn range(line: u32, from: u32, to: u32) -> Value {
        json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}})
    }

    fn edit(range: Value, new: &str) -> Value {
        json!({"range": range, "newText": new})
    }

    fn with_edit(range: Value, new: &str) -> CompletionItem {
        item(json!({"label": new, "textEdit": edit(range, new)}))
    }

    #[test]
    fn accept_cases() {
        #[track_caller]
        fn check(asked: &str, now: &str, item: &CompletionItem, want: Option<&str>) {
            let got = accept(now, now.len(), &list(asked), item);
            let want = want.map(|text| (text.to_owned(), text.len()));
            assert_eq!(got, want);
        }
        let len = with_edit(range(0, 2, 4), "len()");
        check("é.le", "é.le", &len, Some("é.len()"));
        // One more letter since, and one less.
        check("é.le", "é.len", &len, Some("é.len()"));
        check("é.le", "é.l", &len, Some("é.len()"));
        check(
            "😀.le",
            "😀.le",
            &with_edit(range(0, 3, 5), "len()"),
            Some("😀.len()"),
        );
        let plain = item(json!({"label": "len (a method)", "insertText": "len"}));
        check("é.le", "é.le", &plain, Some("é.len"));
        check(
            "é.le",
            "é.le",
            &item(json!({"label": "len"})),
            Some("é.len"),
        );
        // The start of the edit may lie before the word.
        check(
            "p.le",
            "p.le",
            &with_edit(range(0, 1, 4), "->len"),
            Some("p->len"),
        );
        // Of two places the one that inserts, and what is behind the caret stays.
        let both = json!({"newText": "len", "insert": range(0, 2, 4), "replace": range(0, 2, 6)});
        let both = item(json!({"label": "len", "textEdit": both}));
        let c = list_at("é.leab;\n", "é.le".len());
        let got = accept("é.leab;\n", "é.le".len(), &c, &both);
        assert_eq!(got, Some(("é.lenab;\n".into(), "é.len".len())));
        // Line breaks as the document has them, and no NUL.
        let odd = item(json!({"label": "x", "insertText": "a\r\nb\rc\0d"}));
        check("x", "x", &odd, Some("a\nb\ncd"));

        // Further changes, before the word only.
        let more = |edits: Value| {
            item(
                json!({"label": "len", "additionalTextEdits": edits, "textEdit": edit(range(1, 2, 4), "len")}),
            )
        };
        let import = more(json!([edit(range(0, 0, 0), "use a;\n")]));
        check("\nv.le", "\nv.le", &import, Some("use a;\n\nv.len"));
        let arrow = more(json!([edit(range(1, 1, 2), "->")]));
        check("\nv.le", "\nv.le", &arrow, Some("\nv->len"));
        let bad = [
            json!([edit(range(1, 3, 3), "x")]),
            json!([edit(range(1, 1, 3), "x")]),
            json!([edit(range(2, 0, 0), "x")]),
            json!([edit(range(0, 1, 1), "x")]),
            json!([edit(range(1, 2, 1), "x")]),
            json!([edit(range(1, 0, 2), "x"), edit(range(1, 1, 2), "y")]),
        ];
        for bad in bad {
            check("\nv.le", "\nv.le", &more(bad), None);
        }
        let below = more(json!([edit(range(2, 0, 0), "x")]));
        let c = list_at("\nv.le\n", 5);
        assert_eq!(accept("\nv.le\n", 5, &c, &below), None);
    }

    /// Nothing is put near a place that is not there.
    #[test]
    fn a_place_that_does_not_fit_changes_nothing() {
        let c = list("a\n😀.le");
        let text = "a\n😀.le";
        let two_lines =
            json!({"start": {"line": 0, "character": 0}, "end": {"line": 1, "character": 5}});
        let backwards =
            json!({"start": {"line": 1, "character": 5}, "end": {"line": 1, "character": 3}});
        for bad in [
            range(7, 0, 5),
            range(0, 0, 1),
            range(1, 3, 99),
            range(1, 99, 99),
            // Ends before the caret, begins after it, begins inside a character.
            range(1, 3, 4),
            range(1, 6, 6),
            range(1, 1, 5),
            two_lines,
            backwards,
            range(u32::MAX, u32::MAX, u32::MAX),
        ] {
            let item = with_edit(bad.clone(), "len");
            assert_eq!(accept(text, text.len(), &c, &item), None, "{bad}");
        }
        // The document changed before the word or after it, or the caret is elsewhere.
        let good = with_edit(range(1, 3, 5), "len");
        assert!(accept(text, text.len(), &c, &good).is_some());
        for (text, at) in [
            ("b\n😀.le", 9),
            ("a\n😀.le;", 9),
            ("a\n😀.l e", 10),
            (text, 6),
            (text, 0),
            ("", 0),
        ] {
            assert_eq!(accept(text, at, &c, &good), None, "{text:?} {at}");
        }
    }

    #[test]
    fn many_changes_on_a_long_line_are_quick() {
        let text = format!("{}.le", "é".repeat(200_000));
        let more: Vec<_> = (0..100)
            .map(|i| edit(range(0, 1999 * i, 1999 * i), "x"))
            .collect();
        let item = item(json!({"label": "len", "additionalTextEdits": more}));
        let start = Instant::now();
        let (new, _) = accept(&text, text.len(), &list(&text), &item).unwrap();
        assert_eq!(new.len(), text.len() + 101);
        assert!(start.elapsed().as_millis() < 400);
    }

    #[test]
    fn snippet_marks_are_removed() {
        for (snippet, plain) in [
            ("foo(${1:x})$0", "foo(x)"),
            ("a$1b${2}c", "abc"),
            ("${1:a ${2:b}} {}", "a b {}"),
            (r"\$1 \} \\ \n", r"$1 } \ \n"),
            ("${1|yes,no|}!", "yes!"),
            ("$TM_LINE ${TM_X:d} ${TM_Y/(.*)/x/}", " d "),
            ("5$ $", "5$ $"),
            ("${1:é", "é"),
            ("${1", ""),
        ] {
            assert_eq!(without_marks(snippet), plain, "{snippet}");
        }
        let item = json!({"label": "foo", "insertText": "foo(${1:x})$0", "insertTextFormat": 2});
        let got = accept("fo", 2, &list("fo"), &self::item(item));
        assert_eq!(got, Some(("foo(x)".into(), 6)));
        let plain = json!({"label": "foo", "insertText": "$0", "insertTextFormat": 1});
        let got = accept("fo", 2, &list("fo"), &self::item(plain));
        assert_eq!(got, Some(("$0".into(), 2)));
    }

    fn caps() -> Value {
        json!({
            "textDocumentSync": 1,
            "completionProvider": {"triggerCharacters": ["."]},
            "signatureHelpProvider": {"triggerCharacters": ["(", ","]}
        })
    }

    fn two() -> Value {
        json!([{"label": "push"}, {"label": "len", "detail": "usize"}])
    }

    fn hint(active: usize) -> Value {
        json!({"activeParameter": active, "signatures": [
            {"label": "max(x: A, a: B)", "documentation": "The larger one.",
             "parameters": [{"label": "x: A"}, {"label": [10, 14]}]}
        ]})
    }

    /// `a.rs` with this text and the caret at its end, and a server that answers with these.
    fn open_with(text: &str, mut script: Value) -> (Fixture, Log) {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        std::fs::write(f.path("a.rs"), text).unwrap();
        f.open("a.rs");
        f.ide.docs[0].text.set_caret(text.len());
        if script["capabilities"].is_null() {
            script["capabilities"] = caps();
        }
        let log = f.ide.attach_fake("rs", script);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        (f, log)
    }

    fn open(text: &str) -> (Fixture, Log) {
        open_with(
            text,
            json!({"replies": {COMPLETION: two(), SIGNATURE: hint(1)}}),
        )
    }

    /// As the editor does it.
    fn put(ide: &mut Ide, new: &str, typing: Option<Typing>) {
        let i = ide.active.unwrap();
        ide.docs[i].text.insert(new);
        ide.docs[i].edited = Some(Instant::now());
        ide.lsp.typing = typing;
        ide.text_changed();
    }

    fn type_in(ide: &mut Ide, text: &str) {
        for c in text.chars() {
            put(ide, &c.to_string(), Some(Typing::Text));
        }
    }

    fn erase(ide: &mut Ide) {
        let i = ide.active.unwrap();
        let edit = &mut ide.docs[i].text;
        let at = edit.focus;
        edit.set_selection(at - 1, at);
        put(ide, "", Some(Typing::Erase));
    }

    /// Until all that was asked for has come.
    fn settle(ide: &mut Ide, log: &Log) -> Vec<(String, Value)> {
        let all = told(ide, log);
        poll_until(ide, |s| s.lsp.clients[0].next_limit().is_none());
        all
    }

    fn count(all: &[(String, Value)], method: &str) -> usize {
        all.iter().filter(|(m, _)| m == method).count()
    }

    fn shown(ide: &Ide) -> Vec<&str> {
        let c = ide.lsp.completion.iter();
        c.flat_map(|c| c.shown.iter().map(|&i| c.items[i].label.as_str()))
            .collect()
    }

    #[test]
    fn typing_a_word_asks_once_and_filters() {
        let (mut f, log) = open("v ");
        type_in(&mut f.ide, "l");
        let first = settle(&mut f.ide, &log);
        assert_eq!(shown(&f.ide), ["len"]);
        type_in(&mut f.ide, "e");
        let mut all = settle(&mut f.ide, &log);
        assert_eq!(shown(&f.ide), ["len"]);
        assert_eq!((count(&first, COMPLETION), count(&all, COMPLETION)), (1, 0));
        // The server has the text that it is asked about.
        let methods: Vec<_> = first.iter().rev().take(2).map(|m| m.0.as_str()).collect();
        assert_eq!(methods, [COMPLETION, "textDocument/didChange"]);
        let params = &first.last().unwrap().1;
        assert_eq!(params["position"], json!({"line": 0, "character": 3}));
        assert_eq!(params["context"], json!({"triggerKind": 1}));

        // Letters before the answer only filter it.
        type_in(&mut f.ide, " le");
        all.extend(settle(&mut f.ide, &log));
        assert_eq!(count(&all, COMPLETION), 1);
        assert_eq!(shown(&f.ide), ["len"]);
        type_in(&mut f.ide, "x");
        assert!(f.ide.lsp.completion.is_none(), "nothing goes with it");
        // A number is none, nor is a letter in a word.
        type_in(&mut f.ide, "y 12a");
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 0);
    }

    #[test]
    fn a_trigger_character_opens_the_whole_list() {
        let (mut f, log) = open("v");
        type_in(&mut f.ide, ".");
        let all = settle(&mut f.ide, &log);
        let context = json!({"triggerKind": 2, "triggerCharacter": "."});
        assert_eq!(all.last().unwrap().1["context"], context);
        assert_eq!(shown(&f.ide), ["len", "push"]);
        type_in(&mut f.ide, "p");
        assert_eq!(shown(&f.ide), ["push"]);
        // The word erased, it is the whole list again. Another one than after the dot closes.
        erase(&mut f.ide);
        assert_eq!(shown(&f.ide), ["len", "push"]);
        erase(&mut f.ide);
        assert!(f.ide.lsp.completion.is_none());
        type_in(&mut f.ide, " l");
        settle(&mut f.ide, &log);
        assert_eq!(shown(&f.ide), ["len"]);
        erase(&mut f.ide);
        assert!(f.ide.lsp.completion.is_none());
        type_in(&mut f.ide, ".");
        settle(&mut f.ide, &log);
        assert_eq!(shown(&f.ide).len(), 2);
        // One that is not a letter closes it.
        type_in(&mut f.ide, ";");
        assert!(f.ide.lsp.completion.is_none());
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 0);
    }

    #[test]
    fn a_server_without_completions_is_not_asked() {
        let caps = json!({"textDocumentSync": 1});
        let (mut f, log) = open_with("v", json!({"capabilities": caps}));
        type_in(&mut f.ide, ".l (");
        f.run(SUGGEST);
        f.run(PARAMETERS);
        let all = settle(&mut f.ide, &log);
        assert_eq!(count(&all, COMPLETION) + count(&all, SIGNATURE), 0);
    }

    /// Its answer would be about the text that the file had when it was opened.
    #[test]
    fn a_server_that_hears_of_no_change_is_not_asked_after_one() {
        let caps = json!({"completionProvider": {}});
        let script = json!({"capabilities": caps, "replies": {COMPLETION: two()}});
        let (mut f, log) = open_with("l", script);
        f.run(SUGGEST);
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 1);
        assert_eq!(shown(&f.ide), ["len"]);
        type_in(&mut f.ide, " l");
        f.run(SUGGEST);
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 0);
        assert!(f.ide.lsp.completion.is_none());
    }

    #[test]
    fn an_answer_for_another_text_is_dropped() {
        let changes: [fn(&mut Ide); 5] = [
            |s| s.docs[0].replace_recorded("w l".into(), 3),
            |s| s.docs[0].replace_recorded("v l;".into(), 3),
            |s| s.docs[0].text.set_caret(0),
            |s| s.docs[0].text.set_selection(0, 3),
            |s| s.docs[0].path.set_file_name("b.rs"),
        ];
        for (n, change) in changes.into_iter().enumerate() {
            let (mut f, log) = open("v ");
            type_in(&mut f.ide, "l");
            told(&mut f.ide, &log);
            change(&mut f.ide);
            poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
            assert!(f.ide.lsp.completion.is_none(), "{n}");
        }
    }

    /// The other half of the check: a list that is there already, and Enter.
    #[test]
    fn nothing_is_accepted_into_a_document_that_changed() {
        let (mut f, log) = open("v ");
        type_in(&mut f.ide, "l");
        settle(&mut f.ide, &log);
        f.ide.docs[0].replace_recorded("w l".into(), 3);
        f.ide.accept_completion();
        assert_eq!(f.ide.docs[0].text.text, "w l");
        assert!(f.ide.lsp.completion.is_none());
    }

    #[test]
    fn a_newer_request_cancels_the_older() {
        let (mut f, log) = open_with("l", json!({"ignore": [COMPLETION]}));
        f.run(SUGGEST);
        f.run(SUGGEST);
        f.ide.lsp.clients[0].notify("x/end", Value::Null);
        let sent = |method: &str| -> Vec<Value> {
            let log = log.lock().unwrap();
            let all = log
                .iter()
                .map(|l| serde_json::from_str::<Value>(l).unwrap());
            all.filter(|m| m["method"] == method).collect()
        };
        poll_until(&mut f.ide, |_| !sent("x/end").is_empty());
        let (asked, cancelled) = (sent(COMPLETION), sent("$/cancelRequest"));
        assert_eq!((asked.len(), cancelled.len()), (2, 1));
        assert_eq!(cancelled[0]["params"]["id"], asked[0]["id"]);
        // Nor does one stay open that closing the list took away.
        f.ide.close_completion();
        assert!(f.ide.lsp.clients[0].next_limit().is_none());
    }

    #[test]
    fn an_incomplete_list_is_asked_for_with_each_letter() {
        let list = json!({"isIncomplete": true, "items": two()});
        let (mut f, log) = open_with("v ", json!({"replies": {COMPLETION: list}}));
        type_in(&mut f.ide, "l");
        settle(&mut f.ide, &log);
        type_in(&mut f.ide, "e");
        // The old list stays until the new one comes.
        assert_eq!(shown(&f.ide), ["len"]);
        let all = settle(&mut f.ide, &log);
        assert_eq!(count(&all, COMPLETION), 1);
        let context = json!({"triggerKind": 3});
        assert_eq!(all.last().unwrap().1["context"], context);
        erase(&mut f.ide);
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 1);
        assert_eq!(shown(&f.ide), ["len"]);
    }

    /// All of the word is typed before the first answer comes.
    #[test]
    fn letters_before_an_incomplete_answer_are_asked_about() {
        let list = json!({"isIncomplete": true, "items": two()});
        // Of the first answer something goes with the word, or nothing.
        for (word, left) in [("le", &["len"][..]), ("lx", &[])] {
            let (mut f, log) = open_with("v ", json!({"replies": {COMPLETION: list}}));
            type_in(&mut f.ide, word);
            poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
            let all = settle(&mut f.ide, &log);
            let asked: Vec<_> = all.iter().filter(|(m, _)| m == COMPLETION).collect();
            assert_eq!(asked.len(), 2, "{word}");
            assert_eq!(asked[1].1["position"]["character"], 4);
            assert_eq!(asked[1].1["context"], json!({"triggerKind": 3}));
            assert_eq!(shown(&f.ide), left);
            let c = f.ide.lsp.completion.as_ref();
            assert!(c.is_none_or(|c| c.asked == 4), "the second answer");
        }
    }

    /// No list shows as the letter is erased, and the answer is about it.
    #[test]
    fn a_letter_erased_before_an_incomplete_answer_is_asked_about() {
        let list = json!({"isIncomplete": true, "items": two()});
        let (mut f, log) = open_with("v", json!({"replies": {COMPLETION: list}}));
        type_in(&mut f.ide, ".");
        settle(&mut f.ide, &log);
        type_in(&mut f.ide, "x");
        assert!(f.ide.lsp.completion.is_none());
        erase(&mut f.ide);
        let all = settle(&mut f.ide, &log);
        assert_eq!(count(&all, COMPLETION), 1);
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 1);
        assert_eq!(f.ide.lsp.completion.as_ref().unwrap().asked, 2);
    }

    #[test]
    fn a_call_that_ends_before_the_answer_shows_no_hint() {
        let end: [fn(&mut Ide); 2] = [|s| type_in(s, ")"), erase];
        for end in end {
            let (mut f, log) = open("max");
            type_in(&mut f.ide, "(");
            end(&mut f.ide);
            let all = settle(&mut f.ide, &log);
            assert_eq!(count(&all, "$/cancelRequest"), 1);
            let asked: Vec<_> = all.iter().filter(|(m, _)| m == SIGNATURE).collect();
            assert_eq!(asked.len(), 2);
            let at = f.ide.docs[0].text.focus;
            assert_eq!(asked[1].1["position"]["character"], at);
        }
    }

    #[test]
    fn a_hint_goes_when_the_server_refuses_the_next() {
        let (mut f, log) = open_with("max(", json!({"refuse": [SIGNATURE]}));
        let (path, sent) = (f.ide.docs[0].path.clone(), "max(".to_owned());
        let ask = Ask::Signature { path, sent, at: 4 };
        f.ide.take_typing_answer(ask, hint(0));
        assert!(f.ide.lsp.signature.is_some());
        type_in(&mut f.ide, ",");
        assert_eq!(count(&settle(&mut f.ide, &log), SIGNATURE), 1);
        assert!(f.ide.lsp.signature.is_none());
    }

    #[test]
    fn a_server_that_cannot_answer_costs_no_sync() {
        let caps = json!({"textDocumentSync": 1});
        let (mut f, log) = open_with("v", json!({"capabilities": caps}));
        let path = f.ide.docs[0].path.clone();
        told(&mut f.ide, &log);
        type_in(&mut f.ide, " l(");
        f.run(SUGGEST);
        f.run(PARAMETERS);
        assert_eq!(f.ide.lsp.clients[0].docs[&path].sent, "v");
        assert_eq!(f.ide.lsp.clients[0].docs[&path].version, 1);
    }

    #[test]
    fn what_the_user_did_not_type_opens_nothing_and_closes_the_list() {
        let (mut f, log) = open("v ");
        put(&mut f.ide, "l", None);
        assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 0);
        // Also while the answer is on its way.
        type_in(&mut f.ide, " l");
        put(&mut f.ide, "e", None);
        settle(&mut f.ide, &log);
        assert!(f.ide.lsp.completion.is_none());
        type_in(&mut f.ide, " l");
        settle(&mut f.ide, &log);
        assert!(f.ide.lsp.completion.is_some());
        put(&mut f.ide, "e", None);
        assert!(f.ide.lsp.completion.is_none());
    }

    #[test]
    fn the_list_is_in_the_servers_order_and_a_preselected_row_is_active() {
        let mut c = list("");
        let all = json!([
            {"label": "lend", "sortText": "b"},
            {"label": "lent", "sortText": "a", "preselect": true},
            {"label": "x", "filterText": "le", "sortText": "z"},
            {"label": "no"}
        ]);
        c.items = read_items(all).0;
        c.filter("LE".into());
        // The best first, and the two that are equally good by `sortText`.
        assert_eq!((&c.shown[..], c.active), (&[2, 1, 0][..], 1));
        c.items[1].preselect = None;
        c.filter("le".into());
        assert_eq!(c.active, 0);
        // What begins as it is typed, before a shorter one in capitals.
        c.items = read_items(json!([{"label": "PRId8"}, {"label": "printf"}])).0;
        c.filter("pri".into());
        assert_eq!(c.shown, [1, 0]);
    }

    #[test]
    fn a_huge_answer_is_cut_first() {
        let start = Instant::now();
        let (mut f, _log) = open("v l");
        let long = "l".repeat(5000);
        let all: Vec<_> = (0..100_000)
            .map(|i| json!({"label": format!("l{i}"), "detail": long[..i % 100], "data": [i]}))
            .collect();
        let ask = Ask::Completion {
            path: f.ide.docs[0].path.clone(),
            sent: "v l".into(),
            at: 3,
        };
        f.ide.take_typing_answer(ask, json!(all));
        let c = f.ide.lsp.completion.as_ref().unwrap();
        assert_eq!((c.items.len(), c.shown.len()), (2000, 100));
        assert!(c.incomplete);

        let huge = "l".repeat(60 << 20);
        let home = std::env::home_dir().unwrap().display().to_string();
        let edits = vec![edit(range(0, 0, 0), "x"); MAX_EDITS + 1];
        let (items, incomplete) = read_items(json!([
            {"label": huge},
            {"label": huge, "insertText": "len", "detail": huge},
            {"label": "a", "insertText": huge},
            {"label": "a", "textEdit": edit(range(0, 0, 0), &huge)},
            {"label": "a", "additionalTextEdits": [edit(range(0, 0, 0), &huge)]},
            {"label": "a", "additionalTextEdits": edits},
            {"label": "\u{202e}\n\u{7}a", "detail": format!("{home}\\x")},
            {"label": "a", "textEdit": edit(json!({"start": 1}), "x")},
            {"label": " "}, {"label": 5}, {}, 5, null
        ]));
        assert!(!incomplete);
        assert_eq!(items.len(), 2);
        for item in &items {
            let texts = [&item.label, item.detail.as_ref().unwrap()];
            assert!(texts.iter().all(|t| t.len() <= MAX_NAME));
            assert!(item.filter_text.as_ref().unwrap().len() <= MAX_NAME);
        }
        assert_eq!(items[0].insert_text.as_deref(), Some("len"));
        assert!(!items[1].detail.as_ref().unwrap().contains(&home));
        assert_eq!(items[1].label, "<U+202E> \u{2407}a");
        // Not a list at all.
        for odd in [json!(null), json!(5), json!("x"), json!({"items": 5})] {
            assert!(read_items(odd).0.is_empty());
        }
        assert!(start.elapsed().as_secs() < 30);
    }

    #[test]
    fn parameters_follow_the_answer() {
        let read = |reply: Value| {
            let (label, active, _) = read_signature(&reply)?;
            Some((active.map(|at| label[at].to_owned()), label))
        };
        let bold = |reply: Value| read(reply).unwrap().0;
        assert_eq!(bold(hint(0)).as_deref(), Some("x: A"));
        assert_eq!(bold(hint(1)).as_deref(), Some("a: B"));
        assert_eq!(bold(hint(2)), None);
        let (_, active, doc) = read_signature(&hint(1)).unwrap();
        assert_eq!((active, doc.as_str()), (Some(10..14), "The larger one."));
        // The signature's own number comes first. Null is none, and without one it is the first.
        let mut own = hint(1);
        own["signatures"][0]["activeParameter"] = json!(0);
        assert_eq!(bold(own.clone()).as_deref(), Some("x: A"));
        own["signatures"][0]["activeParameter"] = Value::Null;
        assert_eq!(bold(own), None);
        let one = |label: &str, parameter: Value| json!({"signatures": [{"label": label, "parameters": [{"label": parameter}]}]});
        // Offsets are UTF-16, and what is shown has fewer spaces.
        assert_eq!(bold(one("😀(  a)", json!([5, 6]))).as_deref(), Some("a"));
        for odd in [
            json!([1, 2]),
            json!([6, 5]),
            json!([5, 99]),
            json!([5]),
            json!("b"),
            json!(1),
        ] {
            assert_eq!(bold(one("😀(  a)", odd)), None);
        }
        // Another signature than the first, and one that is not there.
        let mut more =
            json!({"signatures": [{"label": "a"}, {"label": "b"}], "activeSignature": 1});
        assert_eq!(read(more.clone()).unwrap().1, "b");
        more["activeSignature"] = json!(9);
        assert_eq!(read(more).unwrap().1, "a");
        for none in [
            json!(null),
            json!(5),
            json!({"signatures": []}),
            json!({"signatures": [5]}),
            json!({"signatures": [{"label": ""}]}),
        ] {
            assert_eq!(read(none), None);
        }
        let huge = "x ".repeat(1 << 20);
        let huge = json!({"signatures": [{
            "label": huge, "documentation": {"kind": "markdown", "value": huge},
            "parameters": [{"label": [0, 2_000_000]}]
        }]});
        let (label, active, doc) = read_signature(&huge).unwrap();
        assert!(label.len() <= MAX_SIGNATURE && doc.len() <= MAX_SIGNATURE);
        assert_eq!(active, None);
    }

    #[test]
    fn a_hint_comes_with_the_bracket_and_goes_with_the_line() {
        let (mut f, log) = open("max");
        type_in(&mut f.ide, "(");
        let all = settle(&mut f.ide, &log);
        let context = json!({"triggerKind": 2, "triggerCharacter": "(", "isRetrigger": false});
        assert_eq!(all.last().unwrap().1["context"], context);
        let sign = f.ide.lsp.signature.as_ref().unwrap();
        assert_eq!((sign.caret_line, sign.active.clone()), (0, Some(10..14)));
        // A letter asks nothing about it, the end of the call does.
        type_in(&mut f.ide, "1");
        assert_eq!(count(&settle(&mut f.ide, &log), SIGNATURE), 0);
        type_in(&mut f.ide, ")");
        assert_eq!(count(&settle(&mut f.ide, &log), SIGNATURE), 1);
        assert!(!f.ide.check_typing(true) && f.ide.lsp.signature.is_some());
        put(&mut f.ide, "\n", None);
        assert!(f.ide.check_typing(true) && f.ide.lsp.signature.is_none());
        // An answer that comes too late for its line.
        f.run(PARAMETERS);
        told(&mut f.ide, &log);
        put(&mut f.ide, "\n", None);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
        assert!(f.ide.lsp.signature.is_none());
        // An empty answer closes it.
        f.run(PARAMETERS);
        settle(&mut f.ide, &log);
        let Some(sign) = &f.ide.lsp.signature else {
            panic!("no hint")
        };
        let (path, sent) = (sign.path.clone(), f.ide.docs[0].text.text.clone());
        let at = sent.len();
        f.ide
            .take_typing_answer(Ask::Signature { path, sent, at }, Value::Null);
        assert!(f.ide.lsp.signature.is_none());
    }

    #[test]
    fn suggest_keys_count_only_in_the_editor() {
        for id in [SUGGEST, PARAMETERS] {
            for place in crate::commands::PLACES {
                assert_eq!(applies(id, place), place == Place::Editor);
            }
        }
    }

    #[test]
    fn a_list_never_opens_over_a_dialog() {
        let covers: [fn(&mut Ide); 3] = [
            |s| {
                s.overlay = Overlay::Confirm(Confirm {
                    message: String::new(),
                    buttons: Vec::new(),
                    focus: EDITOR,
                })
            },
            |s| s.overlay = Overlay::Palette(Picker::default()),
            |s| {
                s.scm.shown = Some(crate::scm::Shown {
                    path: "a.rs".into(),
                    staged: false,
                    note: None,
                })
            },
        ];
        for cover in covers {
            // The answer comes with it there, or the list was there before.
            for before in [false, true] {
                let (mut f, log) = open("max");
                type_in(&mut f.ide, "( l");
                told(&mut f.ide, &log);
                if before {
                    settle(&mut f.ide, &log);
                    let lsp = &f.ide.lsp;
                    assert!(lsp.completion.is_some() && lsp.signature.is_some());
                }
                cover(&mut f.ide);
                poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
                f.ide.check_typing(true);
                let lsp = &f.ide.lsp;
                assert!(lsp.completion.is_none() && lsp.signature.is_none());
                f.ide.suggest();
                f.ide.typed();
                assert_eq!(count(&settle(&mut f.ide, &log), COMPLETION), 0);
            }
        }
    }

    #[test]
    fn a_server_that_ends_takes_its_list_along() {
        let (mut f, log) = open("max");
        type_in(&mut f.ide, "( l");
        settle(&mut f.ide, &log);
        assert!(f.ide.lsp.completion.is_some() && f.ide.lsp.signature.is_some());
        f.ide.stop_servers(|_| true);
        assert!(f.ide.lsp.completion.is_none() && f.ide.lsp.signature.is_none());
    }

    /// It stays stopped after the last start that it is allowed, and nothing takes it out.
    #[test]
    fn a_server_that_gave_up_takes_its_list_along() {
        let script = json!({
            "replies": {COMPLETION: two(), SIGNATURE: hint(1)}, "exit_on": "x/end"
        });
        let (mut f, log) = open_with("max", script);
        type_in(&mut f.ide, "( l");
        settle(&mut f.ide, &log);
        assert!(f.ide.lsp.completion.is_some() && f.ide.lsp.signature.is_some());
        for run in f.ide.lsp.runs.values_mut() {
            run.restarts = vec![Instant::now(); 3];
        }
        f.ide.lsp.clients[0].notify("x/end", Value::Null);
        poll_until(&mut f.ide, |s| {
            matches!(s.lsp.clients[0].state, State::Stopped(_))
        });
        assert!(f.ide.lsp.completion.is_none() && f.ide.lsp.signature.is_none());
    }

    /// The window with the keyboard in the editor, and everything that runs there.
    fn in_window(text: &str) -> (Fixture, Runtime<Ide>, Log) {
        let (mut f, log) = open(text);
        let none = f.path("no.json");
        let ide = std::mem::replace(&mut f.ide, Ide::new(none));
        (f, live_window(ide), log)
    }

    fn press(rt: &mut Runtime<Ide>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
    }

    fn type_keys(rt: &mut Runtime<Ide>, text: &str) {
        for c in text.chars() {
            press(rt, Key::Text(c.into()), Mods::NONE);
        }
    }

    /// Until the server has answered.
    fn wait(rt: &mut Runtime<Ide>) {
        let start = Instant::now();
        while rt.state.lsp.clients[0].next_limit().is_some() {
            assert!(start.elapsed().as_secs() < 30, "no answer");
            std::thread::sleep(Duration::from_millis(5));
            rt.frame(0.05);
        }
        rt.frame(0.3);
    }

    fn has(rt: &Runtime<Ide>, key: &str) -> bool {
        rt.elements().iter().any(|e| e.key.as_deref() == Some(key))
    }

    fn text_of(rt: &Runtime<Ide>) -> &str {
        &rt.state.docs[0].text.text
    }

    const ROW: &str = "suggest/list-option-0";

    #[test]
    fn enter_and_tab_accept_as_one_undo_step() {
        for key in [Key::Enter, Key::Tab] {
            let (_f, mut rt, _log) = in_window("v ");
            type_keys(&mut rt, "le");
            wait(&mut rt);
            assert!(has(&rt, ROW));
            rt.state.docs[0].edited = None;
            press(&mut rt, key, Mods::NONE);
            assert_eq!(text_of(&rt), "v len");
            assert!(rt.state.docs[0].edited.is_some());
            rt.frame(0.5);
            assert!(!has(&rt, ROW));
            assert_eq!(place(&mut rt), Place::Editor);
            assert_eq!(rt.state.docs[0].text.focus, 5);
            rt.state.docs[0].text.undo();
            assert_eq!(text_of(&rt), "v le");
            // Closed, the key is the editor's again.
            press(&mut rt, Key::Enter, Mods::NONE);
            assert_eq!(text_of(&rt), "v le\n");
        }
    }

    /// An import goes with the word, and comes back with it.
    #[test]
    fn one_undo_takes_back_the_import_too() {
        let (mut f, _log) = open("\nl");
        let import =
            json!([{"label": "len", "additionalTextEdits": [edit(range(0, 0, 0), "use a;\n")]}]);
        let path = f.ide.docs[0].path.clone();
        let ask = Ask::Completion {
            path,
            sent: "\nl".into(),
            at: 2,
        };
        f.ide.take_typing_answer(ask, import);
        f.ide.accept_completion();
        let edit = &mut f.ide.docs[0].text;
        assert_eq!((edit.text.as_str(), edit.focus), ("use a;\n\nlen", 11));
        assert!(f.ide.effects.contains(&Effect::ShowCaret));
        edit.undo();
        assert_eq!((edit.text.as_str(), edit.focus), ("\nl", 2));
    }

    #[test]
    fn a_click_on_a_row_accepts_it_and_one_beside_closes_the_list() {
        let (_f, mut rt, _log) = in_window("v");
        type_keys(&mut rt, ".");
        wait(&mut rt);
        click(&mut rt, "suggest/list-option-1");
        assert_eq!(text_of(&rt), "v.push");
        assert_eq!(place(&mut rt), Place::Editor);
        type_keys(&mut rt, ".");
        wait(&mut rt);
        assert!(has(&rt, ROW));
        // Nothing lies over the window: the button gets the press.
        click(&mut rt, "status/place");
        rt.frame(0.3);
        assert!(!has(&rt, ROW));
        assert!(matches!(rt.state.overlay, Overlay::GoToLine(_)));
    }

    #[test]
    fn arrows_and_page_keys_move_in_the_list() {
        let (_f, mut rt, _log) = in_window("v");
        type_keys(&mut rt, ".");
        wait(&mut rt);
        let at = |rt: &Runtime<Ide>| rt.state.lsp.completion.as_ref().map(|c| c.active);
        for (key, to) in [
            (Key::Down, 1),
            (Key::Down, 0),
            (Key::Up, 1),
            (Key::PageUp, 0),
            (Key::PageDown, 1),
        ] {
            press(&mut rt, key, Mods::NONE);
            assert_eq!(at(&rt), Some(to));
        }
        // With Shift it selects in the editor, and a selection closes the list.
        press(&mut rt, Key::Left, Mods::SHIFT);
        assert_eq!(rt.state.docs[0].text.selected(), ".");
        assert_eq!(at(&rt), None);
    }

    #[test]
    fn keys_go_to_the_editor_while_it_is_closed() {
        let (_f, mut rt, _log) = in_window("ab\ncd");
        assert!(rt.state.lsp.completion.is_none());
        press(&mut rt, Key::Up, Mods::NONE);
        assert_eq!(rt.state.docs[0].text.focus, 2);
        press(&mut rt, Key::Down, Mods::NONE);
        press(&mut rt, Key::Enter, Mods::NONE);
        press(&mut rt, Key::Tab, Mods::NONE);
        assert_eq!(text_of(&rt), "ab\ncd\n    ");
    }

    #[test]
    fn escape_closes_the_list_before_the_signature() {
        let (_f, mut rt, _log) = in_window("max");
        type_keys(&mut rt, "(");
        wait(&mut rt);
        type_keys(&mut rt, "l");
        wait(&mut rt);
        assert!(has(&rt, ROW) && has(&rt, "lsp/signature-card"));
        press(&mut rt, Key::Escape, Mods::NONE);
        assert!(rt.state.lsp.completion.is_none() && rt.state.lsp.signature.is_some());
        assert_eq!(place(&mut rt), Place::Editor);
        press(&mut rt, Key::Escape, Mods::NONE);
        assert!(rt.state.lsp.signature.is_none());
        assert_eq!(place(&mut rt), Place::Editor);
    }

    /// Also in the first line, where there is little room above the caret.
    #[test]
    fn the_hint_stays_beside_the_agent_panel() {
        let (_f, mut rt, _log) = in_window(&"m".repeat(48));
        type_keys(&mut rt, "(");
        wait(&mut rt);
        let rect = |key: &str| {
            let all = rt.elements();
            let found = all.iter().find(|e| e.key.as_deref() == Some(key));
            found.unwrap_or_else(|| panic!("no {key}")).rect
        };
        let (hint, pane) = (rect("lsp/signature-card"), rect("editor/pane"));
        assert!(hint[0] + hint[2] <= pane[0] + pane[2]);
        assert!(hint[1] + hint[3] <= rect("editor/body")[1] + 10.0);
    }

    #[test]
    fn the_hint_stays_in_its_group() {
        let (f, mut rt, _log) = in_window(&"m".repeat(28));
        let other = f.path("other.txt");
        std::fs::write(&other, "").unwrap();
        rt.update(|s, _| {
            s.open_file(&other);
            s.move_to_group(1, 1, None);
            s.go_to_group(0);
        });
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        type_keys(&mut rt, "(");
        wait(&mut rt);
        let rect = |key: &str| {
            let all = rt.elements();
            let found = all.iter().find(|e| e.key.as_deref() == Some(key));
            found.unwrap_or_else(|| panic!("no {key}")).rect
        };
        let (hint, group) = (rect("lsp/signature-card"), rect("editor/group"));
        assert!(hint[0] + hint[2] <= group[0] + group[2]);
    }

    #[test]
    fn ctrl_space_asks_and_leaves_the_keyboard() {
        let (_f, mut rt, _log) = in_window("l");
        let ctrl = Mods::CTRL | Mods::CMD;
        // As Windows sends it.
        press(&mut rt, Key::Text(" ".into()), ctrl);
        wait(&mut rt);
        assert_eq!(shown(&rt.state), ["len"]);
        assert_eq!(text_of(&rt), "l");
        press(&mut rt, Key::Text(" ".into()), ctrl | Mods::SHIFT);
        wait(&mut rt);
        assert!(rt.state.lsp.signature.is_some());
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn undo_the_caret_another_tab_and_the_keyboard_close_the_list() {
        let leave: [fn(&mut Runtime<Ide>); 6] = [
            |rt| press(rt, Key::Command('z'), Mods::CTRL | Mods::CMD),
            |rt| press(rt, Key::Home, Mods::NONE),
            |rt| rt.update(|_, tx| tx.focus("explorer/tree", false)),
            |rt| {
                rt.update(|s, _| {
                    let path = s.docs[0].path.with_file_name("b.rs");
                    s.open_file(&path);
                })
            },
            |rt| rt.update(|s, _| s.show_picker(Overlay::Palette)),
            |rt| rt.update(|s, tx| crate::app::on_focus(s, false, tx)),
        ];
        for (n, leave) in leave.into_iter().enumerate() {
            let (_f, mut rt, _log) = in_window("v ");
            type_keys(&mut rt, "l");
            wait(&mut rt);
            assert!(has(&rt, ROW), "{n}");
            leave(&mut rt);
            // The keyboard goes with one frame, and the next notices.
            rt.frame(0.1);
            rt.frame(0.1);
            assert!(rt.state.lsp.completion.is_none(), "{n}");
            rt.frame(0.5);
            assert!(!has(&rt, ROW), "{n}");
        }
    }

    #[test]
    fn a_paste_and_a_composition_open_nothing() {
        let (_f, mut rt, _log) = in_window("v ");
        rt.paste_content(rune::ClipboardContent::new("l"));
        rt.frame(0.3);
        assert_eq!(text_of(&rt), "v l");
        assert!(rt.state.lsp.clients[0].next_limit().is_none());
        type_keys(&mut rt, " l");
        wait(&mut rt);
        assert!(has(&rt, ROW));
        rt.ime(Ime::Preedit("e".into(), None, Vec::new()));
        rt.frame(0.1);
        assert!(rt.state.docs[0].text.is_composing());
        assert!(rt.state.lsp.completion.is_none());
        rt.update(|s, _| s.suggest());
        assert!(rt.state.lsp.clients[0].next_limit().is_none());
    }
}
