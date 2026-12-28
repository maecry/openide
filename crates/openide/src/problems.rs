//! What the language servers found in the files: the list in the bottom panel, the lines below the
//! text, and going from one to the next.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};

use rune::{Color, El, Icon, TextDecoration, Tx, col, icon, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Tree, TreeItem, TreeModel};
use rune_theme_opencode::icons;
use serde_json::Value;

use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, Ide, Overlay, Panel, run_command};
use crate::bulk::count;
use crate::doc::Doc;
use crate::explorer::id_of;
use crate::icons::for_file;
use crate::lsp::transport::fit;
use crate::lsp::uri::path_of;
use crate::save::{folded, same_file};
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
/// Of a message, in bytes, of its source and of the name of a file.
const MAX_MESSAGE: usize = 2000;
const MAX_SOURCE: usize = 200;
pub const MAX_URI: usize = 4096;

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
    /// Their paths by the `folded` ones: a server may spell a file otherwise.
    names: HashMap<PathBuf, PathBuf>,
    /// A file's row has the path from the folder as its id, its problems `<path>//<n>`,
    /// which is no path.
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
            names: HashMap::new(),
            tree: new_tree(),
        }
    }
}

impl Problems {
    pub fn count(&self, s: Severity) -> usize {
        let all = self.files.values().flatten();
        all.filter(|p| p.severity == s).count()
    }

    /// What shows them.
    fn element(&self) -> &'static str {
        match self.tree.is_empty() {
            true => NONE,
            false => TREE,
        }
    }

    /// How many the list has.
    pub fn listed(&self) -> usize {
        self.files.values().map(Vec::len).sum::<usize>() - self.count(Severity::Hint)
    }

    /// The file as `files` has it.
    fn held(&self, path: &Path) -> Option<&PathBuf> {
        self.names.get(&folded(path))
    }

    fn in_file(&self, path: &Path) -> &[Problem] {
        let all = self.held(path).map(|path| self.files[path].as_slice());
        all.unwrap_or_default()
    }

    /// The problems at a byte of the text.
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
        let name = folded(&path);
        let old = self.names.get(&name).cloned();
        if list.as_array().is_none_or(Vec::is_empty)
            && old.as_ref().is_none_or(|p| self.servers[p] != server)
        {
            return false;
        }
        if let Some(old) = &old {
            self.files.remove(old);
            self.servers.remove(old);
            self.names.remove(&name);
        }
        let room = match self.files.len() {
            MAX_FILES.. => 0,
            _ => MAX_ALL - self.files.values().map(Vec::len).sum::<usize>(),
        };
        let found = read(list, room.min(MAX_IN_FILE));
        let some = !found.is_empty();
        if some {
            self.servers.insert(path.clone(), server);
            self.names.insert(name, path.clone());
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
                self.tree.insert(Some(&id), format!("{id}//{n}"), row);
            }
            let open = old.is_expanded(&id) || !old.contains(&id);
            self.tree.set_expanded(&id, open);
        }
        if let Some(id) = old.selected().find(|id| self.tree.contains(id)) {
            self.tree.select(id);
        }
    }
}

/// A place as the protocol has it.
pub fn spot(at: &Value) -> Option<Spot> {
    let number = |v: &Value| Some(v.as_u64()?.min(u32::MAX.into()) as usize);
    Some(Spot {
        line: number(&at["line"])?,
        col: number(&at["character"])?,
    })
}

/// The first `max` problems of a server's list, errors first. What is not as the protocol has it is
/// left out.
fn read(list: &Value, max: usize) -> Vec<Problem> {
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
    // The texts may be as long as a message of the protocol.
    let fit = |text, max| fit(text, max, 8 * max);
    let clean = |(severity, start, end, message, source)| Problem {
        start,
        end,
        severity,
        message: fit(message, MAX_MESSAGE),
        source: fit(source, MAX_SOURCE).replace('\n', " "),
    };
    all.into_iter().map(clean).collect()
}

/// `path` in the folder's own letters. `None` if it is not below the folder. Looks at no disk: a
/// server may name any path.
pub fn below(root: &Path, path: &Path) -> Option<PathBuf> {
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

pub fn color(severity: Severity, k: &Kit) -> Color {
    match severity {
        Severity::Error => k.c.danger.icon,
        Severity::Warning => k.c.warning.icon,
        Severity::Info => k.c.info.icon,
        Severity::Hint => k.c.icon_muted,
    }
}

pub fn sign(severity: Severity) -> &'static Icon {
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
        let docs = self.docs.iter().map(|d| (folded(&d.path), d.path.clone()));
        let docs: HashMap<_, _> = docs.collect();
        // Only the last for a file counts, so one poll never makes more than `MAX_ALL` of them.
        let mut last = BTreeMap::new();
        for (server, mut params) in news {
            let uri = params["uri"].as_str().filter(|uri| uri.len() <= MAX_URI);
            let path = uri.and_then(|uri| path_of(&uri.parse().ok()?));
            let Some(path) = path.and_then(|path| below(&root, &path)) else {
                continue;
            };
            let name = folded(&path);
            let path = docs.get(&name).cloned().unwrap_or(path);
            let mut clients = self.lsp.clients.iter().filter(|c| c.name == server);
            let known = clients.find_map(|c| Some(i64::from(c.docs.get(&path)?.version)));
            if params["version"].as_i64().is_some_and(|v| Some(v) < known) {
                continue;
            }
            last.insert((server, name), (path, params["diagnostics"].take()));
        }
        let mut hit = false;
        for ((server, _), (path, list)) in last {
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
        all.names.retain(|_, path| all.servers.contains_key(path));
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
        self.effects.push(Effect::Focus(self.problems.element()));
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

    /// If the list filled or emptied with the keyboard in it, what has it is about to leave.
    pub fn keep_in_list(&mut self) {
        let to = self.problems.element();
        if self.panel_open
            && self.panel == Panel::Problems
            && [TREE, NONE].contains(&self.back)
            && self.back != to
        {
            self.effects.push(Effect::Focus(to));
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
        self.note_place();
        if self.preview_for_user(&path) {
            self.select_spots(start, end, Unit::Utf16);
            // As in the file tree, a double click or Enter is for a tab to stay.
            if let Some(i) = self.active.filter(|_| !stay) {
                self.docs[i].preview = false;
            }
        }
        if stay {
            self.unfocus_docs();
            self.effects.retain(|e| *e != Effect::Focus(EDITOR));
        }
    }

    /// Selects the next problem from the caret on, or the one before, and says what it is. After the
    /// last of a file comes the first of the next file that has any and opens.
    pub fn step_problem(&mut self, forward: bool) {
        let all = &self.problems;
        let front = self.active_doc().map(|d| d.path.as_path());
        let front = front.map(|path| all.held(path).map_or(path, PathBuf::as_path));
        let here = self.active_doc().and_then(|doc| {
            let (a, b) = (doc.text.anchor, doc.text.focus);
            let found = all.in_file(&doc.path);
            let at: Vec<_> = ranges(found, &doc.text.text)
                .into_iter()
                .map(|r| (r.start, r.end))
                .collect();
            next(found, &at, Some((a.min(b), a.max(b))), forward)
        });
        let mut files = Vec::new();
        if here.is_none() {
            let all = all.files.iter();
            let listed = all.filter(|(_, found)| found[0].severity < Severity::Hint);
            files = listed.map(|(path, _)| path.clone()).collect();
            if !forward {
                files.reverse();
            }
            let past = |path: &PathBuf| match forward {
                true => Some(path.as_path()) > front,
                false => Some(path.as_path()) < front,
            };
            let first = files.iter().position(past).unwrap_or(0);
            files.rotate_left(first);
            if files.is_empty() {
                return;
            }
        }
        let front = front.map(Path::to_owned);
        self.note_place();
        let failed = self.failed_save().cloned();
        let to = here.or_else(|| {
            files.iter().find_map(|path| {
                // One that does not open is passed over.
                if Some(path) != front.as_ref() && !self.preview_for_user(path) {
                    return None;
                }
                let found = &self.problems.files[path];
                let at: Vec<_> = found.iter().map(|p| (p.start, p.end)).collect();
                next(found, &at, None, forward)
            })
        });
        self.notice = failed.or(self.notice.take());
        let Some((start, end, said)) = to else {
            return;
        };
        // The question about a server.
        if !matches!(self.overlay, Overlay::None) {
            return;
        }
        // A change of an agent over the text.
        self.following.leave();
        self.select_spots(start, end, Unit::Utf16);
        if self.failed_save().is_none() {
            self.notice = Some(said);
        }
    }
}

/// Of a file's problems, which are `at` these places, the next after `from`, or the one before.
/// Its place, and the messages there.
fn next<T: Ord + Copy>(
    all: &[Problem],
    at: &[T],
    from: Option<T>,
    forward: bool,
) -> Option<(Spot, Spot, String)> {
    let listed = (0..all.len()).filter(|&i| all[i].severity < Severity::Hint);
    let to = if forward {
        let after = listed.filter(|&i| from.is_none_or(|from| at[i] > from));
        after.min_by_key(|&i| at[i])
    } else {
        let before = listed.filter(|&i| from.is_none_or(|from| at[i] < from));
        before.max_by_key(|&i| at[i])
    }?;
    let here = (0..all.len()).filter(|&i| all[i].severity < Severity::Hint && at[i] == at[to]);
    let here: Vec<_> = here.map(|i| all[i].message.as_str()).collect();
    let mut said = here[..here.len().min(3)].join("\n");
    if here.len() > 3 {
        said += &format!("\nand {} more", here.len() - 3);
    }
    said.truncate(said.floor_char_boundary(MAX_MESSAGE));
    Some((all[to].start, all[to].end, said))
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
            .child(
                text(none)
                    .font(k.ty.ui)
                    .color(k.c.text_muted)
                    .wrap_anywhere()
                    .w_full(),
            );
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
                .icon(for_file(name))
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
    use crate::save::FOLDED;
    use crate::terminal_view::VIEW;
    use crate::testing::{Fixture, click, place, poll_until, window};
    use rune::{Key, KeyEvent, Mods, Runtime};
    use serde_json::json;

    const SERVER: &str = "rust-analyzer";
    const NEXT: &str = "editor.action.marker.nextInFiles";
    const PREV: &str = "editor.action.marker.prevInFiles";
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
        // Only what takes minutes is caught here: a machine may be busy.
        let lines = underlines(&f.ide, &f.ide.docs[0], rune_theme_opencode::kit(true));
        assert_eq!(lines.len(), 1000);
        assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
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
            assert!(start.elapsed().as_secs() < 30);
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

    #[cfg(windows)]
    #[test]
    fn the_last_list_of_a_poll_counts_however_the_file_is_spelled() {
        let mut f = Fixture::new(&["file.ts"]);
        let small = uri(&f, "file.ts");
        let large = small.replace("file.ts", "File.ts");
        let say = |uri: &str, all: Vec<Value>| {
            let params = json!({"uri": uri, "diagnostics": all});
            (SERVER.to_owned(), params)
        };
        let one = || vec![found(1, (0, 0), (0, 1), "x")];
        for (first, last) in [(&small, &large), (&large, &small)] {
            f.ide
                .take_diagnostics(vec![say(first, one()), say(last, Vec::new())]);
            assert!(f.ide.problems.files.is_empty(), "{last}");
            f.ide
                .take_diagnostics(vec![say(first, Vec::new()), say(last, one())]);
            assert_eq!(f.ide.problems.listed(), 1, "{last}");
            f.ide.take_diagnostics(vec![say(last, Vec::new())]);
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
                f.ide.problems.tree.contains("b.py//0") && !f.ide.problems.tree.contains("a.rs")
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
        let Some(Row::Problem { text, place, .. }) = f.ide.problems.tree.get("a.rs//0") else {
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
    fn problems_open_previews() {
        let mut f = Fixture::new(&["a.rs", "b.rs", "c.rs"]);
        for file in ["a.rs", "b.rs", "c.rs"] {
            publish(&mut f, file, vec![found(1, (0, 0), (0, 1), "x")]);
        }
        f.ide.open_problem("a.rs//0", true);
        assert!(f.ide.active_doc().unwrap().is_preview());
        f.ide.open_problem("b.rs//0", true);
        assert_eq!(f.names(), ["b.rs"]);
        f.run(NEXT);
        assert_eq!(f.names(), ["c.rs"]);
        assert!(f.ide.docs[0].is_preview());
        f.ide.open_problem("b.rs//0", false);
        assert!(!f.ide.active_doc().unwrap().is_preview());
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
                _ => (0..clicks).for_each(|_| click(&mut rt, "src/a.rs//0")),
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

    /// Runs `id`: the file in front then, what is selected in it, and the notice.
    fn go(f: &mut Fixture, id: &str) -> (String, String, String) {
        f.run(id);
        let doc = f.ide.active_doc().unwrap();
        let said = f.ide.notice.clone().unwrap_or_default();
        (f.ide.tab_id(&doc.path), selected(&f.ide).to_owned(), said)
    }

    fn is(file: &str, text: &str, said: &str) -> (String, String, String) {
        (file.to_owned(), text.to_owned(), said.to_owned())
    }

    #[test]
    fn the_next_problem_goes_around_all_files() {
        let mut f = Fixture::new(&["a.rs", "b.rs", "c.rs", "d.rs"]);
        std::fs::write(f.path("c.rs"), "x\ntext here\n").unwrap();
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
        let all = vec![
            found(1, (1, 5), (1, 9), "last in c"),
            found(2, (1, 0), (1, 4), "in c"),
        ];
        publish(&mut f, "c.rs", all);
        publish(&mut f, "d.rs", vec![found(4, (0, 0), (0, 4), "a hint")]);
        let mut rounds = Vec::new();
        for _ in 0..7 {
            rounds.push(go(&mut f, NEXT));
        }
        let (second, third) = (
            is("a.rs", "two", "second\nagain"),
            is("a.rs", "three", "third"),
        );
        let (first, in_c) = (is("a.rs", "", "first"), is("c.rs", "text", "in c"));
        let last = is("c.rs", "here", "last in c");
        let order = [&second, &third, &in_c, &last, &first, &second, &third];
        assert_eq!(rounds.iter().collect::<Vec<_>>(), order);
        assert!(f.ide.effects.contains(&Effect::Focus(EDITOR)));
        for back in [&second, &first, &last, &in_c, &third] {
            assert_eq!(go(&mut f, PREV), *back);
        }

        // From a file without any.
        f.open("b.rs");
        assert_eq!(go(&mut f, NEXT), in_c);
        f.open("b.rs");
        assert_eq!(go(&mut f, PREV), third);
        // It takes what covers the text away.
        let path = f.ide.active_doc().unwrap().path.clone();
        f.ide.following.cover(&path);
        f.run(PREV);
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
        // The only file: around in it.
        publish(&mut f, "a.rs", Vec::new());
        f.open("c.rs");
        f.ide.docs[f.ide.active.unwrap()].text.set_caret(0);
        for to in [&in_c, &last, &in_c] {
            assert_eq!(go(&mut f, NEXT), *to);
        }
        // Nothing at all.
        publish(&mut f, "c.rs", Vec::new());
        f.ide.notice = None;
        f.run(NEXT);
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn the_next_problem_stops_at_the_question_about_a_server() {
        let mut f = Fixture::new(&["a.txt", "b.rs"]);
        f.open("a.txt");
        // A program that is there; nothing starts without an answer.
        let program = std::env::current_exe().unwrap();
        let server = json!([{"command": program, "extensions": ["rs"]}]);
        f.ide.cfg.language_servers = serde_json::from_value(server).unwrap();
        publish(&mut f, "b.rs", vec![found(1, (0, 1), (0, 3), "x")]);
        f.ide.effects.clear();
        f.run(NEXT);
        assert!(!matches!(f.ide.overlay, Overlay::None));
        assert_eq!(selected(&f.ide), "");
        assert!(!f.ide.effects.contains(&Effect::Focus(EDITOR)));
        assert!(f.ide.lsp.clients.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_file_the_server_spells_otherwise_has_its_problems() {
        let mut f = Fixture::new(&["File.ts", "z.ts"]);
        let all = vec![
            found(1, (0, 0), (0, 1), "one"),
            found(1, (0, 1), (0, 2), "two"),
        ];
        publish(&mut f, "file.ts", all);
        publish(&mut f, "z.ts", vec![found(1, (0, 0), (0, 1), "z")]);
        assert_eq!(go(&mut f, NEXT), is("File.ts", "t", "one"));
        let doc = f.ide.active_doc().unwrap();
        assert_eq!(
            underlines(&f.ide, doc, rune_theme_opencode::kit(true)).len(),
            2
        );
        assert_eq!(f.ide.problems.at(&doc.path, &doc.text.text, 0).len(), 1);
        assert_eq!(go(&mut f, NEXT), is("File.ts", "e", "two"));
        assert_eq!(go(&mut f, NEXT), is("z.ts", "t", "z"));
        assert_eq!(go(&mut f, PREV), is("File.ts", "e", "two"));
        // None of it is left under any name.
        f.ide.forget_problems(SERVER);
        assert!(
            f.ide
                .problems
                .in_file(&f.ide.active_doc().unwrap().path)
                .is_empty()
        );
        assert!(publish(
            &mut f,
            "FILE.ts",
            vec![found(1, (0, 0), (0, 1), "x")]
        ));
    }

    #[test]
    fn many_long_names_are_not_compared_with_each_other() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let long = "x".repeat(200);
        let root = uri(&f, "");
        let root = root.trim_end_matches('/');
        let mut say = |numbers: Range<usize>| {
            let one = |i: usize| {
                let uri = format!("{root}/{long}/{long}/{i:04}.rs");
                let params = json!({"uri": uri, "diagnostics": [found(1, (0, 0), (0, 1), "x")]});
                (SERVER.to_owned(), params)
            };
            let news = numbers.map(one).collect();
            FOLDED.set(0);
            f.ide.take_diagnostics(news);
            FOLDED.get()
        };
        say(0..2000);
        let folded = say(2000..2200);
        assert!(folded <= 3 * 200, "{folded}");
        assert_eq!(f.ide.problems.files.len(), MAX_FILES);
    }

    #[test]
    fn only_the_start_of_a_long_message_is_looked_at() {
        let mut f = Fixture::new(&["a.rs"]);
        let home = std::env::home_dir().unwrap();
        let home = home.to_str().unwrap();
        // The home folder before the end of what is looked at, cut by it, and behind it.
        for (gap, near) in [(100, true), (8 * 200 - 5, false), (8 * 200 + 5, false)] {
            let text = |gap: usize| json!(format!("a{}{home}", " ".repeat(gap)));
            let mut one = found(1, (0, 0), (0, 1), "");
            one["source"] = text(gap);
            one["message"] = text(if near { gap } else { gap + 8 * 1800 });
            publish(&mut f, "a.rs", vec![one]);
            let p = &f.ide.problems.files.values().next().unwrap()[0];
            let expected = if near { "a ~" } else { "a" };
            assert_eq!(
                (p.message.as_str(), p.source.as_str()),
                (expected, expected),
                "{gap}"
            );
        }
    }

    #[test]
    fn the_message_of_many_problems_is_short() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        f.ide.docs[0].text.set_caret(0);
        let all = |n: usize, text: &str| -> Vec<_> {
            let one = |i| found(1, (0, 1), (0, 2), &format!("{text}{i}"));
            (0..n).map(one).collect()
        };
        publish(&mut f, "a.rs", all(3, "m"));
        assert_eq!(go(&mut f, NEXT).2, "m0\nm1\nm2");
        publish(&mut f, "a.rs", all(1000, "m"));
        assert_eq!(go(&mut f, NEXT).2, "m0\nm1\nm2\nand 997 more");
        publish(&mut f, "a.rs", all(5, &"é".repeat(900)));
        let said = go(&mut f, NEXT).2;
        assert!((1999..=2000).contains(&said.len()), "{}", said.len());
    }

    #[test]
    fn a_failed_save_stays_in_sight() {
        let mut f = Fixture::new(&["a.rs", "b.rs"]);
        for file in ["b.rs", "a.rs"] {
            f.open(file);
        }
        publish(&mut f, "a.rs", vec![found(1, (0, 1), (0, 2), "x")]);
        publish(&mut f, "b.rs", vec![found(1, (0, 1), (0, 2), "y")]);
        f.edit();
        f.ide.docs[1].text.set_caret(0);
        // A folder in its place: no way to write it.
        let path = f.path("a.rs");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        f.ide.write_docs(&[1], false, true);
        let said = f.ide.notice.clone().unwrap();
        assert!(said.contains("a.rs"), "{said}");
        for file in ["a.rs", "b.rs"] {
            let (front, text, now) = go(&mut f, NEXT);
            assert_eq!((front.as_str(), text.len(), &now), (file, 1, &said));
        }
    }

    #[test]
    fn the_next_problem_passes_over_files_that_do_not_open() {
        let mut f = Fixture::new(&["a.rs", "b.rs", "c.rs"]);
        for file in ["a.rs", "b.rs", "c.rs"] {
            publish(&mut f, file, vec![found(1, (0, 1), (0, 2), file)]);
        }
        std::fs::remove_file(f.path("b.rs")).unwrap();
        f.open("a.rs");
        for (id, file) in [(NEXT, "a.rs"), (NEXT, "c.rs"), (NEXT, "a.rs")] {
            assert_eq!(go(&mut f, id), is(file, "e", file));
        }
        for file in ["c.rs", "a.rs"] {
            assert_eq!(go(&mut f, PREV), is(file, "e", file));
        }
        // Around to the only one that opens, which is in front.
        std::fs::remove_file(f.path("c.rs")).unwrap();
        f.ide.docs.retain(|d| d.path.ends_with("a.rs"));
        f.ide.active = Some(0);
        assert_eq!(go(&mut f, NEXT), is("a.rs", "e", "a.rs"));
        // None opens: it says so, but not over a save that failed.
        publish(&mut f, "a.rs", Vec::new());
        let (front, _, said) = go(&mut f, NEXT);
        assert!(front == "a.rs" && said.starts_with("Can't edit"), "{said}");
        f.edit();
        std::fs::remove_file(f.path("a.rs")).unwrap();
        std::fs::create_dir(f.path("a.rs")).unwrap();
        f.ide.write_docs(&[0], false, true);
        let failed = f.ide.notice.clone().unwrap();
        assert!(failed.contains("a.rs"), "{failed}");
        assert_eq!(go(&mut f, NEXT).2, failed);
    }

    #[test]
    fn the_keyboard_stays_in_a_list_that_fills_or_empties() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        f.run(SHOW);
        let a = uri(&f, "a.rs");
        let mut rt = window(f.ide);
        rt.poll = Some(|s: &mut Ide, _, tx| {
            let hit = crate::app::timers(s, tx);
            s.run_effects(tx);
            hit
        });
        rt.frame(0.3);
        let say = |rt: &mut Runtime<Ide>, n: usize| {
            let all = vec![found(1, (0, 0), (0, 1), "x"); n];
            let news = json!({"uri": a, "diagnostics": all});
            rt.update(|s, _| assert!(s.take_diagnostics(vec![(SERVER.into(), news)])));
            rt.frame(0.3);
        };
        assert!(within(&mut rt, NONE));
        say(&mut rt, 1);
        assert!(within(&mut rt, TREE));
        say(&mut rt, 0);
        assert!(within(&mut rt, NONE));
        // The same key still closes it.
        say(&mut rt, 1);
        rt.update(|s, tx| run_command(s, SHOW, tx));
        assert!(!rt.state.panel_open);
        // From elsewhere it takes nothing.
        rt.update(|s, tx| run_command(s, SHOW, tx));
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus(EDITOR, false));
        rt.frame(0.3);
        say(&mut rt, 0);
        assert_eq!(place(&mut rt), Place::Editor);
        assert!(rt.state.panel_open);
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
        f.ide.problems.tree.select("b.rs//1");
        publish(&mut f, "b.rs", two());
        let tree = &f.ide.problems.tree;
        assert!(!tree.is_expanded("a.rs") && tree.is_expanded("b.rs"));
        assert_eq!(tree.selected().collect::<Vec<_>>(), ["b.rs//1"]);
    }
}
