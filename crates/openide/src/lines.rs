//! What the editing commands do to the lines at the caret. Each is one undo step.

use std::ops::Range;
use std::time::Instant;

use rune::{TextEdit, TextHighlight};
use rune_kit::IndentStyle;
use rune_kit::code_editor::auto_indent_enter;

use crate::app::{Effect, Ide};

/// A text and its selection, in bytes. The caret is at `focus`.
#[derive(Clone, Debug, PartialEq)]
pub struct Part<T> {
    pub text: T,
    pub anchor: usize,
    pub focus: usize,
}

type Before<'a> = Part<&'a str>;
type After = Part<String>;

impl Before<'_> {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.focus)..self.anchor.max(self.focus)
    }

    fn start_of(&self, at: usize) -> usize {
        self.text[..at].rfind('\n').map_or(0, |n| n + 1)
    }

    /// Without the line break.
    fn end_of(&self, at: usize) -> usize {
        self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |n| at + n)
    }

    /// The lines that the selection touches, without the last one's line break. One that it only
    /// reaches the start of is not among them.
    fn lines(&self) -> Range<usize> {
        let Range { start, end } = self.range();
        let before_break = end > start && self.text[..end].ends_with('\n');
        let end = end - usize::from(before_break);
        self.start_of(start)..self.end_of(end)
    }

    /// Those lines one by one, and where each starts.
    fn each(&self) -> Vec<(usize, &str)> {
        let mut at = self.lines().start;
        let lines = self.text[self.lines()].split('\n');
        let with_start = lines.map(|line| {
            let start = at;
            at += line.len() + 1;
            (start, line)
        });
        with_start.collect()
    }

    /// The same selection, moved.
    fn shifted(&self, text: String, by: isize) -> After {
        let to = |at: usize| at.saturating_add_signed(by).min(text.len());
        let (anchor, focus) = (to(self.anchor), to(self.focus));
        Part {
            text,
            anchor,
            focus,
        }
    }
}

struct Change {
    at: Range<usize>,
    new: String,
    /// A caret right where this goes in comes after it.
    pushes: bool,
}

/// Makes the changes, which are in order. The selection stays at what it was at.
fn change(e: &Before, changes: &[Change]) -> After {
    let mut text = String::with_capacity(e.text.len());
    let mut done = 0;
    for c in changes {
        text += &e.text[done..c.at.start];
        text += &c.new;
        done = c.at.end;
    }
    text += &e.text[done..];
    let place = |at: usize| {
        // The start of a selection stays before what goes in there.
        let start = !e.range().is_empty() && at == e.range().start;
        let (mut added, mut removed) = (0, 0);
        for c in changes {
            let whole = c.at.end < at || c.at.end == at && (c.at.start < at || c.pushes && !start);
            if whole {
                added += c.new.len();
                removed += c.at.len();
            } else if c.at.start < at {
                removed += at - c.at.start;
            }
        }
        at + added - removed
    };
    Part {
        anchor: place(e.anchor),
        focus: place(e.focus),
        text,
    }
}

/// How comments are written in a language that the highlighter knows by this name: to the end of
/// the line, and between two marks.
fn comments(language: &str) -> (Option<&'static str>, Option<(&'static str, &'static str)>) {
    const C: Option<(&str, &str)> = Some(("/*", "*/"));
    match language {
        "rust" | "c" | "cpp" | "csharp" | "java" | "javascript" | "typescript" | "jsx" | "tsx"
        | "json" | "jsonc" | "json5" | "go" | "swift" | "kotlin" | "scala" | "dart" | "php"
        | "scss" | "sass" | "less" | "groovy" | "protobuf" | "glsl" | "hlsl" | "wgsl"
        | "solidity" | "objective-c" | "objective-cpp" | "haxe" | "jsonnet" | "verilog"
        | "stylus" | "typst" => (Some("//"), C),
        "zig" | "odin" | "prisma" | "gleam" => (Some("//"), None),
        "fsharp" => (Some("//"), Some(("(*", "*)"))),
        "css" => (None, C),
        "python" | "ruby" | "shellscript" | "bash" | "zsh" | "fish" | "toml" | "yaml" | "make"
        | "makefile" | "dockerfile" | "docker" | "perl" | "r" | "elixir" | "nim" | "cmake"
        | "nix" | "graphql" | "coffee" | "awk" | "gdscript" | "tcl" | "nushell" | "just" => {
            (Some("#"), None)
        }
        "julia" => (Some("#"), Some(("#=", "=#"))),
        "hcl" | "terraform" | "tf" | "tfvars" => (Some("#"), C),
        "powershell" => (Some("#"), Some(("<#", "#>"))),
        "sql" => (Some("--"), C),
        "lua" | "luau" => (Some("--"), Some(("--[[", "]]"))),
        "haskell" | "elm" => (Some("--"), Some(("{-", "-}"))),
        "ada" | "vhdl" => (Some("--"), None),
        "ini" | "asm" | "clojure" | "lisp" | "common-lisp" | "emacs-lisp" | "scheme" => {
            (Some(";"), None)
        }
        "erlang" | "latex" | "tex" | "matlab" => (Some("%"), None),
        "html" | "xml" | "svg" | "markdown" | "vue" | "svelte" => (None, Some(("<!--", "-->"))),
        "ocaml" => (None, Some(("(*", "*)"))),
        _ => (None, None),
    }
}

/// Comments the lines, or takes that back if each of them is a comment. Blank ones count only if
/// there are no others.
fn comment_lines(e: &Before, open: &str, close: Option<&str>) -> After {
    // Other spaces are text: they have several bytes, and a column must not end inside one.
    const SPACE: [char; 2] = [' ', '\t'];
    let mut lines = e.each();
    let blank = |line: &str| line.trim_matches(SPACE).is_empty();
    let all_blank = lines.iter().all(|(_, line)| blank(line));
    lines.retain(|(_, line)| all_blank || !blank(line));
    let inside = |line: &str| {
        let line = line.trim_matches(SPACE).strip_prefix(open)?;
        line.strip_suffix(close.unwrap_or("")).map(str::len)
    };
    let indent = |line: &str| line.len() - line.trim_start_matches(SPACE).len();
    let mut changes = Vec::new();
    if lines.iter().all(|(_, line)| inside(line).is_some()) {
        for (at, line) in lines {
            let from = at + indent(line) + open.len();
            let to = from + inside(line).unwrap_or(0);
            let text = &e.text[from..to];
            let space = usize::from(text.starts_with(' '));
            let mut remove = |at: Range<usize>| {
                changes.push(Change {
                    at,
                    new: String::new(),
                    pushes: false,
                })
            };
            remove(from - open.len()..from + space);
            if let Some(close) = close {
                let space = usize::from(text[space..].ends_with(' '));
                remove(to - space..to + close.len());
            }
        }
    } else {
        let column = lines.iter().map(|(_, l)| indent(l)).min().unwrap_or(0);
        for (at, line) in lines {
            changes.push(Change {
                at: at + column..at + column,
                new: format!("{open} "),
                pushes: true,
            });
            if let Some(close) = close {
                let end = at + line.trim_end_matches(SPACE).len().max(column);
                changes.push(Change {
                    at: end..end,
                    new: format!(" {close}"),
                    pushes: false,
                });
            }
        }
    }
    change(e, &changes)
}

/// Puts the selection between the marks of a comment, or takes away those around it.
fn comment_block(e: &Before, (open, close): (&str, &str)) -> After {
    let Range { start, end } = e.range();
    // The one that begins last before the selection, or with it.
    let near = e.text.floor_char_boundary(start + open.len());
    let around = e.text[..near].rfind(open).and_then(|at| {
        let inner = at + open.len();
        let len = e.text[inner..].find(close)?;
        let last = inner + len + close.len();
        (at <= start && start < last && end <= last).then_some(inner..inner + len)
    });
    let fresh = around.is_none();
    let changes = match around {
        Some(inner) => {
            let text = &e.text[inner.clone()];
            let first = usize::from(text.starts_with(' '));
            let last = usize::from(text[first..].ends_with(' '));
            let gone = [
                inner.start - open.len()..inner.start + first,
                inner.end - last..inner.end + close.len(),
            ];
            gone.map(|at| Change {
                at,
                new: String::new(),
                pushes: false,
            })
        }
        None => [
            Change {
                at: start..start,
                new: format!("{open} "),
                pushes: true,
            },
            Change {
                at: end..end,
                new: format!(" {close}"),
                pushes: false,
            },
        ],
    };
    let mut after = change(e, &changes);
    if fresh && start < end {
        // What was selected stays so, without the mark.
        let by = open.len() + 1;
        match e.anchor < e.focus {
            true => after.anchor += by,
            false => after.focus += by,
        }
    }
    after
}

/// `None` at the end of the text.
pub fn move_lines(e: &Before, down: bool) -> Option<After> {
    let Range { start, end } = e.lines();
    let (text, block) = (e.text, &e.text[start..end]);
    if down {
        let from = (end < text.len()).then_some(end + 1)?;
        let to = e.end_of(from);
        let next = &text[from..to];
        let new = [&text[..start], next, "\n", block, &text[to..]].concat();
        Some(e.shifted(new, next.len() as isize + 1))
    } else {
        let last = start.checked_sub(1)?;
        let from = e.start_of(last);
        let above = &text[from..last];
        let new = [&text[..from], block, "\n", above, &text[end..]].concat();
        Some(e.shifted(new, -(above.len() as isize) - 1))
    }
}

/// The selection goes to the copy that is on that side.
pub fn copy_lines(e: &Before, down: bool) -> After {
    let Range { start, end } = e.lines();
    let block = &e.text[start..end];
    let new = [&e.text[..end], "\n", block, &e.text[end..]].concat();
    e.shifted(new, if down { block.len() as isize + 1 } else { 0 })
}

/// The caret keeps its column.
pub fn delete_lines(e: &Before) -> After {
    let Range { start, end } = e.lines();
    let column = e.text[e.start_of(e.focus)..e.focus].chars().count();
    // With the break after them, or before them at the end of the text.
    let gone = match end < e.text.len() {
        true => start..end + 1,
        false => start.saturating_sub(1)..end,
    };
    let text = [&e.text[..gone.start], &e.text[gone.end..]].concat();
    let new = Part {
        text: text.as_str(),
        anchor: 0,
        focus: 0,
    };
    let line = new.start_of(gone.start);
    let line = line..new.end_of(line);
    let within = text[line.clone()].char_indices().nth(column);
    let at = within.map_or(line.end, |(at, _)| line.start + at);
    Part {
        text,
        anchor: at,
        focus: at,
    }
}

/// With the indent of the caret's line.
pub fn insert_above(e: &Before) -> After {
    let start = e.start_of(e.focus);
    let line = &e.text[start..e.end_of(start)];
    let indent = &line[..line.len() - line.trim_start().len()];
    let at = start + indent.len();
    Part {
        text: [&e.text[..start], indent, "\n", &e.text[start..]].concat(),
        anchor: at,
        focus: at,
    }
}

/// With the indent that Enter gives at the end of the caret's line.
fn insert_below(e: &Before, style: IndentStyle) -> After {
    let mut edit = TextEdit::new(e.text);
    edit.set_caret(e.end_of(e.focus));
    auto_indent_enter(&mut edit, style);
    Part {
        anchor: edit.focus,
        focus: edit.focus,
        text: std::mem::take(&mut edit.text),
    }
}

/// To the next, or back to the last, column that is a multiple of `size`.
fn indent(e: &Before, more: bool, size: usize, spaces: bool) -> After {
    let lines = e.each();
    let one = lines.len() == 1;
    let step = |(at, line): (usize, &str)| {
        let blank = line.trim_start_matches([' ', '\t']).len();
        let column = line[..line.len() - blank].chars().fold(0, |n, c| match c {
            '\t' => (n / size + 1) * size,
            _ => n + 1,
        });
        if more {
            let new = match spaces {
                true => " ".repeat(size - column % size),
                false => "\t".to_owned(),
            };
            return (one || !line.is_empty()).then_some((at..at, new));
        }
        let last = (column.max(1) - 1) % size + 1;
        let gone = match line.starts_with('\t') {
            true => 1,
            false => line.bytes().take(last).take_while(|b| *b == b' ').count(),
        };
        Some((at..at + gone, String::new()))
    };
    let changes = lines.into_iter().filter_map(step).map(|(at, new)| Change {
        at,
        new,
        pushes: true,
    });
    change(e, &changes.collect::<Vec<_>>())
}

/// Whole lines with their breaks, one more each time.
pub fn select_lines(e: &Before) -> After {
    let Range { start, end } = e.range();
    Part {
        text: e.text.to_owned(),
        anchor: e.start_of(start),
        focus: (e.end_of(end) + 1).min(e.text.len()),
    }
}

const PAIRS: [(u8, u8); 3] = [(b'(', b')'), (b'[', b']'), (b'{', b'}')];

/// The other bracket of the one at byte `at`, if there is one and it has another.
// shortcut: one in a string or a comment counts as well; ask the highlighter if that is missed.
fn partner(text: &str, at: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let this = *bytes.get(at)?;
    let &(open, close) = PAIRS.iter().find(|(a, b)| this == *a || this == *b)?;
    let mut depth = 0;
    let mut closes = |(_, b): &(usize, &u8)| {
        depth += i32::from(**b == open) - i32::from(**b == close);
        depth == 0
    };
    match this == open {
        true => (bytes.iter().enumerate().skip(at))
            .find(&mut closes)
            .map(|(i, _)| i),
        false => (bytes[..=at].iter().enumerate().rev())
            .find(&mut closes)
            .map(|(i, _)| i),
    }
}

/// To the other one of the pair at the caret, else to the end of the pair around it, else to the
/// next bracket.
pub fn go_to_bracket(e: &Before) -> Option<After> {
    let at = e.focus;
    let beside = [Some(at), at.checked_sub(1)].into_iter().flatten();
    let to = match beside.filter_map(|at| partner(e.text, at)).next() {
        Some(to) => to,
        None => {
            let mut brackets = e.text[at..].match_indices(['(', ')', '[', ']', '{', '}']);
            let next = brackets.clone().next().map(|(n, _)| n);
            let mut depth = 0;
            let around = brackets.find(|(_, b)| {
                depth += if matches!(*b, "(" | "[" | "{") { 1 } else { -1 };
                depth < 0
            });
            at + around.map(|(n, _)| n).or(next)?
        }
    };
    Some(Part {
        text: e.text.to_owned(),
        anchor: to,
        focus: to,
    })
}

/// What `Effect::ShowCaret` scrolls to.
pub const CARET: &str = "editor/caret";

pub fn caret_mark(edit: &TextEdit) -> TextHighlight {
    TextHighlight::caret(edit.focus, rune::Color::TRANSPARENT).key(CARET)
}

impl Ide {
    /// Changes the document in front, or only its selection. The change is one undo step.
    // shortcut: only the first of several carets, which a click with Alt makes; go through
    // `TextEdit::carets` when the app is to work with several.
    pub fn edit_text(&mut self, change: impl FnOnce(&Before) -> Option<After>) {
        if let Some(i) = self.active {
            self.edit_doc(i, change);
        }
    }

    /// The same for document `i`, which may be in front in the other group.
    pub fn edit_doc(&mut self, i: usize, change: impl FnOnce(&Before) -> Option<After>) {
        let Some(doc) = self.docs.get_mut(i) else {
            return;
        };
        // Follow mode's diff covers the text: it goes first, and the user sees what a command is about.
        if self.following.covers(&doc.path) {
            return self.following.leave();
        }
        let (anchor, focus) = (doc.text.anchor, doc.text.focus);
        let Some(new) = change(&Part {
            text: &doc.text.text,
            anchor,
            focus,
        }) else {
            return;
        };
        if new.text != doc.text.text {
            doc.text.replace_text_recorded(new.text);
            doc.edited = Some(Instant::now());
        }
        doc.text.set_selection(new.anchor, new.focus);
        if self.active == Some(i) {
            self.reveal = true;
            self.effects.push(Effect::ShowCaret);
        }
    }

    fn comments(&self) -> (Option<&'static str>, Option<(&'static str, &'static str)>) {
        self.active_doc()
            .map_or((None, None), |d| comments(d.language()))
    }

    pub fn comment_lines(&mut self) {
        let (open, close) = match self.comments() {
            (Some(open), _) => (open, None),
            (None, Some((open, close))) => (open, Some(close)),
            (None, None) => return self.no_comments(),
        };
        self.edit_text(|e| Some(comment_lines(e, open, close)));
    }

    pub fn comment_block(&mut self) {
        match self.comments().1 {
            Some(marks) => self.edit_text(|e| Some(comment_block(e, marks))),
            None => self.no_comments(),
        }
    }

    fn no_comments(&mut self) {
        if self.active.is_some() {
            let said = "OpenIDE does not know such comments for this kind of file.";
            self.notice = Some(said.into());
        }
    }

    pub fn insert_line_below(&mut self) {
        let style = match self.cfg.editor.insert_spaces {
            true => IndentStyle::Spaces(self.cfg.editor.tab_size),
            false => IndentStyle::Tabs,
        };
        self.edit_text(|e| Some(insert_below(e, style)));
    }

    pub fn indent_lines(&mut self, more: bool) {
        let (size, spaces) = (self.cfg.editor.tab_size, self.cfg.editor.insert_spaces);
        self.edit_text(|e| Some(indent(e, more, size, spaces)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{edits, is_field};
    use crate::testing::Fixture;

    const COMMENT: &str = "editor.action.commentLine";
    const BLOCK: &str = "editor.action.blockComment";

    /// The caret is at `|`, and the other end of a selection at `^`.
    fn read(marked: &str) -> After {
        let text = marked.replace(['|', '^'], "");
        let at = |mark, other| {
            let at = marked.find(mark)?;
            Some(at - marked[..at].matches(other).count())
        };
        let focus = at('|', '^').unwrap();
        Part {
            text,
            anchor: at('^', '|').unwrap_or(focus),
            focus,
        }
    }

    fn written(edit: &TextEdit) -> String {
        let (mut text, a, f) = (edit.text.clone(), edit.anchor, edit.focus);
        text.insert(a.max(f), if f >= a { '|' } else { '^' });
        if a != f {
            text.insert(a.min(f), if f >= a { '^' } else { '|' });
        }
        text
    }

    fn open(file: &str, marked: &str) -> Fixture {
        let mut f = Fixture::new(&[file]);
        f.open(file);
        let part = read(marked);
        let edit = &mut f.ide.docs[0].text;
        *edit = TextEdit::new(part.text);
        edit.set_selection(part.anchor, part.focus);
        f
    }

    /// Runs the command, and sees that one undo takes it back with the selection.
    #[track_caller]
    fn check(file: &str, id: &str, before: &str, after: &str) {
        let mut f = open(file, before);
        f.run(id);
        let doc = &mut f.ide.docs[0];
        assert_eq!(written(&doc.text), after, "{before:?}");
        assert_eq!(f.ide.notice, None);
        if doc.text.text != read(before).text {
            assert!(doc.edited.is_some(), "auto save does not see it");
            assert_eq!(doc.text.history_len(), (1, 0));
            doc.text.undo();
            assert_eq!(written(&doc.text), before);
            doc.text.redo();
            assert_eq!(doc.text.text, read(after).text);
        } else {
            assert!(!doc.text.has_history() && doc.edited.is_none());
        }
    }

    #[test]
    fn line_comments_come_and_go() {
        for (file, before, after) in [
            ("a.rs", "a\n  b|c\nd", "a\n  // b|c\nd"),
            ("a.rs", "a\n  // b|c\nd", "a\n  b|c\nd"),
            ("a.rs", "//b|c", "b|c"),
            // The caret in what goes.
            ("a.rs", "  /|/ b", "  |b"),
            // At the smallest indent, without the blank line, and not the line below.
            ("a.rs", "    ^a\n\n  b\n|  c", "  //   ^a\n\n  // b\n|  c"),
            ("a.rs", "^// a\nb|", "^// // a\n// b|"),
            ("a.rs", "^// a\n\n//b|\n", "^a\n\nb|\n"),
            // Backwards, over characters of several bytes, and without a last line break.
            ("a.rs", "x\n|ไทย\n\u{1f600}^", "x\n|// ไทย\n// \u{1f600}^"),
            ("a.rs", "|", "// |"),
            // A space that is not one of the indent.
            ("a.rs", "^ a\n\u{a0}b|", "^//  a\n// \u{a0}b|"),
            ("a.rs", "^\ta\n\u{3000}b|", "^// \ta\n// \u{3000}b|"),
            ("a.rs", "^ // a\n// \u{a0}b\u{a0}|", "^ a\n\u{a0}b\u{a0}|"),
            ("a.rs", "\u{a0}// b|", "// \u{a0}// b|"),
            ("a.html", "a\u{3000}|", "<!-- a\u{3000}| -->"),
            ("a.html", "<!-- a -->\u{a0}|", "<!-- <!-- a -->\u{a0}| -->"),
            ("a.rs", "a\n|\nb", "a\n// |\nb"),
            ("a.py", "\tx|", "\t# x|"),
            ("a.sql", "x|", "-- x|"),
            ("a.lua", "x|", "-- x|"),
            ("a.yaml", "x|: 1", "# x|: 1"),
            ("a.toml", "x| = 1", "# x| = 1"),
            ("a.json", "|1", "// |1"),
            ("a.ts", "|1", "// |1"),
            ("a.tsx", "|1", "// |1"),
            ("a.js", "|1", "// |1"),
            ("a.c", "|1", "// |1"),
            ("a.cpp", "|1", "// |1"),
            ("a.cs", "|1", "// |1"),
            ("a.go", "|1", "// |1"),
            ("a.sh", "|1", "# |1"),
            ("a.ps1", "|1", "# |1"),
            ("a.rb", "|1", "# |1"),
            ("a.clj", "|1", "; |1"),
            ("a.erl", "|1", "% |1"),
            // Two marks on the line.
            ("a.html", "  <p>|  ", "  <!-- <p>| -->  "),
            ("a.html", "  <!-- <p>| -->", "  <p>|"),
            ("a.xml", "|", "<!-- | -->"),
            ("a.md", "^a\nb|", "^<!-- a -->\n<!-- b| -->"),
            ("a.css", "a {}|", "/* a {}| */"),
            ("a.css", "/**/|", "|"),
        ] {
            check(file, COMMENT, before, after);
        }
    }

    #[test]
    fn a_language_without_comments_says_so() {
        for id in [COMMENT, BLOCK] {
            let mut f = open("a.txt", "a|");
            f.run(id);
            assert_eq!(written(&f.ide.docs[0].text), "a|");
            assert!(f.ide.docs[0].edited.is_none());
            assert!(f.ide.notice.as_ref().unwrap().contains("comments"));
        }
        // Without a document there is nothing to say.
        let mut f = Fixture::new(&[]);
        f.run(COMMENT);
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn block_comments_come_and_go() {
        for (file, before, after) in [
            ("a.rs", "a ^b\nc| d", "a /* ^b\nc| */ d"),
            ("a.rs", "a /* ^b\nc| */ d", "a ^b\nc| d"),
            ("a.rs", "a |b\nc^ d", "a /* |b\nc^ */ d"),
            ("a.rs", "a ^/* b */| c", "a ^b| c"),
            ("a.rs", "x|", "x/* | */"),
            ("a.rs", "x/* | */", "x|"),
            // Beside one, and not in it.
            ("a.rs", "/* a */ b|", "/* a */ b/* | */"),
            ("a.rs", "/* a */|", "/* a *//* | */"),
            ("a.html", "^ไ|", "<!-- ^ไ| -->"),
        ] {
            check(file, BLOCK, before, after);
        }
    }

    #[test]
    fn lines_move() {
        const UP: &str = "editor.action.moveLinesUpAction";
        const DOWN: &str = "editor.action.moveLinesDownAction";
        for (id, before, after) in [
            (UP, "a\nb|c\nd", "b|c\na\nd"),
            (UP, "a|\nb", "a|\nb"),
            // The last line has no break, and gets one.
            (UP, "ไ\n\u{1f600}|", "\u{1f600}|\nไ"),
            (UP, "a\n^b\nc|\nd\n", "^b\nc|\na\nd\n"),
            // Only what is selected, not the line that the selection ends before.
            (UP, "a\n^b\n|c", "^b\n|a\nc"),
            (DOWN, "a|\nไ", "ไ\na|"),
            (DOWN, "a\nb|", "a\nb|"),
            (DOWN, "|a\nb^\nc\nd", "c\n|a\nb^\nd"),
            (DOWN, "^a\n|b", "b\n^a|"),
            (UP, "\u{a0}a\nไ|b", "ไ|b\n\u{a0}a"),
            (DOWN, "\u{a0}|a\nไb", "ไb\n\u{a0}|a"),
        ] {
            check("a.txt", id, before, after);
        }
    }

    #[test]
    fn lines_are_copied() {
        const UP: &str = "editor.action.copyLinesUpAction";
        const DOWN: &str = "editor.action.copyLinesDownAction";
        for (id, before, after) in [
            (UP, "a\nไ|b", "a\nไ|b\nไb"),
            (DOWN, "a\nไ|b", "a\nไb\nไ|b"),
            (UP, "^a\nb|\n", "^a\nb|\na\nb\n"),
            (DOWN, "^a\n|b", "a\n^a\n|b"),
            (DOWN, "|", "\n|"),
            (DOWN, "\u{a0}|a", "\u{a0}a\n\u{a0}|a"),
        ] {
            check("a.txt", id, before, after);
        }
    }

    #[test]
    fn lines_are_deleted() {
        for (before, after) in [
            ("a\nbc|d\nefgh\n", "a\nef|gh\n"),
            ("a\nไไ|\nb", "a\nb|"),
            // The last one goes with the break before it.
            ("abc\nde|", "ab|c"),
            ("a|", "|"),
            ("|", "|"),
            ("^a\nb\n|c", "|c"),
            ("x\n|a\nb^", "|x"),
            ("ab|\n\u{a0}ไ", "\u{a0}ไ|"),
            ("\u{a0}ไ|\nab", "ab|"),
        ] {
            check("a.txt", "editor.action.deleteLines", before, after);
        }
    }

    #[test]
    fn lines_are_inserted() {
        const BELOW: &str = "editor.action.insertLineAfter";
        const ABOVE: &str = "editor.action.insertLineBefore";
        for (id, before, after) in [
            (BELOW, "  a|b\nc", "  ab\n  |\nc"),
            (BELOW, "ไ|", "ไ\n|"),
            // As Enter does.
            (BELOW, "f |{\n}", "f {\n    |\n}"),
            (ABOVE, "x\n  a|b\nc", "x\n  |\n  ab\nc"),
            (ABOVE, "|", "|\n"),
            (ABOVE, "\u{a0}a|", "\u{a0}|\n\u{a0}a"),
            (ABOVE, "ไa|", "|\nไa"),
            (BELOW, "\u{a0}a|b", "\u{a0}ab\n|"),
        ] {
            check("a.txt", id, before, after);
        }
    }

    #[test]
    fn lines_are_indented() {
        const MORE: &str = "editor.action.indentLines";
        const LESS: &str = "editor.action.outdentLines";
        for (id, before, after) in [
            (MORE, "a|b", "    a|b"),
            // To the next stop.
            (MORE, "  a|", "    a|"),
            (MORE, "^a\n\nb|\nc", "^    a\n\n    b|\nc"),
            (MORE, "|", "    |"),
            (LESS, "      ไ|", "    ไ|"),
            (LESS, "    ^a\n  b\n\tc|", "^a\nb\nc|"),
            (LESS, "a|", "a|"),
            (MORE, "^\u{a0}a\nไ|", "^    \u{a0}a\n    ไ|"),
            (LESS, " \u{a0}a|", "\u{a0}a|"),
            (LESS, "^\u{3000}a\n ไ|", "^\u{3000}a\nไ|"),
        ] {
            check("a.txt", id, before, after);
        }
        let mut f = open("a.txt", "a|");
        f.ide.cfg.editor.insert_spaces = false;
        f.run(MORE);
        assert_eq!(written(&f.ide.docs[0].text), "\ta|");
        f.ide.cfg.editor.insert_spaces = true;
        f.ide.cfg.editor.tab_size = 2;
        f.run(LESS);
        f.run(MORE);
        assert_eq!(written(&f.ide.docs[0].text), "  a|");
    }

    #[test]
    fn a_line_is_selected_and_then_the_next() {
        let mut f = open("a.txt", "a\nไ|b\nc\nd");
        for after in ["a\n^ไb\n|c\nd", "a\n^ไb\nc\n|d", "a\n^ไb\nc\nd|"] {
            f.run("expandLineSelection");
            assert_eq!(written(&f.ide.docs[0].text), after);
        }
        assert!(f.ide.docs[0].edited.is_none());
        check(
            "a.txt",
            "expandLineSelection",
            "\u{a0}|a\nไ",
            "^\u{a0}a\n|ไ",
        );
    }

    #[test]
    fn the_caret_goes_to_the_other_bracket() {
        for (before, after) in [
            ("f|(a[1], (ไ))", "f(a[1], (ไ)|)"),
            ("f(|a[1])", "f(a[1]|)"),
            ("f(a[1])|", "f|(a[1])"),
            // In a pair, and before one.
            ("{ a| (b) }", "{ a (b) |}"),
            ("a| (b)", "a |(b)"),
            ("a|", "a|"),
            ("(|", "(|"),
        ] {
            check("a.txt", "editor.action.jumpToBracket", before, after);
        }
    }

    /// While a change of Source Control or of an agent covers the document, a command only takes
    /// that away.
    #[test]
    fn nothing_is_edited_out_of_sight() {
        let mut f = open("a.rs", "a|\nb");
        let all = f.ide.commands.all().iter().map(|c| c.id);
        let ids: Vec<_> = all.filter(|id| edits(id) || is_field(id)).collect();
        assert_eq!(ids.len(), 21);
        let path = f.ide.docs[0].path.clone();
        f.ide.effects.clear();
        for id in ids {
            f.ide.following.cover(&path);
            f.run(id);
            assert!(!f.ide.following.covers(&path), "{id}");
            assert_eq!(f.ide.effects, [], "{id}");
            assert_eq!(written(&f.ide.docs[0].text), "a|\nb");
            f.ide.scm.shown = Some(crate::scm::Shown {
                path: "a.rs".into(),
                staged: false,
                note: None,
            });
            f.run(id);
            assert!(f.ide.scm.shown.is_none(), "{id}");
            assert_eq!(written(&f.ide.docs[0].text), "a|\nb");
            f.ide.effects.clear();
        }
    }

    /// The editor scrolls to a caret that a command moved out of sight.
    #[test]
    fn the_editor_follows_the_caret() {
        let mut f = open("a.txt", "|");
        let text = "line\n".repeat(300);
        f.ide.docs[0].text = TextEdit::new(text);
        f.ide.docs[0].text.set_caret(0);
        let mut rt = crate::testing::window(f.ide);
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.3);
        assert!(rt.input_caret("input").is_some());
        for _ in 0..100 {
            let id = "editor.action.moveLinesDownAction";
            rt.update(|s, tx| crate::app::run_command(s, id, tx));
            rt.frame(0.05);
        }
        rt.frame(2.0);
        let [_, y, ..] = rt.input_caret("input").unwrap();
        assert!((90.0..740.0).contains(&y), "{y}");
    }
}
