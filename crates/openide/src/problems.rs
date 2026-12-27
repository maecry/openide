//! What the language servers found in the files: the list in the bottom panel, the lines below the
//! text, and going from one to the next.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};

use rune::{Color, El, Icon, TextDecoration, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Tree, TreeItem, TreeModel, file_icon};
use rune_theme_opencode::icons;
use serde_json::Value;

use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, Ide, Panel, run_command};
use crate::bulk::count;
use crate::doc::Doc;
use crate::explorer::id_of;
use crate::lsp::transport::{fit, short};
use crate::lsp::uri::path_of;
use crate::save::same_file;
use crate::text_pos::{Lines, Spot, Unit};

pub const SHOW: &str = "workbench.actions.view.problems";
/// The elements that have the keyboard while the list shows, with problems and without.
pub const TREE: &str = "problems/tree";
pub const NONE: &str = "problems/none";

/// Of one file, of all, and the files that have any.
const MAX_IN_FILE: usize = 1000;
const MAX_ALL: usize = 10_000;
const MAX_FILES: usize = 2000;
/// Of a file's list, in which the errors are looked for first.
const MAX_SEEN: usize = 5000;
/// Of a message, in bytes, and of the name of a file.
const MAX_MESSAGE: usize = 2000;
const MAX_URI: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

/// Its places are in the text that the server had, in UTF-16. They may lie outside the text.
#[derive(Clone, Debug, PartialEq)]
pub struct Problem {
    pub start: Spot,
    /// Not before `start`.
    pub end: Spot,
    pub severity: Severity,
    /// Fit to be shown, with its lines.
    pub message: String,
    /// Fit to be shown, often empty.
    pub source: String,
}

/// A row of the list. Hints get none, as in VS Code.
pub enum Row {
    File {
        shown: String,
        count: usize,
    },
    /// By its place in `Problems::files`.
    Problem {
        path: PathBuf,
        n: usize,
        severity: Severity,
        text: String,
        place: String,
    },
}

pub struct Problems {
    /// Of files in the open folder. No list is empty, and the errors come first.
    pub files: BTreeMap<PathBuf, Vec<Problem>>,
    /// Which server each file's list is from.
    // shortcut: the last server to find something in a file has it for itself; keep a list for each
    // server once two of them look at the same files.
    servers: HashMap<PathBuf, String>,
    /// A file's row has the path from the folder as its id, its problems `<path>#<n>`.
    pub tree: TreeModel<Row>,
}

fn new_tree() -> TreeModel<Row> {
    TreeModel::new().key(TREE)
}

impl Default for Problems {
    fn default() -> Problems {
        Problems {
            files: BTreeMap::new(),
            servers: HashMap::new(),
            tree: new_tree(),
        }
    }
}

impl Problems {
    pub fn count(&self, s: Severity) -> usize {
        let all = self.files.values().flatten();
        all.filter(|p| p.severity == s).count()
    }

    /// How many the list has.
    pub fn listed(&self) -> usize {
        self.files.values().map(Vec::len).sum::<usize>() - self.count(Severity::Hint)
    }

    fn in_file(&self, path: &Path) -> &[Problem] {
        self.files.get(path).map_or(&[], Vec::as_slice)
    }

    /// The problems at a byte of the text.
    #[allow(dead_code)] // Task 20 uses it
    pub fn at(&self, path: &Path, text: &str, offset: usize) -> Vec<&Problem> {
        let all = self.in_file(path);
        let all = all.iter().zip(ranges(all, text));
        all.filter(|(_, r)| widened(text, r.clone()).contains(&offset))
            .map(|(p, _)| p)
            .collect()
    }

    /// Takes a file's list in place of the one before. An empty one takes away only what the same
    /// server found. True if something changed.
    fn set(&mut self, server: String, path: PathBuf, list: &Value) -> bool {
        // It may be here in other letters.
        let len = path.as_os_str().len();
        let same = |p: &&PathBuf| p.as_os_str().len() == len && same_file(p, &path);
        let old = match self.files.contains_key(&path) {
            true => Some(path.clone()),
            false => self.files.keys().find(same).cloned(),
        };
        if list.as_array().is_none_or(Vec::is_empty)
            && old.as_ref().is_none_or(|p| self.servers[p] != server)
        {
            return false;
        }
        if let Some(old) = &old {
            self.files.remove(old);
            self.servers.remove(old);
        }
        let room = match self.files.len() {
            MAX_FILES.. => 0,
            _ => MAX_ALL - self.files.values().map(Vec::len).sum::<usize>(),
        };
        let found = read(list, room.min(MAX_IN_FILE));
        let some = !found.is_empty();
        if some {
            self.servers.insert(path.clone(), server);
            self.files.insert(path, found);
        }
        old.is_some() || some
    }

    /// `root` is the folder of all the files.
    fn make_rows(&mut self, root: &Path) {
        let old = std::mem::replace(&mut self.tree, new_tree());
        for (path, all) in &self.files {
            // The hints are the last.
            let count = all.partition_point(|p| p.severity < Severity::Hint);
            if count == 0 {
                continue;
            }
            let id = id_of(path.strip_prefix(root).unwrap_or(path));
            let shown = visible(&id);
            self.tree
                .insert_branch(None, id.clone(), Row::File { shown, count });
            for (n, p) in all[..count].iter().enumerate() {
                let at = format!("[Ln {}, Col {}]", p.start.line + 1, p.start.col + 1);
                let row = Row::Problem {
                    path: path.clone(),
                    n,
                    severity: p.severity,
                    text: p.message.lines().next().unwrap_or_default().to_owned(),
                    place: format!("{} {at}", p.source).trim_start().to_owned(),
                };
                self.tree.insert(Some(&id), format!("{id}#{n}"), row);
            }
            let open = old.is_expanded(&id) || !old.contains(&id);
            self.tree.set_expanded(&id, open);
        }
        if let Some(id) = old.selected().find(|id| self.tree.contains(id)) {
            self.tree.select(id);
        }
    }
}

/// The first `max` problems of a server's list, errors first. What is not as the protocol has it is
/// left out.
fn read(list: &Value, max: usize) -> Vec<Problem> {
    let spot = |at: &Value| {
        let number = |v: &Value| Some(v.as_u64()?.min(u32::MAX.into()) as usize);
        Some(Spot {
            line: number(&at["line"])?,
            col: number(&at["character"])?,
        })
    };
    let all = list.as_array().into_iter().flatten().take(MAX_SEEN);
    let mut all: Vec<_> = all
        .filter_map(|found| {
            let start = spot(&found["range"]["start"])?;
            let end = spot(&found["range"]["end"])?.max(start);
            let severity = match found["severity"].as_u64() {
                Some(2) => Severity::Warning,
                Some(3) => Severity::Info,
                Some(4) => Severity::Hint,
                _ => Severity::Error,
            };
            let source = found["source"].as_str().unwrap_or_default();
            Some((severity, start, end, found["message"].as_str()?, source))
        })
        .collect();
    all.sort_by_key(|&(severity, start, end, ..)| (severity, start, end));
    all.truncate(max);
    let clean = |(severity, start, end, message, source)| Problem {
        start,
        end,
        severity,
        message: fit(message, MAX_MESSAGE),
        source: short(source),
    };
    all.into_iter().map(clean).collect()
}

/// `path` in the folder's own letters. `None` if it is not below the folder. Looks at no disk: a
/// server may name any path.
fn below(root: &Path, path: &Path) -> Option<PathBuf> {
    let mut parts = path.components();
    for own in root.components() {
        if !same_file(own.as_ref(), parts.next()?.as_ref()) {
            return None;
        }
    }
    let rest = parts.as_path();
    (rest != Path::new("")).then(|| root.join(rest))
}

/// Where the problems are in the text as it is now.
fn ranges(problems: &[Problem], text: &str) -> Vec<Range<usize>> {
    let spots: Vec<_> = problems.iter().flat_map(|p| [p.start, p.end]).collect();
    let at = Lines::new(text).offsets(&spots, Unit::Utf16);
    at.chunks(2).map(|p| p[0]..p[1]).collect()
}

/// An empty range takes the character at it, or the one before at the end of a line.
fn widened(text: &str, at: Range<usize>) -> Range<usize> {
    if !at.is_empty() {
        return at;
    }
    let on_line = |c: &char| *c != '\n';
    let before = text[..at.start].chars().next_back().filter(on_line);
    match text[at.start..].chars().next().filter(on_line) {
        Some(c) => at.start..at.start + c.len_utf8(),
        None => at.start - before.map_or(0, char::len_utf8)..at.start,
    }
}

fn color(severity: Severity, k: &Kit) -> Color {
    match severity {
        Severity::Error => k.c.danger.icon,
        Severity::Warning => k.c.warning.icon,
        Severity::Info => k.c.info.icon,
        Severity::Hint => k.c.icon_muted,
    }
}

fn sign(severity: Severity) -> &'static Icon {
    match severity {
        Severity::Error => &icons::CIRCLE_X,
        Severity::Warning => &icons::WARNING,
        Severity::Info | Severity::Hint => &icons::INFO,
    }
}

/// The lines below the text of a document.
// shortcut: after an edit they may stand a little off until the server answers; move them along with
// the text if that is ever in the way.
pub fn underlines(s: &Ide, doc: &Doc, k: &Kit) -> Vec<TextDecoration> {
    let (all, text) = (s.problems.in_file(&doc.path), &doc.text.text);
    if all.is_empty() {
        return Vec::new();
    }
    let all = all.iter().zip(ranges(all, text));
    // The errors last, over the others.
    let lines = all.rev().filter_map(|(p, at)| {
        // Nothing is there in an empty line.
        let at = Some(widened(text, at)).filter(|at| !at.is_empty())?;
        let line = TextDecoration::underline(at).color(color(p.severity, k));
        Some(match p.severity {
            Severity::Hint => line.dotted(),
            _ => line.wavy(),
        })
    });
    lines.collect()
}

impl Ide {
    /// Takes in what `textDocument/publishDiagnostics` brought, each with the server's name. True if
    /// something changed.
    pub fn take_diagnostics(&mut self, news: Vec<(String, Value)>) -> bool {
        let Some(root) = self.folder.clone() else {
            return false;
        };
        // Only the last for a file counts, so one poll never makes more than `MAX_ALL` of them.
        let mut last = BTreeMap::new();
        for (server, mut params) in news {
            let uri = params["uri"].as_str().filter(|uri| uri.len() <= MAX_URI);
            let path = uri.and_then(|uri| path_of(&uri.parse().ok()?));
            let Some(path) = path.and_then(|path| below(&root, &path)) else {
                continue;
            };
            let mut docs = self.docs.iter().map(|d| &d.path);
            let path = docs.find(|p| same_file(p, &path)).cloned().unwrap_or(path);
            let mut clients = self.lsp.clients.iter().filter(|c| c.name == server);
            let known = clients.find_map(|c| Some(i64::from(c.docs.get(&path)?.version)));
            if params["version"].as_i64().is_some_and(|v| Some(v) < known) {
                continue;
            }
            last.insert((server, path), params["diagnostics"].take());
        }
        let mut hit = false;
        for ((server, path), list) in last {
            hit |= self.problems.set(server, path, &list);
        }
        if hit {
            self.problems.make_rows(&root);
        }
        hit
    }

    /// Drops all that this server found: it runs no longer.
    pub fn forget_problems(&mut self, server: &str) {
        let all = &mut self.problems;
        let before = all.files.len();
        all.servers.retain(|_, s| s != server);
        all.files.retain(|path, _| all.servers.contains_key(path));
        if all.files.len() < before
            && let Some(root) = &self.folder
        {
            all.make_rows(root);
        }
    }

    /// Shows the list in the panel and gives it the keyboard. Starts no terminal.
    pub fn show_problems(&mut self) {
        // The tree would take the name as it loses the keyboard.
        self.drop_typed_name();
        self.panel = Panel::Problems;
        self.panel_open = true;
        self.effects
            .push(Effect::Focus(match self.problems.tree.is_empty() {
                true => NONE,
                false => TREE,
            }));
    }

    /// The same, or closes the panel if the keyboard is in the list already.
    pub fn toggle_problems(&mut self) {
        if self.panel_open && self.panel == Panel::Problems && [TREE, NONE].contains(&self.keyboard)
        {
            self.close_panel();
        } else {
            self.show_problems();
        }
    }

    /// Opens the problem in the row with this id and selects its place. `stay`: the keyboard remains
    /// in the list.
    pub fn open_problem(&mut self, id: &str, stay: bool) {
        let Some(Row::Problem { path, n, .. }) = self.problems.tree.get(id) else {
            return;
        };
        let (path, n) = (path.clone(), *n);
        let Some((start, end)) = (self.problems.in_file(&path).get(n)).map(|p| (p.start, p.end))
        else {
            return;
        };
        if self.open_for_user(&path) {
            self.select_spots(start, end, Unit::Utf16);
        }
        if stay {
            self.unfocus_docs();
            self.effects.retain(|e| *e != Effect::Focus(EDITOR));
        }
    }

    /// Selects the next problem from the caret on, or the one before, and says what it is. Goes
    /// around at the end. In a file without any it goes to the next file that has one.
    pub fn step_problem(&mut self, forward: bool) {
        let front = self.active_doc().map(|d| d.path.clone());
        let mut to = self.active_doc().and_then(|doc| {
            let (a, b) = (doc.text.anchor, doc.text.focus);
            self.problem_from(doc, Some((a.min(b), a.max(b))), forward)
        });
        if to.is_none() {
            let files = self.problems.files.iter();
            let mut files: Vec<_> = files
                .filter(|(_, all)| all[0].severity < Severity::Hint)
                .map(|(path, _)| path)
                .collect();
            if !forward {
                files.reverse();
            }
            let past = |p: &&&PathBuf| match forward {
                true => Some(**p) > front.as_ref(),
                false => Some(**p) < front.as_ref(),
            };
            let next = files.iter().find(past).or(files.first());
            let Some(path) = next.map(|p| (*p).clone()) else {
                return;
            };
            if !self.open_for_user(&path) {
                return;
            }
            to = (self.active_doc()).and_then(|doc| self.problem_from(doc, None, forward));
        }
        let Some((start, end, said)) = to else { return };
        // A change of an agent over the text.
        self.following.leave();
        self.select_spots(start, end, Unit::Utf16);
        self.notice = Some(said);
    }

    /// The next problem of a document after this selection, or the one before. Its place, and all
    /// messages there.
    fn problem_from(
        &self,
        doc: &Doc,
        from: Option<(usize, usize)>,
        forward: bool,
    ) -> Option<(Spot, Spot, String)> {
        let all = self.problems.in_file(&doc.path);
        let ranges = ranges(all, &doc.text.text);
        let at = |i: usize| (ranges[i].start, ranges[i].end);
        let mut order: Vec<_> = (0..all.len())
            .filter(|&i| all[i].severity < Severity::Hint)
            .collect();
        order.sort_by_key(|&i| at(i));
        let to = if forward {
            let next = order
                .iter()
                .find(|&&i| from.is_none_or(|from| at(i) > from));
            next.or(order.first())
        } else {
            let last = |i: &&usize| from.is_none_or(|from| at(**i) < from);
            order.iter().rev().find(last).or(order.last())
        };
        let to = *to?;
        let here = order.iter().filter(|&&i| at(i) == at(to));
        let said: Vec<_> = here.map(|&i| all[i].message.as_str()).collect();
        Some((all[to].start, all[to].end, said.join("\n")))
    }
}

/// For the status bar: how many errors and warnings, also if there are none, as in VS Code.
pub fn status(s: &Ide, k: &Kit) -> El {
    let counts = [Severity::Error, Severity::Warning].map(|kind| (kind, s.problems.count(kind)));
    let [(_, errors), (_, warnings)] = counts;
    let said = format!("{}, {}", count(errors, "error"), count(warnings, "warning"));
    Button::new(said)
        .label_with(move |font, color| {
            let part = |(kind, n): (Severity, usize)| {
                let n = text(n.to_string()).font(font).color(color);
                let sign = icon(sign(kind), 12.0).color(color);
                row().gap(3.0).center_y().child(sign).child(n)
            };
            row().gap(6.0).center_y().children(counts.map(part))
        })
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .help(s.commands.title(SHOW))
        .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, SHOW, tx))
        .build(k)
        .key("status/problems")
        // As for `status/changes`.
        .keyboard_focus_only()
        .preserve_focus_on_press(true)
}

/// The list, for the panel.
pub fn view(s: &Ide, k: &'static Kit) -> El {
    // Rune's own check stops a debug build that opens a dialog over a tree without rows.
    if s.problems.tree.is_empty() {
        let none = "No problems have been detected in the workspace.";
        return col()
            .key(NONE)
            .w_full()
            .grow(1.0)
            .focusable(true)
            .no_focus_ring()
            .label(none)
            .px(12.0)
            .child(text(none).font(k.ty.ui).color(k.c.text_muted));
    }
    Tree::new(
        |s: &Ide| &s.problems.tree,
        |s: &mut Ide| &mut s.problems.tree,
        |row: &Row| match row {
            Row::File { shown, .. } => shown,
            Row::Problem { text, .. } => text,
        },
    )
    .name("Problems")
    .row(|node, _| match node {
        Row::File { shown, count } => {
            let (dir, name) = shown.rsplit_once('/').unwrap_or(("", shown));
            TreeItem::new(format!("{name}  {dir}").trim_end())
                .icon(file_icon(name))
                .badge(count.to_string())
        }
        Row::Problem { severity, .. } => TreeItem::new("")
            .icon(sign(*severity))
            .icon_color(color(*severity, k)),
    })
    // Two colours, which a label cannot have.
    .row_el(move |_: &Ide, node, _, el| match node {
        Row::Problem {
            severity,
            text: message,
            place,
            ..
        } => {
            let part = |t: &str, color| text(t.to_owned()).font(k.ty.ui).color(color);
            let line = row()
                // Leaves nothing to the row's own label, which is empty but grows too.
                .grow(10_000.0)
                .min_w(0.0)
                .gap(8.0)
                .child(part(message, k.c.text_base).shrink().min_w(0.0).truncate())
                .child(part(place, k.c.text_muted));
            el.label(format!("{severity:?}: {message} {place}"))
                .child(line)
        }
        Row::File { .. } => el,
    })
    .scroll_bar(true)
    .open_on_click(true)
    .on_open(|s: &mut Ide, id, tx| {
        // As in the file tree: one click leaves the keyboard here.
        s.open_problem(id, tx.press_clicks() == 1);
        s.run_effects(tx);
    })
    .build(s, k)
    .grow(1.0)
    .min_h(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{on_key, poll};
    use crate::commands::Place;
    use crate::doc::Doc;
    use crate::lsp::client::State;
    use crate::lsp::uri::uri_of;
    use crate::terminal_view::VIEW;
    use crate::testing::{Fixture, click, place, poll_until, window};
    use rune::{Key, KeyEvent, Mods, Runtime};
    use serde_json::json;

    const SERVER: &str = "rust-analyzer";
    const NEXT: &str = "editor.action.marker.next";
    const PREV: &str = "editor.action.marker.prev";
    const TERMINAL: &str = "workbench.action.terminal.toggleTerminal";

    /// A problem from one place to another, `(line, column)`.
    fn found(severity: u8, from: (u64, u64), to: (u64, u64), message: &str) -> Value {
        let at = |(line, character)| json!({"line": line, "character": character});
        json!({"range": {"start": at(from), "end": at(to)}, "severity": severity,
            "message": message, "source": "rustc"})
    }

    fn uri(f: &Fixture, file: &str) -> String {
        let path = f.ide.folder.as_ref().unwrap().join(file);
        uri_of(&path).unwrap().as_str().to_owned()
    }

    fn publish(f: &mut Fixture, file: &str, all: Vec<Value>) -> bool {
        let params = json!({"uri": uri(f, file), "diagnostics": all});
        f.ide.take_diagnostics(vec![(SERVER.into(), params)])
    }

    fn files(f: &Fixture) -> Vec<String> {
        let files = f.ide.problems.files.keys();
        files.map(|p| f.ide.tab_id(p)).collect()
    }

    fn selected(ide: &Ide) -> &str {
        let text = &ide.active_doc().unwrap().text;
        &text.text[text.anchor.min(text.focus)..text.anchor.max(text.focus)]
    }

    fn with_text(f: &mut Fixture, file: &str, text: &str) {
        std::fs::write(f.path(file), text).unwrap();
        f.open(file);
    }

    #[test]
    fn underlines_land_on_the_right_bytes() {
        let k = rune_theme_opencode::kit(true);
        let mut f = Fixture::new(&["a.rs"]);
        with_text(&mut f, "a.rs", "let 😀 = ไทย;\n\nab\n");
        let line = |at: Range<usize>, color| TextDecoration::underline(at).wavy().color(color);
        let error = k.c.danger.icon;
        let end = 0..u64::MAX;
        for (from, to, at) in [
            ((0, 9), (0, 12), Some(11..20)),
            // An empty one, one that ends before it starts.
            ((0, 9), (0, 9), Some(11..14)),
            ((0, 9), (0, 2), Some(11..14)),
            // Inside the emoji, at the end of a line and behind it.
            ((0, 5), (0, 5), Some(4..8)),
            ((0, 13), (0, 13), Some(20..21)),
            ((0, 99), (0, 99), Some(20..21)),
            ((0, end.end), (0, end.end), Some(20..21)),
            // Over several lines, in an empty line, past the text.
            ((0, 12), (2, 1), Some(20..24)),
            ((1, 0), (1, 0), None),
            ((99, 0), (99, 5), None),
            ((4_000_000_000, 1), (u64::MAX, 7), None),
            ((0, 0), (u64::MAX, u64::MAX), Some(0..26)),
        ] {
            publish(&mut f, "a.rs", vec![found(1, from, to, "x")]);
            let all: Vec<_> = f.ide.problems.files.values().flatten().collect();
            assert!(all.len() == 1 && all[0].start <= all[0].end);
            let lines = underlines(&f.ide, &f.ide.docs[0], k);
            let expected: Vec<_> = at.map(|at| line(at, error)).into_iter().collect();
            assert_eq!(lines, expected, "{from:?} {to:?}");
        }
        // At the end of a text without a last line break.
        f.ide.docs[0].text = rune::TextEdit::new("ab");
        publish(&mut f, "a.rs", vec![found(1, (9, 9), (9, 9), "x")]);
        assert_eq!(underlines(&f.ide, &f.ide.docs[0], k), [line(1..2, error)]);

        // By severity, errors over the rest.
        let all = [4, 3, 2, 1].map(|n| found(n, (0, 0), (0, 1), "x"));
        publish(&mut f, "a.rs", all.into());
        let expected = [
            TextDecoration::underline(0..1)
                .dotted()
                .color(k.c.icon_muted),
            line(0..1, k.c.info.icon),
            line(0..1, k.c.warning.icon),
            line(0..1, error),
        ];
        assert_eq!(underlines(&f.ide, &f.ide.docs[0], k), expected);
        assert!(underlines(&f.ide, &Doc::new_untitled(1), k).is_empty());
        let text = &f.ide.docs[0].text.text;
        let at = |offset| f.ide.problems.at(&f.ide.docs[0].path, text, offset).len();
        assert_eq!((at(0), at(1)), (4, 0));
    }

    #[test]
    fn many_problems_in_a_long_line_take_no_time() {
        let mut f = Fixture::new(&["a.js"]);
        let long = 1_000_000;
        with_text(&mut f, "a.js", &"é".repeat(long / 2));
        let end = long as u64 / 2;
        let all = (0..1000).map(|i| found(1, (0, end - i), (0, end - i), "x"));
        publish(&mut f, "a.js", all.collect());
        let start = std::time::Instant::now();
        let lines = underlines(&f.ide, &f.ide.docs[0], rune_theme_opencode::kit(true));
        assert_eq!(lines.len(), 1000);
        assert!(start.elapsed().as_millis() < 1000, "{:?}", start.elapsed());
    }

    #[test]
    fn old_diagnostics_are_dropped() {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        f.open("a.rs");
        let script = json!({"capabilities": {"textDocumentSync": 1}});
        f.ide.attach_fake("rs", script);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        f.edit();
        f.ide.sync_docs(std::time::Instant::now(), true);
        let say = |f: &mut Fixture, file: &str, version: Value| {
            let all = [found(1, (0, 0), (0, 1), &version.to_string())];
            let params = json!({"uri": uri(f, file), "version": version, "diagnostics": all});
            f.ide.take_diagnostics(vec![(SERVER.into(), params)])
        };
        assert!(!say(&mut f, "a.rs", json!(1)));
        for version in [json!(2), json!(3), Value::Null] {
            assert!(say(&mut f, "a.rs", version.clone()), "{version}");
        }
        // One that is not open has no version here.
        assert!(say(&mut f, "b.rs", json!(1)));
        // Several in one poll: the last that is not old.
        let one = |version: i32| {
            let all = [found(1, (0, 0), (0, 1), &format!("v{version}"))];
            let params = json!({"uri": uri(&f, "a.rs"), "version": version, "diagnostics": all});
            (SERVER.to_owned(), params)
        };
        let all = vec![one(2), one(3), one(1)];
        assert!(f.ide.take_diagnostics(all));
        assert_eq!(f.ide.problems.in_file(&f.ide.docs[0].path)[0].message, "v3");
    }

    #[test]
    fn what_a_server_says_shows_at_once() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let all = [
            found(1, (0, 0), (0, 4), "bad"),
            found(2, (0, 0), (0, 4), "odd"),
        ];
        f.ide
            .attach_fake("rs", json!({"diagnostics": {"a.rs": all}}));
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        // The window draws again only if a poll says so.
        let start = std::time::Instant::now();
        loop {
            let hit = poll(&mut f.ide);
            if f.ide.problems.listed() == 2 {
                assert!(hit);
                break;
            }
            assert!(start.elapsed().as_secs() < 5);
        }
        assert_eq!(f.ide.problems.count(Severity::Error), 1);
        assert_eq!(f.ide.problems.count(Severity::Warning), 1);
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_letter_in_small_letters_is_the_same_file() {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        f.open("a.rs");
        let one = || vec![found(1, (0, 0), (0, 1), "x")];
        for (file, open) in [("a.rs", true), ("b.rs", false)] {
            let uri = uri(&f, file);
            let (drive, rest) = uri["file:///".len()..].split_once(':').unwrap();
            let forms = [
                format!("file:///{}%3A{rest}", drive.to_lowercase()),
                format!("file:///{drive}:{}", rest.to_uppercase()),
            ];
            for form in forms {
                let params = json!({"uri": form, "diagnostics": one()});
                assert!(f.ide.take_diagnostics(vec![(SERVER.into(), params)]));
                let root = f.ide.folder.clone().unwrap();
                assert_eq!(f.ide.problems.files.len(), 1, "{form}");
                let path = f.ide.problems.files.keys().next().unwrap().clone();
                assert!(f.ide.is_inside(&path) && same_file(&path, &root.join(file)));
                // As text: `Path` takes the letters of a drive for the same.
                assert_eq!(
                    path.to_str() == root.join(file).to_str(),
                    open || path.ends_with(file)
                );
            }
            // And goes by either name.
            assert!(publish(&mut f, file, Vec::new()));
            assert!(f.ide.problems.files.is_empty() && f.ide.problems.tree.is_empty());
        }
    }

    #[test]
    fn problems_outside_the_folder_are_dropped() {
        let mut f = Fixture::new(&["a.rs"]);
        std::fs::write(f.path("../out.rs"), "").unwrap();
        std::fs::create_dir(f.path("../work2")).unwrap();
        f.open("../out.rs");
        let work = uri(&f, "");
        let work = work.trim_end_matches('/');
        let up = work.rsplit_once('/').unwrap().0;
        for uri in [
            format!("{up}/out.rs"),
            format!("{up}/work2/a.rs"),
            format!("{work}/../out.rs"),
            format!("{work}/..%5Cout.rs"),
            work.to_owned(),
            "file://host.invalid/share/a.rs".into(),
            "file:///".into(),
            "untitled:a.rs".into(),
            "".into(),
            " ".into(),
            format!("{work}/{}.rs", "x".repeat(MAX_URI)),
        ] {
            let params = json!({"uri": uri, "diagnostics": [found(1, (0, 0), (0, 1), "x")]});
            assert!(
                !f.ide.take_diagnostics(vec![(SERVER.into(), params)]),
                "{uri}"
            );
        }
        assert!(!f.ide.take_diagnostics(vec![
            (SERVER.into(), json!(null)),
            (SERVER.into(), json!([1]))
        ]));
        assert!(f.ide.problems.files.is_empty());
        // Without a folder nothing is in it.
        f.ide.close_folder();
        let params =
            json!({"uri": format!("{work}/a.rs"), "diagnostics": [found(1, (0, 0), (0, 1), "x")]});
        assert!(!f.ide.take_diagnostics(vec![(SERVER.into(), params)]));
    }

    #[test]
    fn a_stopped_server_takes_its_problems_along() {
        for stop in 0..3 {
            let mut f = Fixture::new(&["a.rs", "b.py"]);
            f.ide.attach_fake("rs", json!({"exit_on": "x/end"}));
            poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
            publish(&mut f, "a.rs", vec![found(1, (0, 0), (0, 1), "x")]);
            let params =
                json!({"uri": uri(&f, "b.py"), "diagnostics": [found(1, (0, 0), (0, 1), "x")]});
            f.ide.take_diagnostics(vec![("other".into(), params)]);
            assert_eq!(files(&f), ["a.rs", "b.py"]);
            // Nor does an empty list of one take away what another found.
            assert!(!publish(&mut f, "b.py", Vec::new()));
            match stop {
                0 => f.ide.lsp.clients[0].notify("x/end", Value::Null),
                1 => f.ide.stop_servers(|_| true),
                _ => f.ide.forget_problems(SERVER),
            }
            poll_until(&mut f.ide, |s| s.problems.files.len() == 1);
            assert_eq!(files(&f), ["b.py"]);
            assert!(
                f.ide.problems.tree.contains("b.py#0") && !f.ide.problems.tree.contains("a.rs")
            );
        }
    }

    #[test]
    fn problems_are_bounded() {
        let mut f = Fixture::new(&["a.rs"]);
        let many = |n: usize, severity| -> Vec<_> {
            (0..n)
                .map(|i| found(severity, (i as u64, 0), (i as u64, 1), "x"))
                .collect()
        };
        // The errors come before the rest, also where they are left out.
        let mut list = many(1001, 2);
        list.push(found(1, (5, 0), (5, 1), "the error"));
        publish(&mut f, "a.rs", list);
        let path = f.path("a.rs");
        let path = crate::app::canonical_file(&path).unwrap();
        let all = f.ide.problems.in_file(&path);
        assert_eq!((all.len(), all[0].message.as_str()), (1000, "the error"));

        for i in 0..12 {
            publish(&mut f, &format!("{i}.rs"), many(990, 1));
        }
        assert_eq!(f.ide.problems.listed(), 10_000);
        assert!(!files(&f).contains(&"11.rs".to_owned()));
        // What one gives up another can have.
        publish(&mut f, "a.rs", Vec::new());
        assert!(publish(&mut f, "11.rs", many(990, 1)));

        let mut f = Fixture::new(&[]);
        let one = |i: usize| {
            let params = json!({"uri": uri(&f, &format!("{i}.rs")), "diagnostics": many(1, 1)});
            (SERVER.to_owned(), params)
        };
        let all = (0..2001).map(one).collect();
        assert!(f.ide.take_diagnostics(all));
        assert_eq!(f.ide.problems.files.len(), 2000);
        assert_eq!(f.ide.problems.tree.len(), 4000);
    }

    #[test]
    fn what_a_server_says_is_cleaned() {
        let mut f = Fixture::new(&["a.rs"]);
        let home = std::env::home_dir().unwrap();
        let home = home.to_str().unwrap();
        let mut one = found(
            1,
            (0, 0),
            (0, 1),
            &format!("in {home}\r\n\r\n  not\u{202e} \u{7}it"),
        );
        one["source"] = json!(format!("{home}\n\u{202e}"));
        let long = found(1, (0, 1), (0, 2), &"é".repeat(2000));
        // What is not as the protocol has it is left out by itself.
        let mut odd = [
            json!(5),
            json!({}),
            found(1, (0, 0), (0, 1), "x"),
            found(1, (0, 0), (0, 1), "x"),
        ];
        odd[2]["range"]["start"]["line"] = json!(-1);
        odd[3]["message"] = json!({"kind": "markdown"});
        let mut all = odd.to_vec();
        all.extend([one, long]);
        publish(&mut f, "a.rs", all);
        let all: Vec<_> = f.ide.problems.files.values().flatten().collect();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].message, "in ~\nnot<U+202E> \u{2407}it");
        assert_eq!(all[0].source, "~ <U+202E>");
        assert_eq!(all[1].message.len(), 2000);
        let Some(Row::Problem { text, place, .. }) = f.ide.problems.tree.get("a.rs#0") else {
            panic!("no row")
        };
        assert_eq!(
            (text.as_str(), place.as_str()),
            ("in ~", "~ <U+202E> [Ln 1, Col 1]")
        );
        // Not a list at all, for one that has some.
        let params = json!({"uri": uri(&f, "a.rs"), "diagnostics": 7});
        assert!(f.ide.take_diagnostics(vec![(SERVER.into(), params)]));
        assert!(f.ide.problems.files.is_empty());
    }

    #[test]
    fn hints_are_not_in_the_list() {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        publish(&mut f, "a.rs", vec![found(4, (0, 0), (0, 1), "x")]);
        assert!(f.ide.problems.tree.is_empty() && f.ide.problems.listed() == 0);
        f.run(NEXT);
        assert!(f.ide.docs.is_empty());
        publish(
            &mut f,
            "b.rs",
            vec![found(4, (0, 0), (0, 1), "x"), found(3, (0, 2), (0, 3), "y")],
        );
        assert_eq!((f.ide.problems.tree.len(), f.ide.problems.listed()), (2, 1));
    }

    /// `src/a.rs` with a problem, `a.txt` in front, and the list in the panel.
    fn listed() -> (tempfile::TempDir, Runtime<Ide>) {
        let mut f = Fixture::new(&["src/a.rs", "a.txt"]);
        std::fs::write(f.path("src/a.rs"), "one\nไทย two\n").unwrap();
        f.open("a.txt");
        publish(&mut f, "src/a.rs", vec![found(1, (1, 4), (1, 7), "bad")]);
        f.run(SHOW);
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        (f.dir, rt)
    }

    fn within(rt: &mut Runtime<Ide>, key: &str) -> bool {
        rt.frame(0.3);
        let is = std::cell::Cell::new(false);
        rt.update(|_, tx| is.set(tx.focus_within(key)));
        is.get()
    }

    #[test]
    fn opening_a_problem_selects_it() {
        for clicks in 0..3 {
            let (_dir, mut rt) = listed();
            assert!(within(&mut rt, TREE));
            match clicks {
                0 => {
                    for key in [Key::Down, Key::Down, Key::Enter] {
                        let mods = Mods::NONE;
                        rt.key(KeyEvent { key, mods });
                        rt.frame(0.05);
                    }
                }
                _ => (0..clicks).for_each(|_| click(&mut rt, "src/a.rs#0")),
            }
            let ide = &rt.state;
            assert!(
                ide.active_doc().unwrap().path.ends_with("src/a.rs"),
                "{clicks}"
            );
            assert_eq!(selected(ide), "two");
            assert!(ide.reveal);
            // As in the file tree.
            let stays = clicks == 1;
            assert_eq!(within(&mut rt, TREE), stays, "{clicks}");
            assert_eq!(place(&mut rt) == Place::Editor, !stays, "{clicks}");
        }
    }

    #[test]
    fn the_next_problem_goes_around() {
        let mut f = Fixture::new(&["a.rs", "b.rs", "c.rs"]);
        for file in ["b.rs", "a.rs"] {
            with_text(&mut f, file, "one two three\n");
        }
        let all = vec![
            found(2, (0, 8), (0, 13), "third"),
            found(1, (0, 4), (0, 7), "second"),
            found(3, (0, 4), (0, 7), "again"),
            found(4, (0, 5), (0, 6), "a hint"),
            // Empty, and still one can go on from it.
            found(1, (0, 0), (0, 0), "first"),
        ];
        publish(&mut f, "a.rs", all);
        publish(&mut f, "c.rs", vec![found(1, (0, 0), (0, 4), "in c")]);
        f.ide.docs[1].text.set_caret(14);
        let mut go = |id: &str| {
            f.run(id);
            let said = f.ide.notice.clone().unwrap_or_default();
            (selected(&f.ide).to_owned(), said)
        };
        let is = |text: &str, said: &str| (text.to_owned(), said.to_owned());
        // From the end of the text.
        assert_eq!(go(NEXT), is("", "first"));
        assert_eq!(go(NEXT), is("two", "second\nagain"));
        assert_eq!(go(NEXT), is("three", "third"));
        assert_eq!(go(NEXT), is("", "first"));
        assert_eq!(go(PREV), is("three", "third"));
        assert_eq!(go(PREV), is("two", "second\nagain"));
        assert!(f.ide.effects.contains(&Effect::Focus(EDITOR)));

        // From a file without any to the next that has one, and to the last one there.
        f.open("b.rs");
        f.run(NEXT);
        assert!(f.ide.active_doc().unwrap().path.ends_with("c.rs"));
        assert_eq!(selected(&f.ide), "text");
        f.open("b.rs");
        f.run(PREV);
        assert!(f.ide.active_doc().unwrap().path.ends_with("a.rs"));
        assert_eq!(selected(&f.ide), "three");
        // It takes what covers the text away.
        let path = f.ide.active_doc().unwrap().path.clone();
        f.ide.following.cover(&path);
        f.run(NEXT);
        assert!(!f.ide.following.covers(&path));
        for id in [NEXT, PREV] {
            f.ide.scm.shown = Some(crate::scm::Shown {
                path: "a.rs".into(),
                staged: false,
                note: None,
            });
            f.run(id);
            assert!(f.ide.scm.shown.is_none());
        }
        // Nothing at all.
        for file in ["a.rs", "c.rs"] {
            publish(&mut f, file, Vec::new());
        }
        f.ide.notice = None;
        f.run(NEXT);
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn the_panel_shows_problems_without_a_terminal() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|_, tx| tx.focus(EDITOR, false));
        rt.frame(0.3);
        let has = |rt: &Runtime<Ide>, key: &str| rt.find(key).is_some();
        let m = KeyEvent {
            key: Key::Command('m'),
            mods: Mods::CTRL | Mods::CMD | Mods::SHIFT,
        };
        rt.key(m.clone());
        rt.frame(0.3);
        assert!(rt.state.panel_open && rt.state.terminals.is_empty());
        assert!(has(&rt, "panel/tab-terminal") && has(&rt, "panel/close"));
        assert!(!has(&rt, "terminal/new") && !has(&rt, "terminal/kill"));
        let said = "No problems have been detected in the workspace.";
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(said))
        );
        assert!(!has(&rt, TREE) && !has(&rt, "panel/problems-count"));
        assert!(within(&mut rt, NONE));
        // A question over the list without rows does not stop a debug build.
        rt.update(|s, _| s.show_picker(crate::app::Overlay::Palette));
        rt.frame(0.3);
        rt.update(|s, _| s.close_picker());
        rt.frame(0.3);
        // From inside the key closes it, and gives the keyboard back.
        rt.update(|_, tx| tx.focus(NONE, false));
        rt.frame(0.3);
        rt.key(m.clone());
        assert_eq!(place(&mut rt), Place::Editor);
        assert!(!rt.state.panel_open);
        // Open but without the keyboard, it gets that first.
        rt.key(m.clone());
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus(EDITOR, false));
        rt.frame(0.3);
        rt.key(m.clone());
        rt.frame(0.3);
        assert!(rt.state.panel_open && within(&mut rt, NONE));
        // The panel comes back with what it showed.
        click(&mut rt, "panel/close");
        assert!(!rt.state.panel_open);
        rt.update(|s, _| s.toggle_panel());
        assert!(rt.state.panel_open && rt.state.terminals.is_empty());
        assert_eq!(rt.state.panel, Panel::Problems);
    }

    #[test]
    fn the_panels_tabs_switch_its_view() {
        let mut f = Fixture::new(&["a.rs"]);
        publish(
            &mut f,
            "a.rs",
            vec![found(1, (0, 0), (0, 1), "x"), found(3, (0, 0), (0, 1), "y")],
        );
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let wake = f.ide.wake_handle();
        let dir = f.dir.path();
        let t = crate::terminal::Terminal::spawn_program(program.as_ref(), &[], dir, 80, 24, wake);
        f.ide.add_terminal(t.unwrap());
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        assert!(within(&mut rt, VIEW));
        let texts = |rt: &Runtime<Ide>| -> Vec<String> {
            rt.elements().into_iter().filter_map(|e| e.text).collect()
        };
        assert!(texts(&rt).contains(&"PROBLEMS".to_owned()));
        let x = |rt: &Runtime<Ide>, key: &str| rt.find(key).unwrap().0;
        assert!(x(&rt, "panel/tab-problems") < x(&rt, "panel/tab-terminal"));
        assert!(rt.find("panel/problems-count").is_some() && rt.find("terminal/kill").is_some());
        click(&mut rt, "panel/tab-problems");
        assert_eq!(rt.state.panel, Panel::Problems);
        assert!(within(&mut rt, TREE));
        assert!(rt.find(VIEW).is_none() && rt.find("terminal/kill").is_none());
        // Pressed again it stays.
        click(&mut rt, "panel/tab-problems");
        assert!(rt.state.panel_open && within(&mut rt, TREE));
        click(&mut rt, "panel/tab-terminal");
        assert!(rt.state.panel == Panel::Terminal && within(&mut rt, VIEW));
        // By key, which hides the terminal only if it shows.
        rt.update(|s, tx| run_command(s, SHOW, tx));
        rt.update(|s, tx| run_command(s, TERMINAL, tx));
        assert!(rt.state.panel_open && rt.state.panel == Panel::Terminal);
        rt.update(|s, tx| run_command(s, TERMINAL, tx));
        assert!(!rt.state.panel_open);
        // The last terminal ends unseen: the list stays.
        rt.update(|s, tx| run_command(s, SHOW, tx));
        rt.update(|s, tx| run_command(s, crate::terminal_view::KILL, tx));
        assert!(rt.state.panel_open && rt.state.terminals.is_empty());
        rt.frame(0.3);
        // The button in the status bar.
        let label = |rt: &Runtime<Ide>| texts(rt).join("|");
        assert!(label(&rt).contains("1|0"), "{}", label(&rt));
        rt.update(|s, _| s.close_panel());
        rt.frame(0.3);
        click(&mut rt, "status/problems");
        assert!(rt.state.panel_open && within(&mut rt, TREE));
    }

    #[test]
    fn rows_that_were_closed_stay_closed() {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        let two = || vec![found(1, (0, 0), (0, 1), "x"), found(1, (0, 1), (0, 2), "y")];
        publish(&mut f, "a.rs", two());
        publish(&mut f, "b.rs", two());
        f.ide.problems.tree.set_expanded("a.rs", false);
        f.ide.problems.tree.select("b.rs#1");
        publish(&mut f, "b.rs", two());
        let tree = &f.ide.problems.tree;
        assert!(!tree.is_expanded("a.rs") && tree.is_expanded("b.rs"));
        assert_eq!(tree.selected().collect::<Vec<_>>(), ["b.rs#1"]);
    }
}
