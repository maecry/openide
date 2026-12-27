//! The card about a word, going to where a name is defined or used, and going back. A server names
//! the places, and it reads the folder's files: a path from it is not looked at on the disk before
//! the user goes there, and one on another computer is never opened.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use lsp_types::{HoverProviderCapability, OneOf, ServerCapabilities};
use regex::{Captures, Regex};
use rune::{Color, Cx, El, InputPress, ScrollSpec, TextHighlight, Tx, WakeKey, col, el};
use rune_kit::{HoverCard, Kit, Markdown, MarkdownStyle, MissingImage, Placement};
use serde_json::{Value, json};

use super::client::Ask;
use super::transport::{fit_layout, short};
use super::typing::is_word;
use super::uri::{path_of, uri_of};
use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, Ide, Overlay, is_on_network, name};
use crate::doc::Doc;
use crate::problems::{MAX_URI, below, spot};
use crate::quick_open::{Row, fuzzy_rank};
use crate::save::folded;
use crate::text_pos::{Lines, Spot, Unit};

const LIMIT: Duration = Duration::from_secs(10);
/// How long the pointer rests on a word before the card comes.
const WAIT: Duration = Duration::from_millis(500);
/// How long the card stays once the pointer left the word, to get over the gap between them.
const LEAVE: Duration = Duration::from_millis(300);
const WAKE: WakeKey = WakeKey::new(0x0068_6f76_6572);
/// Of what a server says about a word, in bytes, and its parts.
const MAX_HOVER: usize = 100_000;
const MAX_PARTS: usize = 50;
/// Of that, what the card has, in bytes and lines.
const MAX_SHOWN: usize = 20_000;
const MAX_LINES: usize = 200;
const MAX_DEPTH: usize = 40;
/// Problems in the card.
const MAX_PROBLEMS: usize = 5;
/// Of a server's list of places.
const MAX_PLACES: usize = 1000;
/// Of the line that a place is in, in bytes.
const MAX_LINE: usize = 200;
/// Of the places to go back to.
const MAX_BACK: usize = 50;

const ANCHOR: &str = "lsp/hover-anchor";

/// What the card shows, about a word of the document in front.
pub struct Hover {
    pub path: PathBuf,
    pub range: Range<usize>,
    /// Markdown, fit to be shown: the problems there, then what the server says.
    pub text: String,
    /// The document's text at the time. The card goes with it.
    sent: String,
}

/// A place in a file, in UTF-16 of the text that the server had.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub path: PathBuf,
    pub start: Spot,
    /// Not before `start`.
    pub end: Spot,
}

/// Where the pointer is, as far as the card goes.
#[derive(Default)]
pub struct Pointer {
    rest: Option<Rest>,
    on_card: bool,
    /// When the card goes, if the pointer is not on it by then.
    leaves: Option<Instant>,
    /// Where in the window the word was as the card came.
    seat: Option<[f32; 2]>,
}

/// The pointer is on a word.
struct Rest {
    path: PathBuf,
    word: Range<usize>,
    at: usize,
    /// When to ask about it. `None` once that is done.
    due: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq)]
enum Want {
    Hover,
    Definition,
    References,
}

impl Want {
    /// Whether an answer to `ask` is out of date once this is asked. Of a definition and references
    /// only the last counts: each takes the user away.
    fn replaces(self, ask: &Ask) -> bool {
        match ask {
            Ask::Hover { .. } => self == Want::Hover,
            _ => self != Want::Hover && is_jump(ask),
        }
    }

    fn able(self, caps: &ServerCapabilities) -> bool {
        match self {
            Want::Hover => !matches!(
                caps.hover_provider,
                None | Some(HoverProviderCapability::Simple(false))
            ),
            Want::Definition => {
                !matches!(caps.definition_provider, None | Some(OneOf::Left(false)))
            }
            Want::References => {
                !matches!(caps.references_provider, None | Some(OneOf::Left(false)))
            }
        }
    }

    fn nothing(self) -> &'static str {
        match self {
            Want::References => "No references found.",
            _ => "No definition found.",
        }
    }
}

fn is_jump(ask: &Ask) -> bool {
    matches!(ask, Ask::Definition { .. } | Ask::References { .. })
}

/// At the end of a word, the byte of its last letter: a caret there is about that word.
pub(super) fn on_word(text: &str, at: usize) -> usize {
    let before = text[..at].chars().next_back().filter(|c| is_word(*c));
    match text[at..].starts_with(is_word) {
        true => at,
        false => at - before.map_or(0, char::len_utf8),
    }
}

/// The word around a byte, or the sign there. `None` for a space.
pub(super) fn word_at(text: &str, at: usize) -> Option<Range<usize>> {
    let rest = text.get(at..)?;
    let c = rest.chars().next().filter(|c| !c.is_whitespace())?;
    if !is_word(c) {
        return Some(at..at + c.len_utf8());
    }
    let start = text[..at].trim_end_matches(is_word).len();
    Some(start..text.len() - rest.trim_start_matches(is_word).len())
}

/// Plain text as Markdown that shows it.
fn escaped(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.trim().chars() {
        if c.is_ascii_punctuation() || c == '\n' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Code as a block of Markdown that it cannot end.
fn fenced(language: &str, code: &str) -> String {
    let ticks = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(ticks + 1));
    let known = |c: &char| c.is_ascii_alphanumeric() || "+-_#".contains(*c);
    let language: String = language.chars().take(50).filter(known).collect();
    format!("{fence}{language}\n{code}\n{fence}")
}

/// Whether lists and quotes may lie so deep in each other that Rune has no stack left to draw them,
/// which ends the app. May be wrong about code that is indented by 80 columns.
fn is_deep(markdown: &str) -> bool {
    markdown.lines().any(|line| {
        let mark = |c: char| c.is_whitespace() || c.is_ascii_digit() || ">-*+.)".contains(c);
        let start = &line[..line.len() - line.trim_start_matches(mark).len()];
        let quotes = start.matches('>').count();
        // A tab goes to the next of the columns 4, 8, 12 and so on.
        let columns = start.chars().count() + 3 * start.matches('\t').count();
        // Each level of a list takes two columns or more: its mark and a space, or as many spaces.
        quotes + (columns - quotes) / 2 > MAX_DEPTH
    })
}

/// Markdown in which no number stands for a character that `visible` spells out, and no name for any
/// but the usual ones: others would not show, or would make the path of the home folder.
/// shortcut: in a block of code `&name;` gets a `\` too that shows there, until Rune tells what is code.
fn without_codes(text: &str) -> String {
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("&#(?:[xX]([0-9a-fA-F]+)|([0-9]+));").expect("it is valid"));
    let shown = |found: &Captures| {
        let number = match (found.get(1), found.get(2)) {
            (Some(hex), _) => u32::from_str_radix(hex.as_str(), 16).ok(),
            (_, digits) => digits.and_then(|d| d.as_str().parse().ok()),
        };
        let plain = number.and_then(char::from_u32).map(String::from);
        match plain.map(|c| (visible(&c), c)) {
            Some((shown, c)) if shown != c => shown,
            Some((_, c)) if c.contains(|c: char| c.is_alphanumeric() || "\\/:".contains(c)) => {
                format!("&amp;{}", &found[0][1..])
            }
            _ => found[0].to_owned(),
        }
    };
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(\\*)&([A-Za-z][A-Za-z0-9]*);").expect("it is valid"));
    let plain = |found: &Captures| {
        let usual = ["amp", "lt", "gt", "quot", "apos", "nbsp"].contains(&&found[2]);
        // After an odd number of them it is escaped already.
        match usual || found[1].len() % 2 == 1 {
            true => found[0].to_owned(),
            false => format!("{}\\&{};", &found[1], &found[2]),
        }
    };
    NAME.replace_all(&CODE.replace_all(text, shown), plain)
        .into_owned()
}

/// What an answer says, as Markdown that is fit to be shown.
fn read_hover(reply: &Value) -> String {
    let parts = match &reply["contents"] {
        Value::Array(all) => &all[..all.len().min(MAX_PARTS)],
        one => slice::from_ref(one),
    };
    let mut left = MAX_HOVER;
    let mut out = Vec::new();
    for part in parts {
        let Some(text) = part.as_str().or(part["value"].as_str()) else {
            continue;
        };
        let text = fit_layout(text, left);
        left -= text.len();
        if text.trim().is_empty() {
            continue;
        }
        out.push(match part["language"].as_str() {
            Some(language) => fenced(language, &text),
            None if part["kind"] == "plaintext" => escaped(&text),
            None => without_codes(&text),
        });
    }
    let mut text = out.join("\n\n---\n\n");
    // All of it at once: a part can end the block of code of another.
    if is_deep(&text) {
        text = escaped(&text);
    }
    let lines = text.match_indices('\n').nth(MAX_LINES - 1);
    let end = lines.map_or(text.len(), |(at, _)| at).min(MAX_SHOWN);
    match text.floor_char_boundary(end) {
        end if end < text.len() => format!("{}\n…", &text[..end]),
        _ => text,
    }
}

/// The places that an answer names, and how many more it has. For a place that is in no file, its
/// URI, fit to be shown.
fn read_places(reply: &Value) -> (Vec<Result<Target, String>>, usize) {
    let all = match reply {
        Value::Array(all) => &all[..],
        one => slice::from_ref(one),
    };
    let first = &all[..all.len().min(MAX_PLACES)];
    let found = first.iter().filter_map(read_place).collect();
    (found, all.len() - first.len())
}

/// A `Location` or a `LocationLink`.
fn read_place(found: &Value) -> Option<Result<Target, String>> {
    let (uri, range) = match &found["targetUri"] {
        Value::Null => (&found["uri"], &found["range"]),
        uri => (uri, &found["targetSelectionRange"]),
    };
    let uri = uri.as_str().filter(|uri| uri.len() <= MAX_URI)?;
    let start = spot(&range["start"])?;
    let end = spot(&range["end"])?.max(start);
    let path = uri.parse().ok().and_then(|uri| path_of(&uri));
    Some(match path {
        Some(path) => Ok(Target { path, start, end }),
        None => Err(short(uri)),
    })
}

impl Ide {
    /// Asks the server of the text in front about a byte of it. False if none can be asked.
    fn ask_about(&mut self, at: usize, want: Want, now: Instant) -> bool {
        if self.lsp.clients.is_empty() {
            return false;
        }
        let Some(doc) = self.shown_doc() else {
            return false;
        };
        let (path, sent) = (doc.path.clone(), doc.text.text.clone());
        let Some(client) = self.server_to_ask(&path, &sent, now) else {
            return false;
        };
        if !want.able(&client.caps) {
            return false;
        }
        client.cancel(|ask| want.replaces(ask));
        let spot = Lines::new(&sent).spot(at, Unit::Utf16);
        let mut params = json!({
            "textDocument": {"uri": uri_of(&path)},
            "position": {"line": spot.line, "character": spot.col},
        });
        let (method, ask) = match want {
            Want::Hover => ("textDocument/hover", Ask::Hover { path, sent, at }),
            Want::Definition => ("textDocument/definition", Ask::Definition { path, sent }),
            Want::References => {
                params["context"] = json!({"includeDeclaration": true});
                ("textDocument/references", Ask::References { path, sent })
            }
        };
        client.request(method, params, ask, LIMIT, now);
        true
    }

    /// Takes in an answer, if the text that it is about is still in front and as it was.
    pub fn take_jump_answer(&mut self, ask: Ask, reply: &Value) {
        let (Ask::Hover { path, sent, .. }
        | Ask::Definition { path, sent }
        | Ask::References { path, sent }) = &ask
        else {
            return;
        };
        let same = |d: &Doc| d.path == *path && d.text.text == *sent;
        if !self.shown_doc().is_some_and(same) {
            return;
        }
        let want = match ask {
            Ask::Hover { at, .. } => {
                self.show_card(at, &read_hover(reply));
                return;
            }
            Ask::Definition { .. } => Want::Definition,
            _ => Want::References,
        };
        let (found, more) = read_places(reply);
        let found = found.into_iter().map(|to| self.may_open(to?));
        let (mut open, mut not) = (Vec::new(), None);
        for to in found {
            match to {
                Ok(to) => open.push(to),
                Err(shown) => not = not.or(Some(shown)),
            }
        }
        // Some servers name a place twice.
        open.dedup();
        if open.is_empty() {
            let said = not.map(|shown| format!("Can't open {shown}."));
            self.say(said.unwrap_or_else(|| want.nothing().to_owned()));
        } else if open.len() == 1 && want == Want::Definition {
            self.jump(&open[0]);
        } else {
            self.show_places(open, more);
        }
    }

    /// The place with its path as the folder spells it, or its path, fit to be shown, if it is on
    /// another computer: Windows sends the user's name and a proof of the password to whichever one
    /// a path names. Looks at no disk.
    fn may_open(&self, to: Target) -> Result<Target, String> {
        let root = self.folder.as_deref();
        match root.and_then(|root| below(root, &to.path)) {
            Some(path) => Ok(Target { path, ..to }),
            None if is_on_network(&to.path) => Err(short(&to.path.to_string_lossy())),
            None => Ok(to),
        }
    }

    /// But not in place of what says that a file was not saved.
    pub(super) fn say(&mut self, said: String) {
        if self.failed_save().is_none() {
            self.notice = Some(said);
        }
    }

    fn show_places(&mut self, places: Vec<Target>, more: usize) {
        let docs: HashMap<_, _> = (self.docs.iter())
            .map(|d| (folded(&d.path), &d.text.text))
            .collect();
        let mut lines = HashMap::new();
        let mut row = |to: &Target| {
            let line = to.start.line;
            let label = match self.is_inside(&to.path) {
                true => format!("{}:{}", visible(&self.tab_id(&to.path)), line + 1),
                false => format!("{}:{} (outside)", short(&name(&to.path)), line + 1),
            };
            // Only of an open file: the others would have to be read from the disk.
            let file = folded(&to.path);
            let text = docs.get(&file).and_then(|text| {
                let all = lines.entry(file);
                let all = all.or_insert_with(|| text.lines().collect::<Vec<_>>());
                all.get(line).copied()
            });
            let text = text.unwrap_or_default().trim();
            (label, visible(&text[..text.floor_char_boundary(MAX_LINE)]))
        };
        self.lsp.place_rows = places.iter().map(&mut row).collect();
        self.lsp.places = places;
        self.lsp.more_places = more;
        self.show_picker(Overlay::Places);
    }

    /// The first `max` rows of the picker for what is typed, and one that says how many more there
    /// are.
    pub fn place_rows(&self, typed: &str, max: usize) -> Vec<Row> {
        let all = &self.lsp.place_rows;
        let labels: Vec<_> = all.iter().map(|(label, _)| label.clone()).collect();
        let found = fuzzy_rank(typed, &labels);
        let row = |id: String, label: &str, detail: &str| Row {
            id,
            label: label.to_owned(),
            detail: detail.to_owned(),
            keys: None,
        };
        let rows = found.iter().take(max);
        let mut rows: Vec<_> = rows
            .map(|&i| row(i.to_string(), &all[i].0, &all[i].1))
            .collect();
        let more = found.len() - rows.len() + self.lsp.more_places;
        if more > 0 {
            rows.push(row(String::new(), &format!("and {more} more"), ""));
        }
        rows
    }

    pub fn go_to_place(&mut self, i: usize) {
        let Some(to) = self.lsp.places.get(i).cloned() else {
            return;
        };
        if !self.jump(&to) {
            // The picker had the keyboard, and the same document still shows.
            self.effects.push(Effect::Focus(EDITOR));
        }
    }

    /// Whether the file opened.
    fn jump(&mut self, to: &Target) -> bool {
        self.note_place();
        self.go(&to.path, to.start, to.end, Unit::Utf16)
    }

    /// Brings a file up for the user and selects a place in it, or the nearest there is. Whether it
    /// opened.
    fn go(&mut self, path: &Path, start: Spot, end: Spot, unit: Unit) -> bool {
        let failed = self.failed_save().cloned();
        match self.docs.iter().position(|d| d.path == path) {
            // Also one without a file, or whose file is gone.
            Some(i) => self.go_to_tab(i),
            None if self.preview_for_user(path) => {}
            None => return false,
        }
        self.notice = failed.or(self.notice.take());
        // Else the question about a server has the keyboard.
        if matches!(self.overlay, Overlay::None) {
            self.select_spots(start, end, unit);
        }
        true
    }

    /// Where the caret is, in bytes.
    fn here(&self) -> Option<(PathBuf, Spot)> {
        let doc = self.active_doc()?;
        let at = Lines::new(&doc.text.text).spot(doc.text.focus, Unit::Bytes);
        Some((doc.path.clone(), at))
    }

    /// Before the user is taken elsewhere: Go Back comes back here.
    pub fn note_place(&mut self) {
        let Some(here) = self.here() else { return };
        let same_line = |last: &(PathBuf, Spot)| last.0 == here.0 && last.1.line == here.1.line;
        self.places_back.pop_if(|last| same_line(last));
        self.places_back.push(here);
        if self.places_back.len() > MAX_BACK {
            self.places_back.remove(0);
        }
    }

    pub fn go_back(&mut self) {
        let here = self.here();
        while let Some((path, at)) = self.places_back.pop() {
            // An untitled document, whose path is no file's.
            let gone = path.is_relative() && self.docs.iter().all(|d| d.path != path);
            if gone || here.as_ref() == Some(&(path.clone(), at)) {
                continue;
            }
            self.go(&path, at, at, Unit::Bytes);
            return;
        }
    }

    pub fn go_to_definition(&mut self) {
        self.ask_at_caret(Want::Definition);
    }

    pub fn find_references(&mut self) {
        self.ask_at_caret(Want::References);
    }

    fn ask_at_caret(&mut self, want: Want) {
        let front = self.active_doc();
        if front.is_some_and(|d| self.following.covers(&d.path)) {
            // As in `Ide::edit_text`.
            return self.following.leave();
        }
        let Some(at) = self.shown_doc().map(|d| d.text.focus) else {
            return;
        };
        if !self.ask_about(at, want, Instant::now()) {
            self.say(want.nothing().to_owned());
        }
    }

    /// The user has done something else since: no answer takes them away from that.
    pub fn forget_jump(&mut self) {
        for client in &mut self.lsp.clients {
            client.cancel(is_jump);
        }
    }

    /// The card about the word at the caret.
    pub fn show_hover(&mut self) {
        self.close_hover();
        let Some(doc) = self.shown_doc() else { return };
        let at = on_word(&doc.text.text, doc.text.focus);
        self.ask_hover(at, Instant::now());
    }

    /// The pointer is at this byte of the text in front, or not on the text.
    pub fn hover_at(&mut self, offset: Option<usize>, now: Instant) {
        let doc = self.active_doc();
        let word = offset.zip(doc).and_then(|(at, doc)| {
            let word = word_at(&doc.text.text, at)?;
            Some((doc.path.clone(), word, at))
        });
        let on = word.as_ref().map(|(path, word, _)| (path, word));
        let shows = self.lsp.hover.as_ref().map(|h| (&h.path, &h.range));
        let pointer = &mut self.lsp.pointer;
        if on.is_some() && on == shows {
            // Back from the gap.
            pointer.leaves = None;
            pointer.rest = None;
            return;
        }
        if on.is_some() && on == pointer.rest.as_ref().map(|r| (&r.path, &r.word)) {
            return;
        }
        if shows.is_some() {
            pointer.leaves.get_or_insert(now + LEAVE);
        }
        pointer.rest = word.map(|(path, word, at)| Rest {
            path,
            word,
            at,
            due: Some(now + WAIT),
        });
        // Off the word the pointer may be on its way to the card, which still wants the answer.
        if self.lsp.hover.is_none() || self.lsp.pointer.rest.is_some() {
            self.forget_hover();
        }
    }

    /// The pointer came onto the card, or left it.
    fn on_card(&mut self, on: bool, now: Instant) {
        if self.lsp.hover.is_some() {
            self.lsp.pointer.on_card = on;
            self.lsp.pointer.leaves = (!on).then(|| now + LEAVE);
        }
    }

    /// When `hover_due` has something to do.
    fn next_hover(&self) -> Option<Instant> {
        let pointer = &self.lsp.pointer;
        let leaves = pointer.leaves.filter(|_| !pointer.on_card);
        let due = pointer.rest.as_ref().and_then(|r| r.due);
        [leaves, due].into_iter().flatten().min()
    }

    /// For `Ide::tick`: takes the card away that the pointer left, and asks about the word that it
    /// rests on. Whether something changed, and when to call this again.
    pub fn hover_due(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut hit = false;
        let pointer = &mut self.lsp.pointer;
        if !pointer.on_card && pointer.leaves.take_if(|at| *at <= now).is_some() {
            // Not `close_hover`: the pointer may be on the next word.
            hit = self.lsp.hover.take().is_some();
            self.forget_hover();
        }
        if let Some(rest) = &mut self.lsp.pointer.rest
            && rest.due.take_if(|at| *at <= now).is_some()
        {
            let (path, at) = (rest.path.clone(), rest.at);
            if self.active_doc().is_some_and(|d| d.path == path) {
                hit |= self.ask_hover(at, now);
            } else {
                self.lsp.pointer.rest = None;
            }
        }
        (hit, self.next_hover())
    }

    /// Shows the problems at a byte, and asks the server for the rest. Whether something changed.
    fn ask_hover(&mut self, at: usize, now: Instant) -> bool {
        // They are of more use while the user types.
        if self.lsp.completion.is_some() || self.lsp.signature.is_some() {
            return false;
        }
        let hit = self.show_card(at, "");
        self.ask_about(at, Want::Hover, now);
        hit
    }

    /// The card for a byte of the text in front, with what the server says about it. False if there
    /// is nothing to show.
    fn show_card(&mut self, at: usize, said: &str) -> bool {
        let Some(doc) = self.shown_doc() else {
            return false;
        };
        let Some(range) = word_at(&doc.text.text, at) else {
            return false;
        };
        let found = self.problems.at(&doc.path, &doc.text.text, at);
        let mut parts: Vec<_> = (found.iter().take(MAX_PROBLEMS))
            .map(|p| escaped(&p.message))
            .collect();
        if found.len() > MAX_PROBLEMS {
            parts.push(format!("and {} more", found.len() - MAX_PROBLEMS));
        }
        let problems = parts.join("\n\n");
        let both = [&problems, said].into_iter().filter(|t| !t.is_empty());
        let text = both.collect::<Vec<_>>().join("\n\n---\n\n");
        if text.is_empty() {
            return false;
        }
        let card = Hover {
            path: doc.path.clone(),
            range,
            text,
            sent: doc.text.text.clone(),
        };
        let old = self.lsp.hover.replace(card);
        let new = self.lsp.hover.as_ref().map(|h| &h.range);
        if old.as_ref().map(|h| &h.range) != new {
            let pointer = &mut self.lsp.pointer;
            (pointer.on_card, pointer.leaves, pointer.seat) = (false, None, None);
        }
        true
    }

    fn forget_hover(&mut self) {
        for client in &mut self.lsp.clients {
            client.cancel(|ask| matches!(ask, Ask::Hover { .. }));
        }
    }

    /// And none comes before the pointer moves on.
    pub fn close_hover(&mut self) {
        self.lsp.hover = None;
        self.lsp.pointer = Pointer::default();
        self.forget_hover();
    }

    /// For `app::timers`: closes the card if its text is no longer in front or not as it was, or if
    /// something else came up. Whether it did.
    pub fn check_hover(&mut self) -> bool {
        let Some(card) = &self.lsp.hover else {
            return false;
        };
        let same = |d: &Doc| d.path == card.path && d.text.text == card.sent;
        let other = self.lsp.completion.is_some() || self.lsp.signature.is_some();
        let gone = other || !self.shown_doc().is_some_and(same);
        if gone {
            self.close_hover();
        }
        gone
    }
}

/// The editor is pressed. With Ctrl on a name of a file that a server knows, that is all it does.
/// `app::view` has dropped a jump still on its way by then.
pub fn on_press(s: &mut Ide, press: &InputPress, _: &mut Tx) -> bool {
    s.close_hover();
    let mods = press.mods();
    if !(mods.ctrl || mods.cmd) || mods.alt || mods.shift {
        return false;
    }
    let on_word = |at: &usize| {
        let doc = s.active_doc();
        doc.is_some_and(|d| word_at(&d.text.text, *at).is_some())
    };
    let at = press.glyph_offset().filter(on_word);
    at.is_some_and(|at| s.ask_about(at, Want::Definition, Instant::now()))
}

pub fn on_hover(s: &mut Ide, at: Option<usize>, tx: &mut Tx) {
    // Nothing shows for it yet.
    tx.live_only();
    let now = Instant::now();
    s.hover_at(at, now);
    if let Some(at) = s.next_hover() {
        tx.wake_after_key(WAKE, at.saturating_duration_since(now));
    }
}

/// What the card hangs from: its word, unseen.
pub fn anchor(s: &Ide, doc: &Doc) -> Option<TextHighlight> {
    let card = s.lsp.hover.as_ref().filter(|h| h.path == doc.path)?;
    // The text may have changed just now.
    doc.text.text.get(card.range.clone())?;
    let mark = TextHighlight::new(card.range.clone(), Color::TRANSPARENT);
    Some(mark.key(ANCHOR))
}

pub fn view(s: &Ide, cx: &Cx<Ide>, k: &Kit, layer: &mut Vec<El>) {
    let Some(card) = &s.lsp.hover else { return };
    let word = cx.window_layout(s.editor_key(ANCHOR));
    let body = cx.window_layout(s.editor_key("editor/body"));
    let Some((word, body)) = word.zip(body) else {
        return;
    };
    // There is no event for scrolling: the word moves in the window, and this with it.
    let seat = el()
        .key("lsp/hover-seat")
        .size(0.0, 0.0)
        .pin(Some(word[0]), Some(word[1]), None, None)
        .on_layout(|s: &mut Ide, [x, y, ..]| {
            let old = *s.lsp.pointer.seat.get_or_insert([x, y]);
            if (old[0] - x).abs().max((old[1] - y).abs()) > 1.0 {
                s.close_hover();
            }
        });
    layer.push(seat);
    // The caret can be out of sight.
    if word[1] < body[1] || word[1] + word[3] > body[1] + body[3] {
        return;
    }
    let said = Markdown::new(card.text.as_str())
        .key("lsp/hover-text")
        .style(MarkdownStyle::from_kit(k).rule_margin(8.0, 8.0))
        .missing_image(MissingImage::AltText)
        .html_as_text(true)
        .link_menu(false)
        .build(k);
    let scroll = ScrollSpec {
        stick_bottom: false,
    };
    HoverCard::new("lsp/hover")
        .label("About the word")
        .role("note")
        .anchor_rect(word)
        .placement(Placement::TopStart)
        .max_width(560.0)
        .open(true)
        .on_hover(|s: &mut Ide, on| s.on_card(on, Instant::now()))
        .child(
            col()
                .w_full()
                .max_h(260.0)
                .padding(4.0)
                .scroll(scroll)
                .child(said),
        )
        .build_overlay(k, layer);
    // The keyboard stays where it is if the card is pressed. Without `on_press` Rune takes that for
    // a press on nothing, which takes the keyboard from a field.
    if let Some(card) = layer.pop() {
        layer.push(
            card.preserve_focus_on_press(true)
                .on_press(|_: &mut Ide| ()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{BACK, Commands, DEFINITION, PLACES, Place, REFERENCES, applies};
    use crate::lsp::client::State;
    use crate::lsp::typing::{Completion, Signature};
    use crate::quick_open::choose;
    use crate::testing::{Fixture, click, live_window, place, poll_until, told};
    use lsp_types::GotoDefinitionResponse;
    use rune::PhysicalInput;
    use rune::{Key, KeyEvent, Mods, Runtime};
    use std::fs;
    use std::sync::{Arc, Mutex};

    const HOVER: &str = "textDocument/hover";
    const DEFINE: &str = "textDocument/definition";
    const REFER: &str = "textDocument/references";
    const SHOW: &str = "editor.action.showHover";

    type Log = Arc<Mutex<Vec<String>>>;

    fn range(line: u32, from: u32, to: u32) -> Value {
        json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}})
    }

    /// A place in a file of the folder, for the fake server.
    fn at(file: &str, range: Value) -> Value {
        json!({"uri": format!("$ROOT/{file}"), "range": range})
    }

    fn uri(path: &Path) -> String {
        uri_of(path).unwrap().as_str().to_owned()
    }

    fn caps() -> Value {
        json!({
            "textDocumentSync": 1, "hoverProvider": true,
            "definitionProvider": {}, "referencesProvider": true
        })
    }

    /// `a.rs` in front, the other files on the disk, and a server that says this.
    fn open_with(files: &[(&str, &str)], mut script: Value) -> (Fixture, Log) {
        let names: Vec<_> = files.iter().map(|f| f.0).collect();
        let mut f = Fixture::new(&names);
        for (name, text) in files {
            fs::write(f.path(name), text).unwrap();
        }
        f.open("a.rs");
        if script["capabilities"].is_null() {
            script["capabilities"] = caps();
        }
        let log = f.ide.attach_fake("rs", script);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        f.ide.docs[0].text.set_caret(0);
        (f, log)
    }

    fn open(files: &[(&str, &str)], method: &str, reply: Value) -> (Fixture, Log) {
        open_with(files, json!({"replies": {method: reply}}))
    }

    /// Until all that was asked for has come. How often it was this.
    fn settle(ide: &mut Ide, log: &Log, method: &str) -> usize {
        let all = told(ide, log);
        poll_until(ide, |s| s.lsp.clients[0].next_limit().is_none());
        all.iter().filter(|(m, _)| m == method).count()
    }

    fn front(ide: &Ide) -> (String, &str) {
        let doc = ide.active_doc().unwrap();
        (name(&doc.path), doc.text.selected())
    }

    fn card(ide: &Ide) -> Option<&str> {
        ide.lsp.hover.as_ref().map(|h| h.text.as_str())
    }

    fn rows(ide: &Ide) -> Vec<(String, String)> {
        let Overlay::Places(p) = &ide.overlay else {
            panic!("no list")
        };
        let rows = p.rows.iter();
        rows.map(|r| (r.label.clone(), r.detail.clone())).collect()
    }

    /// A problem that a server found in this file.
    fn problem(ide: &mut Ide, file: &str, range: Value, said: &str) {
        let uri = uri(&ide.folder.clone().unwrap().join(file));
        let list = json!([{"range": range, "message": said}]);
        let params = json!({"uri": uri, "diagnostics": list});
        ide.take_diagnostics(vec![("rust-analyzer".into(), params)]);
    }

    #[test]
    fn answers_come_in_three_forms() {
        let path = std::env::temp_dir().join("b.rs");
        let spot = |line, col| Spot { line, col };
        let want = Target {
            path: path.clone(),
            start: spot(2, 4),
            end: spot(2, 7),
        };
        let one = json!({"uri": uri(&path), "range": range(2, 4, 7)});
        let link = json!({
            "targetUri": uri(&path), "targetRange": range(1, 0, 9),
            "targetSelectionRange": range(2, 4, 7)
        });
        let as_sent = |form: GotoDefinitionResponse| json!(form);
        for reply in [
            as_sent(GotoDefinitionResponse::Scalar(
                serde_json::from_value(one.clone()).unwrap(),
            )),
            as_sent(GotoDefinitionResponse::Array(
                serde_json::from_value(json!([one])).unwrap(),
            )),
            as_sent(GotoDefinitionResponse::Link(
                serde_json::from_value(json!([link])).unwrap(),
            )),
        ] {
            assert_eq!(read_places(&reply), (vec![Ok(want.clone())], 0));
        }
        // Without a file, too long, and not as the protocol has it.
        let mut odd = one.clone();
        odd["uri"] = json!("jdt://contents/x.class");
        let shown = vec![Err("jdt://contents/x.class".to_owned())];
        assert_eq!(read_places(&odd), (shown, 0));
        odd["uri"] = json!(format!("file:///C:/{}", "x".repeat(MAX_URI)));
        assert_eq!(read_places(&odd), (vec![], 0));
        let mut backwards = one.clone();
        backwards["range"] = range(2, 4, 1);
        let found = read_places(&backwards).0;
        assert_eq!(found[0].as_ref().unwrap().end, spot(2, 4));
        let none = json!({"uri": uri(&path)});
        for odd in [
            json!(null),
            json!([]),
            json!(5),
            json!("x"),
            none,
            json!([5]),
        ] {
            assert_eq!(read_places(&odd), (vec![], 0));
        }
    }

    #[test]
    fn one_definition_opens_and_selects() {
        let files = [("a.rs", "\r\nmain"), ("b.rs", "x\r\n/*😀*/ name;\r\n")];
        // Two units for the sign.
        let (mut f, log) = open(&files, DEFINE, at("b.rs", range(1, 7, 11)));
        f.ide.docs[0].text.set_caret(3);
        f.run(DEFINITION);
        let all = told(&mut f.ide, &log);
        assert_eq!(
            all.last().unwrap().1["position"],
            json!({"line": 1, "character": 2})
        );
        poll_until(&mut f.ide, |s| s.docs.len() == 2);
        assert_eq!(front(&f.ide), ("b.rs".into(), "name"));
        assert!(f.ide.effects.contains(&Effect::Focus(EDITOR)));
        assert!(f.ide.effects.contains(&Effect::ShowMatch));
        // The name is selected now. That is no reason not to ask again.
        f.run(DEFINITION);
        assert_eq!(settle(&mut f.ide, &log, DEFINE), 1);
        // The file may have fewer lines by now.
        f.ide.docs[1].text = rune::TextEdit::new("x");
        f.ide.docs[1].saved = "x".into();
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(f.ide.docs[1].text.focus, 1);
    }

    #[test]
    fn a_definition_in_the_other_group_focuses_it() {
        let files = [("a.rs", "main"), ("b.rs", "x\nname")];
        let (mut f, log) = open(&files, DEFINE, at("b.rs", range(1, 0, 4)));
        f.open("b.rs");
        f.ide.split_editor();
        f.ide.go_to_group(0);
        f.ide.effects.clear();
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(front(&f.ide), ("b.rs".into(), "name"));
        assert_eq!((f.ide.groups.focused, f.ide.docs.len()), (1, 2));
        assert_eq!(f.ide.editor_key(EDITOR), "editor2/code");
        assert!(f.ide.effects.contains(&Effect::Focus(EDITOR)));
        // And back.
        f.run(BACK);
        assert_eq!(front(&f.ide).0, "a.rs");
        assert_eq!(f.ide.groups.focused, 0);
        // An answer that comes after the user went to the other group takes nobody away.
        f.run(DEFINITION);
        f.ide.focus_group(1);
        f.ide.focus_group(0);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(f.ide.groups.focused, 0);
        // The card and the lists go with the group.
        f.run(SHOW);
        problem(&mut f.ide, "a.rs", range(0, 0, 4), "wrong");
        f.run(SHOW);
        assert!(f.ide.lsp.hover.is_some());
        f.ide.focus_group(1);
        assert!(f.ide.lsp.hover.is_none());
    }

    #[test]
    fn several_definitions_are_listed() {
        let there = || at("b.rs", range(1, 2, 5));
        let reply = json!([
            at("a.rs", range(0, 0, 1)),
            there(),
            there(),
            at("c.rs", range(8, 0, 1))
        ]);
        let files = [
            ("a.rs", "one"),
            ("b.rs", "x\n  two\t\u{202e}"),
            ("c.rs", ""),
        ];
        let (mut f, log) = open(&files, DEFINE, reply);
        f.open("b.rs");
        f.open("a.rs");
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        // The line of a file that is not open is not read.
        let row = |label: &str, line: &str| (label.to_owned(), line.to_owned());
        let want = [
            row("a.rs:1", "one"),
            row("b.rs:2", "two\t<U+202E>"),
            row("c.rs:9", ""),
        ];
        assert_eq!(rows(&f.ide), want);
        assert_eq!(f.ide.docs.len(), 2);
        assert_eq!(front(&f.ide).0, "a.rs");
        choose(&mut f.ide, "1");
        assert_eq!(front(&f.ide), ("b.rs".into(), "two"));
        assert!(!f.ide.has_overlay());
        assert_eq!(f.ide.places_back.len(), 1);
    }

    #[test]
    fn an_answer_after_a_tab_change_is_dropped() {
        let changes: [fn(&mut Ide); 4] = [
            |s| {
                let other = s.docs[0].path.with_file_name("b.rs");
                s.open_file(&other);
            },
            |s| s.docs[0].text.insert("x"),
            |s| s.show_picker(Overlay::Palette),
            |s| s.forget_jump(),
        ];
        for (n, change) in changes.into_iter().enumerate() {
            for id in [DEFINITION, REFERENCES] {
                let files = [("a.rs", "one"), ("b.rs", ""), ("c.rs", "")];
                let to = || at("c.rs", range(0, 0, 0));
                let replies = json!({DEFINE: to(), REFER: to()});
                let (mut f, log) = open_with(&files, json!({"replies": replies}));
                f.run(id);
                told(&mut f.ide, &log);
                change(&mut f.ide);
                f.ide.notice = None;
                poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
                assert_ne!(front(&f.ide).0, "c.rs", "{n}");
                assert!(!matches!(f.ide.overlay, Overlay::Places(_)), "{n}");
                assert_eq!(f.ide.notice, None, "{n}");
                assert!(f.ide.places_back.is_empty(), "{n}");
            }
        }
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn hover_waits_and_shows_problems_first() {
        let reply = json!({"contents": {"kind": "markdown", "value": "**said**"}});
        let (mut f, log) = open(&[("a.rs", "let name = 1;")], HOVER, reply);
        problem(&mut f.ide, "a.rs", range(0, 4, 8), "not used_");
        let t = Instant::now();
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);
        f.ide.hover_at(Some(5), t);
        // Along the word is still on it.
        f.ide.hover_at(Some(6), t + 300 * MS);
        let (_, next) = f.ide.tick(t + 499 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);
        assert!(card(&f.ide).is_none());
        assert!(next.unwrap() <= t + 500 * MS);
        f.ide.tick(t + 500 * MS);
        // The problem does not wait for the server.
        assert_eq!(card(&f.ide), Some(r"not used\_"));
        assert_eq!(settle(&mut f.ide, &log, HOVER), 1);
        assert_eq!(card(&f.ide), Some("not used\\_\n\n---\n\n**said**"));
        assert_eq!(f.ide.lsp.hover.as_ref().unwrap().range, 4..8);
        f.ide.hover_at(Some(4), t + 600 * MS);
        f.ide.tick(t + 2000 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);

        // Over the gap onto the card.
        f.ide.hover_at(None, t + 3000 * MS);
        f.ide.tick(t + 3299 * MS);
        assert!(card(&f.ide).is_some());
        f.ide.on_card(true, t + 3299 * MS);
        f.ide.tick(t + 9000 * MS);
        assert!(card(&f.ide).is_some());
        // And away.
        f.ide.on_card(false, t + 9000 * MS);
        f.ide.tick(t + 9299 * MS);
        assert!(card(&f.ide).is_some());
        assert!(f.ide.tick(t + 9300 * MS).0);
        assert!(card(&f.ide).is_none());
    }

    #[test]
    fn leaving_before_the_time_asks_nothing() {
        let reply = json!({"contents": "said"});
        let (mut f, log) = open(&[("a.rs", "one two"), ("b.rs", "x")], HOVER, reply);
        let t = Instant::now();
        f.ide.hover_at(Some(1), t);
        f.ide.hover_at(None, t + 499 * MS);
        f.ide.tick(t + 900 * MS);
        // A space, and past the end.
        f.ide.hover_at(Some(3), t);
        f.ide.hover_at(Some(99), t);
        f.ide.tick(t + 900 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);
        // Another tab.
        f.ide.hover_at(Some(0), t);
        f.open("b.rs");
        f.ide.tick(t + 900 * MS);
        f.open("a.rs");
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);
        // The time begins again with the next word, and an answer about the first is not wanted.
        f.ide.hover_at(Some(1), t);
        f.ide.tick(t + 500 * MS);
        assert_eq!(told(&mut f.ide, &log).last().unwrap().0, HOVER);
        f.ide.hover_at(Some(5), t + 600 * MS);
        f.ide.tick(t + 1099 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 0);
        assert!(card(&f.ide).is_none());
        f.ide.tick(t + 1100 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 1);
        assert_eq!(f.ide.lsp.hover.as_ref().unwrap().range, 4..7);
    }

    #[test]
    fn a_newer_hover_cancels_the_older() {
        let script = json!({"ignore": [HOVER, DEFINE, REFER]});
        let (mut f, log) = open_with(&[("a.rs", "one")], script);
        f.run(SHOW);
        f.run(SHOW);
        f.run(DEFINITION);
        f.run(REFERENCES);
        let count = |all: &[(String, Value)], m: &str| all.iter().filter(|a| a.0 == m).count();
        let all = told(&mut f.ide, &log);
        assert_eq!((count(&all, HOVER), count(&all, "$/cancelRequest")), (2, 2));
        f.ide.close_hover();
        assert_eq!(count(&told(&mut f.ide, &log), "$/cancelRequest"), 1);
        f.ide.forget_jump();
        assert!(f.ide.lsp.clients[0].next_limit().is_none());
    }

    #[test]
    fn going_back_returns_to_the_caret() {
        let files = [("a.rs", "x\n\u{e9}name()\n"), ("b.rs", "fn name")];
        let (mut f, log) = open(&files, DEFINE, at("b.rs", range(0, 3, 7)));
        f.ide.docs[0].text.set_caret(6);
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(front(&f.ide), ("b.rs".into(), "name"));
        f.ide.close_tabs(|d| name(&d.path) == "a.rs");
        f.run(BACK);
        assert_eq!(front(&f.ide), ("a.rs".into(), ""));
        assert_eq!(f.ide.active_doc().unwrap().text.focus, 6);
        assert!(f.ide.places_back.is_empty());
        f.ide.effects.clear();
        f.run(BACK);
        assert_eq!(front(&f.ide).0, "a.rs");
        assert!(f.ide.notice.is_none() && f.ide.effects.is_empty());

        // One without a file that is closed is passed over, and so is where the caret is already.
        f.ide.note_place();
        f.ide.new_untitled();
        f.ide.note_place();
        f.ide.remove_tab(f.ide.active.unwrap());
        f.open("b.rs");
        f.ide.note_place();
        f.run(BACK);
        assert_eq!(front(&f.ide).0, "a.rs");
        // Open, it is a tab like any other.
        f.ide.new_untitled();
        f.ide.note_place();
        let untitled = f.ide.active;
        f.open("b.rs");
        f.run(BACK);
        assert_eq!(f.ide.active, untitled);
        // Another folder has nothing to do with these.
        f.ide.note_place();
        fs::create_dir(f.dir.path().join("other")).unwrap();
        f.ide.open_folder(f.dir.path().join("other"));
        assert!(f.ide.places_back.is_empty());
    }

    #[test]
    fn going_back_is_bounded() {
        let lines = "x\n".repeat(60);
        let (mut f, _log) = open(&[("a.rs", &lines)], DEFINE, Value::Null);
        for line in 1..=51 {
            let spot = Spot { line, col: 0 };
            let path = f.ide.docs[0].path.clone();
            f.ide.jump(&Target {
                path,
                start: spot,
                end: spot,
            });
        }
        assert_eq!(f.ide.places_back.len(), 50);
        // The one left first is gone.
        assert_eq!(f.ide.places_back[0].1.line, 1);
        // Of one line only the last caret is kept.
        f.ide.note_place();
        f.ide.docs[0].text.set_caret(103);
        f.ide.note_place();
        let cols: Vec<_> = f.ide.places_back.iter().rev().map(|p| p.1).collect();
        assert_eq!(
            cols[..2],
            [Spot { line: 51, col: 1 }, Spot { line: 50, col: 0 }]
        );
    }

    /// Each of these takes the user from a place.
    #[test]
    fn other_jumps_are_gone_back_from_too() {
        let files = [("a.rs", "one\ntwo\nthree\n"), ("b.rs", "x\n")];
        let (mut f, _log) = open(&files, DEFINE, Value::Null);
        problem(&mut f.ide, "b.rs", range(0, 0, 1), "wrong");
        let jumps: [fn(&mut Ide); 4] = [
            |s| {
                s.quick_open();
                choose(s, "b.rs");
            },
            |s| {
                s.show_picker(Overlay::GoToLine);
                choose(s, "3:1");
            },
            |s| s.step_problem(true),
            |s| s.open_problem("b.rs//0", false),
        ];
        for jump in jumps {
            f.open("a.rs");
            f.ide.docs[0].text.set_caret(5);
            jump(&mut f.ide);
            assert_ne!(f.ide.here().unwrap().1, Spot { line: 1, col: 1 });
            f.run(BACK);
            assert_eq!(front(&f.ide).0, "a.rs");
            assert_eq!(f.ide.here().unwrap().1, Spot { line: 1, col: 1 });
            assert!(f.ide.places_back.is_empty());
        }
    }

    #[test]
    fn a_definition_outside_opens_without_a_server() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let home = std::env::home_dir().unwrap();
        let out = f.dir.path().canonicalize().unwrap().join("lib out.rs");
        let out = crate::app::entry_path(&out).unwrap();
        fs::write(&out, "fn name").unwrap();
        let there = json!({"uri": uri(&out), "range": range(0, 3, 7)});
        let hidden = json!({"uri": uri(&home.join("x/y.rs")), "range": range(0, 3, 7)});
        let script = json!({
            "capabilities": caps(), "replies": {DEFINE: there, REFER: [hidden, there]}
        });
        let log = f.ide.attach_fake("rs", script);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(front(&f.ide), ("lib out.rs".into(), "name"));
        // The server is not told of it, and there it cannot be asked.
        f.run(DEFINITION);
        assert_eq!(f.ide.notice.as_deref(), Some("No definition found."));
        let all = told(&mut f.ide, &log);
        assert!(
            !all.iter()
                .any(|(m, p)| m == DEFINE || p.to_string().contains("lib"))
        );
        f.run(BACK);
        assert_eq!(front(&f.ide).0, "a.rs");
        // In a list it has its name only.
        f.run(REFERENCES);
        settle(&mut f.ide, &log, REFER);
        let labels: Vec<_> = rows(&f.ide).into_iter().map(|r| r.0).collect();
        assert_eq!(labels, ["y.rs:1 (outside)", "lib out.rs:1 (outside)"]);
        // One that is not there says so, and the keyboard goes back to the editor.
        f.ide.effects.clear();
        choose(&mut f.ide, "0");
        assert!(
            f.ide
                .notice
                .as_ref()
                .unwrap()
                .starts_with("Can't edit y.rs")
        );
        assert_eq!(f.ide.effects, [Effect::Focus(EDITOR)]);
        assert_eq!(front(&f.ide).0, "a.rs");
    }

    /// A look at such a path would already send the user's name there.
    #[test]
    #[cfg(windows)]
    fn a_place_on_another_computer_is_refused() {
        let there =
            || json!({"uri": "file://no-such-host.invalid/share/x.rs", "range": range(0, 0, 1)});
        let replies = json!({DEFINE: there(), REFER: [there(), at("a.rs", range(0, 0, 1))]});
        let (mut f, log) = open_with(&[("a.rs", "one")], json!({"replies": replies}));
        let started = Instant::now();
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        let said = r"Can't open \\no-such-host.invalid\share\x.rs.";
        assert_eq!(f.ide.notice.as_deref(), Some(said));
        assert_eq!((f.ide.docs.len(), f.ide.places_back.len()), (1, 0));
        f.run(REFERENCES);
        settle(&mut f.ide, &log, REFER);
        assert_eq!(rows(&f.ide), [("a.rs:1".into(), "one".into())]);
        assert!(started.elapsed().as_secs() < 2, "it was looked for");
        // With the folder on that share it is in the folder.
        f.ide.folder = Some(r"\\No-such-host.invalid\share".into());
        let (start, end) = (Spot { line: 0, col: 0 }, Spot { line: 0, col: 0 });
        let path = r"\\no-such-host.invalid\share\x.rs".into();
        let got = f.ide.may_open(Target { path, start, end }).unwrap();
        assert_eq!(
            got.path.to_str(),
            Some(r"\\No-such-host.invalid\share\x.rs")
        );
    }

    #[test]
    fn nothing_found_is_said() {
        for (id, method, said) in [
            (DEFINITION, DEFINE, "No definition found."),
            (REFERENCES, REFER, "No references found."),
        ] {
            let (mut f, log) = open(&[("a.rs", "one")], method, json!([]));
            f.run(id);
            assert_eq!(f.ide.notice, None);
            assert_eq!(settle(&mut f.ide, &log, method), 1);
            assert_eq!(f.ide.notice.as_deref(), Some(said));
            // The server failed.
            f.ide.notice = None;
            let (path, sent) = (f.ide.docs[0].path.clone(), "one".to_owned());
            f.ide
                .take_jump_answer(Ask::Definition { path, sent }, &json!(null));
            assert!(f.ide.notice.is_some());
        }
        let mut place = at("a.rs", range(0, 0, 1));
        place["uri"] = json!(format!("untitled:{}\u{202e}", "x".repeat(900)));
        let (mut f, log) = open(&[("a.rs", "one")], DEFINE, place);
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        let said = f.ide.notice.clone().unwrap();
        assert!(
            said.starts_with("Can't open untitled:xxx") && said.len() < 230,
            "{said}"
        );
    }

    #[test]
    fn a_server_that_cannot_is_not_asked() {
        for no in [
            json!({}),
            json!({
                "hoverProvider": false, "definitionProvider": false, "referencesProvider": false
            }),
        ] {
            let (mut f, log) = open_with(&[("a.rs", "one")], json!({"capabilities": no}));
            f.run(SHOW);
            assert!(f.ide.notice.is_none() && card(&f.ide).is_none());
            f.run(DEFINITION);
            assert_eq!(f.ide.notice.as_deref(), Some("No definition found."));
            f.run(REFERENCES);
            assert_eq!(f.ide.notice.as_deref(), Some("No references found."));
            let all = told(&mut f.ide, &log);
            assert!(
                all.iter()
                    .all(|(m, _)| ![HOVER, DEFINE, REFER].contains(&m.as_str()))
            );
        }
        // It does not hear of changes, and there was one.
        let mut old = caps();
        old["textDocumentSync"] = json!(0);
        let (mut f, log) = open_with(&[("a.rs", "one")], json!({"capabilities": old}));
        f.run(DEFINITION);
        assert_eq!(settle(&mut f.ide, &log, DEFINE), 1);
        f.edit();
        f.run(DEFINITION);
        assert_eq!(settle(&mut f.ide, &log, DEFINE), 0);
    }

    #[test]
    fn hover_contents_cases() {
        let read = |contents: Value| read_hover(&json!({"contents": contents}));
        assert_eq!(read(json!("**a**  b\r\n\r\n    c")), "**a**  b\n\n    c");
        let code = json!({"language": "rust", "value": "fn a()\n    b"});
        assert_eq!(read(code.clone()), "```rust\nfn a()\n    b\n```");
        let both = read(json!([code, "said", "", {"language": "x`\ny", "value": "``` z"}]));
        let want = "```rust\nfn a()\n    b\n```\n\n---\n\nsaid\n\n---\n\n````xy\n``` z\n````";
        assert_eq!(both, want);
        assert_eq!(read(json!({"kind": "markdown", "value": "*a*"})), "*a*");
        let plain = json!({"kind": "plaintext", "value": " *a* <b>\n1. c\n"});
        assert_eq!(read(plain), "\\*a\\* \\<b\\>\\\n1\\. c");
        for none in [
            json!(null),
            json!([]),
            json!(" \n"),
            json!(5),
            json!([5, {}]),
        ] {
            assert_eq!(read(none), "");
        }
        // What would not show, also as a number, and the home folder.
        let home = std::env::home_dir().unwrap().display().to_string();
        let odd = format!("\u{202e}\u{7}&#x202E;&#8238;&#0;&#39;&#99999999999; {home}\\x");
        let read = read(json!(odd));
        assert!(!read.contains(&home) && !read.contains('\u{202e}'));
        let want = "<U+202E>\u{2407}<U+202E><U+202E>\u{2400}&#39;&#99999999999; ~\\x";
        assert_eq!(read, want);
        // Nor does the path of the home folder come out of numbers.
        let path = json!({"contents": "C:&#92;Users&#x5c;&#109;e &#8217;"});
        let want = "C:&amp;#92;Users&amp;#x5c;&amp;#109;e &#8217;";
        assert_eq!(read_hover(&path), want);
        // Rune knows signs by name too: these would not show, or would show the home folder.
        let named =
            "&rlm;&ZeroWidthSpace; C:&bsol;Users \\&rlm; \\\\&rlm; &lt;&amp;&nbsp;&quot; a&b;";
        let want = "\\&rlm;\\&ZeroWidthSpace; C:\\&bsol;Users \\&rlm; \\\\\\&rlm; &lt;&amp;&nbsp;&quot; a\\&b;";
        assert_eq!(read_hover(&json!({"contents": named})), want);
    }

    #[test]
    fn a_huge_answer_is_cut() {
        let home = std::env::home_dir().unwrap().display().to_string();
        let start = Instant::now();
        let huge = format!("{home} ").repeat((60 << 20) / (home.len() + 1));
        let huge = json!({"contents": [huge, huge]});
        let cut = Instant::now();
        let read = read_hover(&huge);
        assert!(read.len() <= MAX_SHOWN + 4 && read.ends_with('…') && !read.contains(&home));
        assert!(cut.elapsed().as_secs() < 5);
        let lines = read_hover(&json!({"contents": "a\n".repeat(5000)}));
        assert_eq!(lines.lines().count(), MAX_LINES + 1);

        let all: Vec<_> = (0..100_000)
            .map(|i| json!({"uri": "file:///C:/x/b.rs", "range": range(i, 0, 1)}))
            .collect();
        let (mut f, _log) = open(&[("a.rs", "one")], DEFINE, Value::Null);
        let (path, sent) = (f.ide.docs[0].path.clone(), "one".to_owned());
        f.ide
            .take_jump_answer(Ask::References { path, sent }, &json!(all));
        assert_eq!(f.ide.lsp.places.len(), 1000);
        let shown = rows(&f.ide);
        assert_eq!(
            (shown.len(), shown[200].0.as_str()),
            (201, "and 99800 more")
        );
        // That row leads nowhere.
        choose(&mut f.ide, "");
        assert!(matches!(f.ide.overlay, Overlay::Places(_)));
        assert!(start.elapsed().as_secs() < 60);
    }

    #[test]
    fn a_hover_has_the_editor_to_itself() {
        let covers: [fn(&mut Ide); 5] = [
            |s| s.overlay = Overlay::Settings,
            |s| {
                s.scm.shown = Some(crate::scm::Shown {
                    path: "a.rs".into(),
                    staged: false,
                    note: None,
                })
            },
            |s| {
                s.lsp.signature = Some(Signature {
                    path: PathBuf::new(),
                    caret_line: 0,
                    label: "x".into(),
                    active: None,
                    doc: String::new(),
                })
            },
            |s| s.lsp.completion = Some(Completion::empty()),
            |s| s.docs[0].text.insert("x"),
        ];
        for (n, cover) in covers.into_iter().enumerate() {
            // It shows already, the answer is on its way, or the pointer comes later.
            for step in 0..3 {
                let reply = json!({"contents": "said"});
                let (mut f, log) = open(&[("a.rs", "one")], HOVER, reply);
                let t = Instant::now();
                f.ide.hover_at(Some(1), t);
                if step < 2 {
                    f.ide.tick(t + WAIT);
                    told(&mut f.ide, &log);
                }
                if step == 0 {
                    settle(&mut f.ide, &log, HOVER);
                    assert!(card(&f.ide).is_some());
                }
                cover(&mut f.ide);
                if step == 2 {
                    f.ide.tick(t + WAIT);
                    // The change of the text asks about the new one.
                    let asked = usize::from(n == 4);
                    assert_eq!(settle(&mut f.ide, &log, HOVER), asked, "{n}");
                    continue;
                }
                poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
                f.ide.check_hover();
                assert!(card(&f.ide).is_none(), "{n} {step}");
            }
        }
    }

    #[test]
    fn the_keys_count_only_in_the_editor() {
        for place in PLACES {
            for id in [SHOW, DEFINITION, REFERENCES] {
                assert_eq!(applies(id, place), place == Place::Editor);
            }
            assert_eq!(applies(BACK, place), place != Place::Terminal);
        }
        // A change over the text goes first, but not for nothing.
        let (mut f, _log) = open(&[("a.rs", "one")], DEFINE, Value::Null);
        for (id, stays) in [
            (DEFINITION, false),
            (REFERENCES, false),
            (SHOW, false),
            (BACK, true),
        ] {
            f.ide.scm.shown = Some(crate::scm::Shown {
                path: "a.rs".into(),
                staged: false,
                note: None,
            });
            Commands::run(&mut f.ide, id);
            assert_eq!(f.ide.scm.shown.is_some(), stays, "{id}");
        }
    }

    // In the window.

    fn in_window(text: &str, script: Value) -> (Fixture, Runtime<Ide>, Log) {
        let files = [("a.rs", text), ("b.rs", "fn name")];
        let (mut f, log) = open_with(&files, script);
        let none = f.path("no.json");
        let ide = std::mem::replace(&mut f.ide, Ide::new(none));
        (f, live_window(ide), log)
    }

    fn said() -> Value {
        json!({"replies": {HOVER: {"contents": "said"}, DEFINE: at("b.rs", range(0, 3, 7))}})
    }

    fn press(rt: &mut Runtime<Ide>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
    }

    fn wait(rt: &mut Runtime<Ide>, done: impl Fn(&Ide) -> bool) {
        let start = Instant::now();
        while !done(&rt.state) {
            assert!(start.elapsed().as_secs() < 5, "it did not come");
            std::thread::sleep(Duration::from_millis(5));
            rt.frame(0.02);
        }
        for _ in 0..3 {
            rt.frame(0.3);
        }
    }

    fn rect(rt: &Runtime<Ide>, key: &str) -> Option<[f32; 4]> {
        let all = rt.elements();
        all.iter()
            .find(|e| e.key.as_deref() == Some(key))
            .map(|e| e.rect)
    }

    /// Where the window shows this byte of the text.
    fn point(rt: &Runtime<Ide>, byte: usize) -> (f32, f32) {
        let [x, y, w, h] = rect(rt, "editor/body").unwrap();
        for dy in 0..(h / 4.0) as i32 {
            for dx in 0..(w / 3.0) as i32 {
                let at = (x + dx as f32 * 3.0, y + dy as f32 * 4.0);
                if rt.text_offset_at("input", at.0, at.1) == Some(byte) && at.0 > x + 48.0 {
                    return (at.0 + 5.0, at.1 + 10.0);
                }
            }
        }
        panic!("it is not in sight")
    }

    const CARD: &str = "lsp/hover-card";

    #[test]
    fn the_card_comes_with_the_pointer_and_goes_with_it() {
        let (_f, mut rt, _log) = in_window("one two\n\n\n\n\n\n\n\n\n\n\n\n\nx", said());
        let (x, y) = point(&rt, 5);
        rt.pointer_move(x, y);
        rt.frame(0.02);
        assert!(card(&rt.state).is_none());
        wait(&mut rt, |s| s.lsp.hover.is_some());
        assert_eq!(rt.state.lsp.hover.as_ref().unwrap().range, 4..7);
        let there = rect(&rt, CARD).unwrap();
        // Beside the word: right above or below it.
        let gap = (there[1] - y).max(y - there[1] - there[3]);
        assert!((0.0..30.0).contains(&gap), "{there:?} {y}");
        assert!((there[0] - x).abs() < 60.0);
        assert_eq!(place(&mut rt), Place::Editor);
        // On the card it stays, and a press there leaves the keyboard in the editor.
        let on = (there[0] + 20.0, there[1] + there[3] / 2.0);
        rt.pointer_move(on.0, on.1);
        rt.frame(0.1);
        std::thread::sleep(LEAVE + 50 * MS);
        rt.frame(0.1);
        assert!(card(&rt.state).is_some());
        rt.pointer_down(on.0, on.1);
        rt.pointer_up(on.0, on.1);
        assert_eq!(place(&mut rt), Place::Editor);
        assert!(card(&rt.state).is_some());
        rt.pointer_move(there[0] + 20.0, y + 200.0);
        rt.frame(0.1);
        wait(&mut rt, |s| s.lsp.hover.is_none());
        assert!(rect(&rt, CARD).is_none());
    }

    #[test]
    fn keys_scrolling_and_the_window_close_the_card() {
        let text = "one two\n".repeat(200);
        let leave: [fn(&mut Runtime<Ide>); 6] = [
            |rt| press(rt, Key::Right, Mods::NONE),
            |rt| press(rt, Key::Text("x".into()), Mods::NONE),
            |rt| {
                let [x, y, ..] = rect(rt, "editor/body").unwrap();
                for _ in 0..4 {
                    rt.wheel(x + 200.0, y + 300.0, -30.0);
                    rt.frame(0.05);
                }
            },
            |rt| rt.update(|s, tx| crate::app::on_focus(s, false, tx)),
            |rt| {
                rt.update(|s, _| {
                    let other = s.docs[0].path.with_file_name("b.rs");
                    s.open_file(&other);
                })
            },
            |rt| {
                let (x, y) = point(rt, 40);
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
            },
        ];
        for (n, leave) in leave.into_iter().enumerate() {
            let (_f, mut rt, _log) = in_window(&text, said());
            rt.update(|s, _| s.show_hover());
            wait(&mut rt, |s| s.lsp.hover.is_some());
            assert!(rect(&rt, CARD).is_some(), "{n}");
            // By itself it stays.
            rt.frame(1.0);
            assert!(card(&rt.state).is_some(), "{n}");
            leave(&mut rt);
            rt.frame(0.1);
            assert!(card(&rt.state).is_none(), "{n}");
            rt.frame(0.5);
            assert!(rect(&rt, CARD).is_none(), "{n}");
        }
    }

    /// The editor that fades out has a highlight of the same key.
    #[test]
    fn going_back_shows_the_line() {
        let (_f, mut rt, _log) = in_window(&"one two\n".repeat(200), said());
        rt.update(|s, _| s.docs[0].text.set_caret(150 * 8));
        press(&mut rt, Key::Function(12), Mods::NONE);
        wait(&mut rt, |s| s.docs.len() == 2);
        press(&mut rt, Key::Left, Mods::ALT);
        for _ in 0..10 {
            rt.frame(0.3);
        }
        let doc = rt.state.active_doc().unwrap();
        assert_eq!(
            (name(&doc.path).as_str(), doc.text.focus),
            ("a.rs", 150 * 8)
        );
        // Of 200 lines, line 150 is in sight only if far more than half is above the pane.
        let [_, y, ..] = rect(&rt, "code-pane").unwrap();
        assert!(y < -1500.0, "{y}");
    }

    #[test]
    fn escape_closes_the_hover_after_the_list_and_the_hint() {
        let (_f, mut rt, _log) = in_window("one", said());
        rt.update(|s, _| s.show_hover());
        wait(&mut rt, |s| s.lsp.hover.is_some());
        // A caret that stays shows that the editor did not get the key.
        rt.update(|s, _| s.docs[0].text.set_selection(0, 3));
        press(&mut rt, Key::Escape, Mods::NONE);
        assert!(card(&rt.state).is_none());
        assert_eq!(rt.state.docs[0].text.selected(), "one");
        assert_eq!(place(&mut rt), Place::Editor);
        // They never show together: only the order in the handler can be looked at.
        let escape = KeyEvent {
            key: Key::Escape,
            mods: Mods::NONE,
        };
        rt.update(|s, tx| {
            s.show_card(0, "said");
            s.lsp.completion = Some(Completion::empty());
            s.lsp.signature = Some(Signature {
                path: PathBuf::new(),
                caret_line: 0,
                label: "x".into(),
                active: None,
                doc: String::new(),
            });
            let mut left = Vec::new();
            for _ in 0..3 {
                assert!(crate::lsp::typing::on_key(s, &escape, tx));
                let lsp = &s.lsp;
                left.push((
                    lsp.completion.is_some(),
                    lsp.signature.is_some(),
                    lsp.hover.is_some(),
                ));
            }
            assert_eq!(
                left,
                [
                    (false, true, true),
                    (false, false, true),
                    (false, false, false)
                ]
            );
            assert!(!crate::lsp::typing::on_key(s, &escape, tx));
        });
    }

    #[test]
    fn ctrl_and_a_click_go_to_the_definition() {
        let (_f, mut rt, log) = in_window("one two\n", said());
        rt.update(|s, _| s.docs[0].text.set_caret(1));
        rt.frame(0.1);
        let (x, y) = point(&rt, 5);
        rt.physical_input(PhysicalInput::Modifiers(Mods::CTRL | Mods::CMD));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.physical_input(PhysicalInput::Modifiers(Mods::NONE));
        rt.frame(0.02);
        let edit = &rt.state.docs[0].text;
        assert_eq!((edit.anchor, edit.focus, edit.carets().len()), (1, 1, 1));
        wait(&mut rt, |s| s.docs.len() == 2);
        assert_eq!(front(&rt.state), ("b.rs".into(), "name"));
        assert_eq!(rt.state.places_back[0].1, Spot { line: 0, col: 1 });
        assert_eq!(place(&mut rt), Place::Editor);
        let all = told(&mut rt.state, &log);
        let asked = all.iter().find(|(m, _)| m == DEFINE).unwrap();
        assert_eq!(asked.1["position"], json!({"line": 0, "character": 5}));
        // Alt and Left, and the caret is where it was.
        press(&mut rt, Key::Left, Mods::ALT);
        assert_eq!(front(&rt.state).0, "a.rs");
        assert_eq!(rt.state.docs[0].text.focus, 1);
    }

    #[test]
    fn a_click_adds_a_caret_with_alt_and_not_with_ctrl() {
        let (_f, mut rt, _log) = in_window("one two\n", json!({"capabilities": {}}));
        for (mods, carets) in [(Mods::CTRL | Mods::CMD, 1), (Mods::ALT, 2)] {
            rt.update(|s, _| s.docs[0].text.set_caret(1));
            rt.frame(0.1);
            let (x, y) = point(&rt, 5);
            rt.physical_input(PhysicalInput::Modifiers(mods));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.physical_input(PhysicalInput::Modifiers(Mods::NONE));
            rt.frame(1.0);
            assert_eq!(rt.state.docs[0].text.carets().len(), carets);
            assert_eq!(rt.state.notice, None);
        }
    }

    /// The user went on: nothing takes the keyboard from there.
    #[test]
    fn a_key_after_the_question_drops_the_answer() {
        let (_f, mut rt, _log) = in_window("one two\n", json!({"ignore": [DEFINE]}));
        let waits = |rt: &Runtime<Ide>| rt.state.lsp.clients[0].next_limit().is_some();
        press(&mut rt, Key::Function(12), Mods::NONE);
        assert!(waits(&rt));
        press(&mut rt, Key::Right, Mods::NONE);
        assert!(!waits(&rt));
        let (_f, mut rt, _log) = in_window("one two\n", said());
        press(&mut rt, Key::Function(12), Mods::NONE);
        wait(&mut rt, |s| s.docs.len() == 2);
        assert_eq!(front(&rt.state), ("b.rs".into(), "name"));
    }

    #[test]
    fn a_press_or_leaving_drops_the_answer() {
        let leave: [fn(&mut Runtime<Ide>); 4] = [
            |rt| {
                let (x, y) = point(rt, 1);
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
            },
            |rt| click(rt, "agent/input"),
            |rt| {
                let [x, y, w, h] = rect(rt, "editor/pane").unwrap();
                rt.pointer_down(x + w / 2.0, y + h + 5.0);
                rt.pointer_up(x + w / 2.0, y + h + 5.0);
            },
            |rt| rt.update(|_, tx| tx.focus("agent/input", false)),
        ];
        for (n, leave) in leave.into_iter().enumerate() {
            let (_f, mut rt, _log) = in_window("one two\n", json!({"ignore": [DEFINE]}));
            let waits = |rt: &Runtime<Ide>| rt.state.lsp.clients[0].next_limit().is_some();
            press(&mut rt, Key::Function(12), Mods::NONE);
            rt.frame(0.3);
            assert!(waits(&rt), "{n}");
            leave(&mut rt);
            rt.frame(0.05);
            rt.frame(0.3);
            assert!(!waits(&rt), "{n}");
        }
        // An answer that was on its way all the same: it is not looked at before the click.
        let (_f, mut rt, log) = in_window("one two\n", said());
        let poll = rt.poll.take();
        press(&mut rt, Key::Function(12), Mods::NONE);
        click(&mut rt, "agent/input");
        rt.poll = poll;
        assert_eq!(settle(&mut rt.state, &log, DEFINE), 1);
        for _ in 0..5 {
            rt.frame(0.05);
        }
        assert_eq!(rt.state.docs.len(), 1);
        // With no word there it is a click as any other.
        let (_f, mut rt, log) = in_window("one    two\n", said());
        let (x, y) = point(&rt, 5);
        rt.physical_input(PhysicalInput::Modifiers(Mods::CTRL | Mods::CMD));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.3);
        assert_eq!(settle(&mut rt.state, &log, DEFINE), 0);
        assert_eq!((rt.state.docs[0].text.focus, &rt.state.notice), (5, &None));
    }

    #[test]
    fn the_answer_comes_to_a_card_that_the_pointer_went_onto() {
        let reply = json!({"contents": "said"});
        let (mut f, log) = open(&[("a.rs", "let name = 1;")], HOVER, reply);
        problem(&mut f.ide, "a.rs", range(0, 4, 8), "not used");
        let t = Instant::now();
        f.ide.hover_at(Some(5), t);
        f.ide.tick(t + 500 * MS);
        f.ide.hover_at(None, t + 510 * MS);
        f.ide.on_card(true, t + 520 * MS);
        assert_eq!(settle(&mut f.ide, &log, HOVER), 1);
        assert_eq!(card(&f.ide), Some("not used\n\n---\n\nsaid"));
        f.ide.tick(t + 5000 * MS);
        assert!(card(&f.ide).is_some());
        // Not once it closed, nor about the word before.
        let waits = |ide: &Ide| ide.lsp.clients[0].next_limit().is_some();
        for (to, later) in [(None, 900), (Some(0), 700)] {
            f.ide.close_hover();
            f.ide.hover_at(Some(5), t);
            f.ide.tick(t + 500 * MS);
            assert!(waits(&f.ide));
            f.ide.hover_at(to, t + 510 * MS);
            f.ide.tick(t + later * MS);
            assert!(!waits(&f.ide), "{to:?}");
        }
        // Without a card nothing waits for it.
        f.ide.close_hover();
        f.ide.hover_at(Some(0), t);
        f.ide.tick(t + 500 * MS);
        assert!(waits(&f.ide) && card(&f.ide).is_none());
        f.ide.hover_at(None, t + 510 * MS);
        assert!(!waits(&f.ide));
    }

    #[test]
    fn a_server_that_ends_takes_its_card_along() {
        let (mut f, log) = open(&[("a.rs", "one")], HOVER, json!({"contents": "said"}));
        f.run(SHOW);
        settle(&mut f.ide, &log, HOVER);
        assert!(card(&f.ide).is_some());
        // It gave up: there are no more starts.
        f.ide.server_stopped("no such run".into(), Instant::now());
        assert!(card(&f.ide).is_none());
    }

    /// The window's thread has a stack of 1 MiB on Windows.
    #[test]
    fn nested_markdown_leaves_room_on_the_stack() {
        let step = |mark: &str| (0..76).map(|n| "\t".repeat(n) + mark + "x\n").collect();
        let shapes: [String; 9] = [
            step("- - "),
            step("1. - "),
            step("> - "),
            "> - ".repeat(100) + "x",
            ">\t-\t".repeat(100) + "x",
            "1. ".repeat(200) + "x",
            "-\t".repeat(200) + "x",
            "**a *b ".repeat(2000) + &"c* d** ".repeat(2000),
            // As deep as it may be.
            "- ".repeat(MAX_DEPTH) + "x",
        ];
        // A debug build has no room in 1 MiB for the window alone.
        let stack = if cfg!(debug_assertions) { 1536 } else { 1024 };
        for odd in shapes {
            let drawn = move || {
                let (_f, mut rt, _log) = in_window("one", json!({}));
                rt.update(|s, _| {
                    s.show_card(0, &read_hover(&json!({"contents": odd})));
                });
                rt.frame(0.3);
                rt.frame(0.3);
                assert!(rect(&rt, CARD).is_some());
            };
            let small = std::thread::Builder::new().stack_size(stack << 10);
            small.spawn(drawn).unwrap().join().unwrap();
        }
        // An empty language makes the end of the block before out of the fence.
        let code = json!({"language": "", "value": "- ".repeat(200)});
        let text = read_hover(&json!({"contents": ["```", code]}));
        assert!(!is_deep(&text));
    }

    /// It comes from a server, which has it from the folder.
    #[test]
    fn odd_markdown_is_drawn() {
        for odd in [
            ">".repeat(MAX_HOVER),
            "- ".repeat(MAX_HOVER),
            "[".repeat(MAX_HOVER),
            "|a".repeat(MAX_HOVER) + "\n" + &"|-".repeat(MAX_HOVER),
            "![x](file:///C:/x.png) <img src=x> $\\frac{$ ```mermaid\nx".into(),
            "*_`".repeat(MAX_HOVER),
            (0..MAX_LINES).map(|n| "  ".repeat(n) + "- x\n").collect(),
            // As deep as it may be.
            ">".repeat(MAX_DEPTH - 1) + " x",
        ] {
            let (_f, mut rt, _log) = in_window("one", json!({}));
            let start = Instant::now();
            rt.update(|s, _| {
                s.show_card(0, &read_hover(&json!({"contents": odd})));
            });
            rt.frame(0.3);
            rt.frame(0.3);
            assert!(rect(&rt, CARD).is_some());
            println!("{:?} {:?}", &odd[..5], start.elapsed());
            assert!(start.elapsed().as_secs() < 10, "{}", &odd[..5]);
        }
    }

    #[test]
    fn go_back_reopens_a_replaced_preview() {
        let files = [("a.rs", "x\nname"), ("b.rs", "fn name")];
        let (mut f, log) = open(&files, DEFINE, at("b.rs", range(0, 3, 7)));
        f.ide.docs[0].preview = true;
        f.ide.docs[0].text.set_caret(4);
        f.run(DEFINITION);
        settle(&mut f.ide, &log, DEFINE);
        assert_eq!(f.names(), ["b.rs"]);
        assert_eq!(front(&f.ide), ("b.rs".into(), "name"));
        f.run(BACK);
        assert_eq!(f.names(), ["a.rs"]);
        assert_eq!(f.ide.docs[0].text.focus, 4);
        assert!(f.ide.docs[0].is_preview());
    }
}
