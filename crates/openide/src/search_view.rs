//! Search across the open folder: the view in the side bar, and what it found.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};

use rune::{El, TextEdit, TextHighlight, Tx, col, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, TextInput, Tree,
    TreeItem, TreeModel,
};

use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, Overlay, Side, run_command, side_title};
use crate::bulk::{FileEdit, count};
use crate::icons::for_file;
use crate::search::{self, FileHits, Found, Hit, Job, Matcher, Query};
use crate::text_pos::{Change, Lines, Spot, Unit};

/// The most files taken in by one poll, so that the window stays quick.
const BATCH: usize = 200;

/// A row: a file, or a match by its place in `Search::files`. A file's row has the file's id, a
/// match's `<file id>:<line>:<start>`.
pub enum Node {
    File { id: String, count: usize },
    Hit { file: usize, hit: usize },
}

impl Node {
    fn label(&self) -> &str {
        match self {
            Node::File { id, .. } => id,
            Node::Hit { .. } => "",
        }
    }
}

pub struct Search {
    pub query: TextEdit,
    pub replace: TextEdit,
    pub include: TextEdit,
    pub exclude: TextEdit,
    /// Its text is not used: a run takes that from `query`.
    pub options: Query,
    pub show_replace: bool,
    pub files: Vec<FileHits>,
    pub tree: TreeModel<Node>,
    /// What `files` are for.
    pub ran: Option<Query>,
    /// The include and exclude lists of that run.
    globs: (String, String),
    pub skipped: usize,
    pub cut: bool,
    /// It ended before it was done: `files` may not be all there is.
    pub partial: bool,
    pub error: Option<String>,
    running: Option<(Receiver<Found>, Arc<AtomicBool>)>,
    /// Of the last run.
    matcher: Option<Matcher>,
}

fn new_tree() -> TreeModel<Node> {
    TreeModel::new().key("search/tree")
}

impl Default for Search {
    fn default() -> Search {
        Search {
            query: TextEdit::default(),
            replace: TextEdit::default(),
            include: TextEdit::default(),
            exclude: TextEdit::default(),
            options: Query::default(),
            show_replace: false,
            files: Vec::new(),
            tree: new_tree(),
            ran: None,
            globs: Default::default(),
            skipped: 0,
            cut: false,
            partial: false,
            error: None,
            running: None,
            matcher: None,
        }
    }
}

impl Search {
    pub fn running(&self) -> bool {
        self.running.is_some()
    }

    /// Keeps what was found so far.
    pub fn stop(&mut self) {
        if let Some((_, cancel)) = self.running.take() {
            cancel.store(true, Ordering::Relaxed);
            self.partial = true;
        }
    }

    /// Ends the search and forgets what it found. The fields stay.
    pub fn clear(&mut self) {
        self.stop();
        self.files.clear();
        self.tree = new_tree();
        self.ran = None;
        self.skipped = 0;
        self.cut = false;
        self.partial = false;
        self.error = None;
        self.matcher = None;
    }

    fn add_rows(&mut self, file: usize) {
        let FileHits { id, hits, .. } = &self.files[file];
        let node = Node::File {
            id: id.clone(),
            count: hits.len(),
        };
        self.tree.insert_branch(None, id.clone(), node);
        for (hit, h) in hits.iter().enumerate() {
            let row = format!("{id}:{}:{}", h.line, h.start);
            self.tree.insert(Some(id), row, Node::Hit { file, hit });
        }
        self.tree.set_expanded(id, true);
    }

    fn wanted(&self) -> Query {
        Query {
            text: self.query.text.clone(),
            ..self.options.clone()
        }
    }

    /// Whether the fields still say what the last run was for.
    pub fn is_current(&self) -> bool {
        self.ran.as_ref() == Some(&self.wanted())
            && self.globs.0 == self.include.text
            && self.globs.1 == self.exclude.text
    }

    /// Whether what was found can be replaced: only what the screen says, and all of it.
    fn can_replace(&self) -> bool {
        !self.running() && self.is_current() && !self.files.is_empty()
    }

    /// The change of these matches of a file into what the replace field says.
    fn edit(&self, file: &FileHits, hits: &[Hit]) -> FileEdit {
        let change = |h: &Hit| {
            let at = |col| Spot { line: h.line, col };
            Change {
                start: at(h.start),
                end: at(h.end),
                new: self.replace.text.clone(),
            }
        };
        FileEdit {
            path: file.path.clone(),
            stamp: file.stamp,
            buffer: file.text.clone(),
            changes: hits.iter().map(change).collect(),
            unit: Unit::Bytes,
            matcher: self.matcher.clone(),
        }
    }

    fn selected(&self) -> Option<&Node> {
        self.tree.get(self.tree.selected().next()?)
    }

    fn status(&self) -> Option<String> {
        self.ran.as_ref()?;
        if self.running() && self.files.is_empty() {
            return Some("Searching".to_owned());
        }
        let mut out = "No results".to_owned();
        if !self.files.is_empty() {
            let results = self.files.iter().map(|f| f.hits.len()).sum();
            let files = count(self.files.len(), "file");
            out = format!("{} in {files}", count(results, "result"));
        }
        if self.cut {
            out.push_str(", more than 10 000: narrow the search");
        }
        if self.partial {
            out.push_str(", stopped early");
        }
        if self.skipped > 0 {
            let skipped = count(self.skipped, "file");
            out.push_str(&format!(", {skipped} skipped (binary or over 5 MB)"));
        }
        Some(out)
    }
}

impl Ide {
    /// Goes to the search field, with the editor's selection in it if that is within one line.
    pub fn find_in_files(&mut self) {
        self.go_to_side(Side::Search);
        // Not what is selected below a change that covers the document.
        let doc = self.active_doc().filter(|_| self.scm.shown.is_none());
        let selected = doc.and_then(|d| {
            let (a, b) = (d.text.anchor, d.text.focus);
            let selected = &d.text.text[a.min(b)..a.max(b)];
            (!selected.is_empty() && !selected.contains('\n')).then(|| selected.to_owned())
        });
        if let Some(selected) = selected {
            self.search.query = TextEdit::new(selected);
        }
        let query = &mut self.search.query;
        query.set_selection(0, query.text.len());
    }

    /// Searches for what the fields say, in place of the search before.
    pub fn run_search(&mut self) {
        self.search.clear();
        let Some(root) = self.folder.clone() else {
            return;
        };
        let search = &mut self.search;
        let query = search.wanted();
        if query.text.is_empty() {
            return;
        }
        let (include, exclude) = (search.include.text.clone(), search.exclude.text.clone());
        search.error = search::glob_error(&include, &exclude);
        if search.error.is_some() {
            return;
        }
        let matcher = match Matcher::new(&query) {
            Ok(matcher) => matcher,
            Err(e) => return search.error = Some(e),
        };
        search.matcher = Some(matcher.clone());
        search.ran = Some(query);
        search.globs = (include.clone(), exclude.clone());
        // A document's path is the real one below the real root, as the walk gives it.
        let dirty = self.docs.iter().filter(|d| d.dirty());
        let unsaved: HashMap<_, _> = dirty
            .map(|d| (d.path.clone(), d.text.text.clone()))
            .collect();
        let job = Job {
            root,
            matcher,
            include,
            exclude,
            unsaved,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let found = search::start(job, cancel.clone(), self.wake_handle());
        self.search.running = Some((found, cancel));
    }

    pub fn pump_search(&mut self) -> bool {
        let search = &mut self.search;
        for taken in 0..BATCH {
            let Some((found, _)) = &search.running else {
                return taken > 0;
            };
            match found.try_recv() {
                Ok(Found::File(file)) => {
                    search.files.push(file);
                    search.add_rows(search.files.len() - 1);
                }
                Ok(Found::Done { skipped, cut }) => {
                    (search.skipped, search.cut) = (skipped, cut);
                    search.running = None;
                    return true;
                }
                Err(TryRecvError::Empty) => return taken > 0,
                Err(TryRecvError::Disconnected) => {
                    search.running = None;
                    search.partial = true;
                    return true;
                }
            }
        }
        // The rest needs another poll, and an idle window has none.
        self.wake_handle()();
        true
    }

    /// Replaces the match in the selected row.
    pub fn replace_match(&mut self) {
        let search = &self.search;
        if !search.can_replace() {
            return;
        }
        if let Some(&Node::Hit { file, hit }) = search.selected() {
            let file = &search.files[file];
            let edit = search.edit(file, &file.hits[hit..=hit]);
            self.bulk_edit("Replace", vec![edit], false);
        }
    }

    /// Replaces the matches of the file in the selected row.
    pub fn replace_in_file(&mut self) {
        let search = &self.search;
        // The last file of a search that was cut may have more matches than are listed.
        if !search.can_replace() || search.cut {
            return;
        }
        if let Some(Node::File { id, .. }) = search.selected()
            && let Some(file) = search.files.iter().find(|f| f.id == *id)
        {
            let edit = search.edit(file, &file.hits);
            self.bulk_edit("Replace", vec![edit], false);
        }
    }

    /// Asks before it replaces all that was found.
    pub fn replace_in_files(&mut self) {
        let search = &self.search;
        if !search.can_replace() || search.cut {
            return;
        }
        let edits = search.files.iter().map(|f| search.edit(f, &f.hits));
        let edits = edits.collect();
        self.bulk_edit("Replace", edits, true);
        if self.search.partial
            && let Overlay::Confirm(c) = &mut self.overlay
        {
            c.message += " The search was stopped early, so other files may have more.";
        }
    }

    /// Opens the match with this row id and selects it. If the text there is another by now, only
    /// puts the caret there. Whether the file opened.
    pub fn open_hit(&mut self, id: &str) -> bool {
        let Some(&Node::Hit { file, hit }) = self.search.tree.get(id) else {
            return false;
        };
        let Some(file) = self.search.files.get(file) else {
            return false;
        };
        let (path, hit) = (file.path.clone(), file.hits[hit].clone());
        self.note_place();
        if !self.preview_for_user(&path) {
            return false;
        }
        let Some(doc) = self.active_doc() else {
            return false;
        };
        let line = doc.text.text.split('\n').nth(hit.line).unwrap_or_default();
        let matcher = self.search.matcher.as_ref();
        let there = matcher.is_some_and(|m| m.replacement(line, &hit, "").is_some());
        let at = |col| Spot {
            line: hit.line,
            col,
        };
        let end = if there { hit.end } else { hit.start };
        self.select_spots(at(hit.start), at(end), Unit::Bytes);
        true
    }

    /// Selects a range of the document in front and brings it into view.
    pub fn select_spots(&mut self, start: Spot, end: Spot, unit: Unit) {
        let Some(i) = self.active else { return };
        let edit = &mut self.docs[i].text;
        let lines = Lines::new(&edit.text);
        let (start, end) = (lines.offset(start, unit), lines.offset(end, unit));
        edit.set_selection(start, end);
        self.reveal = true;
        if matches!(self.overlay, Overlay::None) {
            self.effects.push(Effect::Focus("editor/code"));
        }
        self.effects.push(Effect::ShowMatch);
    }
}

/// A match's line as it is shown, without its indent, and where the match is in that. No place if
/// the kept start of the line ends before the match does.
fn shown(line: &str, hit: &Hit) -> (String, Option<Range<usize>>) {
    let text = match line.strip_prefix('\u{feff}') {
        // A byte order mark, no part of the text.
        Some(text) if hit.line == 0 => text,
        _ => line,
    };
    let indent = line.len() - text.trim_start().len();
    // The match may be in the indent.
    let from = indent.min(hit.start);
    let line = &line[from..];
    if line.is_empty() {
        return ("…".to_owned(), None);
    }
    let (start, end) = (hit.start - from, hit.end - from);
    let Some(found) = line.get(start..end) else {
        return (visible(line), None);
    };
    let mut out = visible(&line[..start]);
    let start = out.len();
    out += &visible(found);
    let place = start..out.len();
    (out + &visible(&line[end..]), Some(place))
}

fn toggle(
    k: &Kit,
    key: &'static str,
    sign: &'static str,
    label: &'static str,
    on: bool,
    id: &'static str,
) -> El {
    Button::new(sign)
        .variant(ButtonVariant::GhostMuted)
        .control_size(ControlSize::Small)
        .pressed(on)
        .help(label)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .preserve_focus_on_press(true)
        .label(label)
        .key(key)
}

/// The buttons for case, whole word and regular expression, given the key and the command of each.
pub fn option_toggles(o: &Query, ids: [(&'static str, &'static str); 3], k: &Kit) -> [El; 3] {
    let [case, word, regex] = ids;
    [
        toggle(k, case.0, "Aa", "Match Case", o.case, case.1),
        toggle(k, word.0, "ab", "Whole Word", o.word, word.1),
        toggle(k, regex.0, ".*", "Regular Expression", o.regex, regex.1),
    ]
}

pub fn view(s: &Ide, k: &'static Kit, _layer: &mut Vec<El>) -> El {
    let pane = col().w_full().h_full().child(side_title("Search", k));
    if s.folder.is_none() {
        let none = text("No folder open").font(k.ty.ui).color(k.c.text_muted);
        return pane.child(none.px(10.0));
    }
    let search = &s.search;
    let field = |key: &'static str, label: &'static str, edit: fn(&mut Ide) -> &mut TextEdit| {
        move |now: &TextEdit| {
            TextInput::new(now)
                .label(label)
                .placeholder(label)
                .width(None)
                .on_edit(edit)
                .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.search.run", tx))
                .build(k)
                .key(key)
        }
    };
    let (key, label, id) = if search.running() {
        ("search/stop", "Stop", "search.action.cancel")
    } else {
        ("search/run", "Search", "openide.search.run")
    };
    let run = Button::new(label)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .preserve_focus_on_press(true)
        .key(key);
    let options = [
        ("search/case", "toggleSearchCaseSensitive"),
        ("search/word", "toggleSearchWholeWord"),
        ("search/regex", "toggleSearchRegex"),
    ];
    let toggles = row()
        .w_full()
        .gap(4.0)
        .center_y()
        .children(option_toggles(&search.options, options, k))
        .child(row().grow(1.0))
        .child(toggle(
            k,
            "search/toggle-replace",
            "Replace",
            "Show the Replace field",
            search.show_replace,
            "openide.search.toggleReplace",
        ))
        .child(run);
    let ready = search.can_replace() && !s.writing();
    // Of the last file of a search that was cut only some matches may be listed.
    let whole = ready && !search.cut;
    let replace = search.show_replace.then(|| {
        let edit = field("search/replace", "Replace", |s| &mut s.search.replace);
        let all = Button::new("Replace All")
            .control_size(ControlSize::Small)
            .disabled(!whole)
            .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "search.action.replaceAll", tx))
            .build(k)
            .preserve_focus_on_press(true)
            .key("search/replace-all");
        let edit = edit(&search.replace).grow(1.0).min_w(0.0);
        row().w_full().gap(6.0).center_y().child(edit).child(all)
    });
    let shows = search.show_replace;
    let replace_button = move |row: &str, label: &'static str, command: &'static str, on: bool| {
        let id = row.to_owned();
        let button = IconButton::new(&icons::PENCIL_LINE)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label(label)
            .disabled(!on)
            .on_press(move |s: &mut Ide, tx: &mut Tx| {
                s.search.tree.select(&id);
                run_command(s, command, tx)
            });
        shows.then(|| {
            let button = button.build(k).preserve_focus_on_press(true);
            button.key(format!("search/replace/{row}"))
        })
    };
    let query = field("search/query", "Search", |s| &mut s.search.query);
    let include = field("search/include", "Files to include", |s| {
        &mut s.search.include
    });
    let exclude = field("search/exclude", "Files to exclude", |s| {
        &mut s.search.exclude
    });
    let line = |key, t: String, color| {
        text(t)
            .key(key)
            .font(k.ty.small)
            .color(color)
            .wrap_anywhere()
            .w_full()
    };
    let error = search.error.clone();
    let globs = "Globs with commas between them, such as *.rs, src. For the character [ write [[].";
    let form = col()
        .w_full()
        .px(10.0)
        .pb(8.0)
        .gap(6.0)
        .child(query(&search.query))
        .children(replace)
        .child(toggles)
        .child(include(&search.include).help(globs))
        .child(exclude(&search.exclude).help(globs))
        .children(error.map(|e| line("search/error", e, k.c.danger.fg)))
        .children(
            search
                .status()
                .map(|t| line("search/status", t, k.c.text_muted)),
        );
    // Rune's own check stops a debug build that opens a dialog over a tree without rows.
    if search.files.is_empty() {
        return pane.child(form);
    }
    let tree = Tree::new(
        |s: &Ide| &s.search.tree,
        |s: &mut Ide| &mut s.search.tree,
        Node::label,
    )
    .name("Search results")
    .row(move |node, row| match node {
        Node::File { id, count } => {
            let shown = visible(id);
            let (dir, name) = shown.rsplit_once('/').unwrap_or(("", &shown));
            let item = TreeItem::new(format!("{name}  {dir}").trim_end())
                .icon(for_file(name))
                .badge(count.to_string());
            let button = replace_button(
                row.id,
                "Replace in File",
                "search.action.replaceAllInFile",
                whole,
            );
            button.into_iter().fold(item, TreeItem::trailing)
        }
        Node::Hit { .. } => TreeItem::new(""),
    })
    // The line comes from the state, which `row` does not get.
    .row_el(move |s: &Ide, node, row, el| match *node {
        Node::Hit { file, hit } => match s.search.files.get(file) {
            Some(file) => {
                let (line, place) = shown(&file.lines[hit], &file.hits[hit]);
                el.label(line.clone())
                    .child(hit_line(line, place, k))
                    .children(replace_button(
                        row.id,
                        "Replace",
                        "search.action.replace",
                        ready,
                    ))
            }
            None => el,
        },
        Node::File { .. } => el,
    })
    .scroll_bar(true)
    .open_on_click(true)
    .on_open(|s: &mut Ide, id, tx| {
        // As in the file tree, a double click or Enter is for a tab to stay.
        if s.open_hit(id)
            && tx.press_clicks() != 1
            && let Some(i) = s.active
        {
            s.docs[i].preview = false;
        }
        s.run_effects(tx);
    })
    .build(s, k)
    .grow(1.0)
    .min_h(0.0);
    pane.child(form).child(tree)
}

fn hit_line(line: String, place: Option<Range<usize>>, k: &Kit) -> El {
    let label = text(line)
        .key("line")
        .font(k.ty.ui)
        .color(k.c.text_base)
        // Leaves nothing to the row's own label, which is empty but grows too.
        .grow(10_000.0)
        .shrink()
        .min_w(0.0)
        .truncate();
    match place {
        Some(place) => label.text_highlight(k.find_highlight(place, false)),
        None => label,
    }
}

/// Where `Effect::ShowMatch` scrolls to after `Ide::select_spots`: the selection, unseen.
pub fn reveal_mark(edit: &TextEdit) -> TextHighlight {
    let (start, end) = (edit.anchor.min(edit.focus), edit.anchor.max(edit.focus));
    let mark = if start == end {
        TextHighlight::caret(start, rune::Color::TRANSPARENT)
    } else {
        TextHighlight::new(start..end, rune::Color::TRANSPARENT)
    };
    mark.key(crate::find::CURRENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, poll_until};
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc::channel;

    fn fixture() -> Fixture {
        let f = Fixture::new(&["a.txt", "b.txt"]);
        fs::write(f.path("a.txt"), "one needle\n").unwrap();
        fs::write(f.path("b.txt"), "needle needle\n").unwrap();
        f
    }

    fn search(f: &mut Fixture, query: &str) {
        f.ide.search.query = TextEdit::new(query);
        f.run("openide.search.run");
        poll_until(&mut f.ide, |s| !s.search.running());
    }

    fn rows(f: &Fixture, id: Option<&str>) -> Vec<String> {
        f.ide.search.tree.children(id).map(str::to_owned).collect()
    }

    fn selection(f: &Fixture) -> (usize, usize) {
        let edit = &f.ide.active_doc().unwrap().text;
        (edit.anchor, edit.focus)
    }

    #[test]
    fn results_come_in_groups() {
        let mut f = fixture();
        search(&mut f, "needle");
        assert_eq!(rows(&f, None), ["a.txt", "b.txt"]);
        assert_eq!(rows(&f, Some("b.txt")), ["b.txt:0:0", "b.txt:0:7"]);
        assert_eq!(f.ide.search.status().unwrap(), "3 results in 2 files");
        // A search for nothing takes the results away.
        search(&mut f, "");
        assert!(rows(&f, None).is_empty() && f.ide.search.status().is_none());
    }

    #[test]
    fn opening_a_match_selects_it() {
        let mut f = fixture();
        search(&mut f, "needle");
        f.ide.effects.clear();
        f.ide.open_hit("a.txt:0:4");
        assert_eq!(selection(&f), (4, 10));
        assert!(f.ide.effects.contains(&Effect::Focus("editor/code")));
        assert!(f.ide.effects.contains(&Effect::ShowMatch) && f.ide.reveal);
        f.open("b.txt");
        assert!(!f.ide.reveal);
        // The row of a file opens nothing.
        f.ide.open_hit("a.txt");
        assert_eq!(f.ide.active, Some(1));
        assert!(f.ide.places_back.is_empty());
        f.ide.open_hit("a.txt:0:4");
        assert_eq!(f.ide.places_back.len(), 1);
    }

    #[test]
    fn a_double_click_on_a_match_keeps_the_tab() {
        let mut f = fixture();
        f.ide.side = Side::Search;
        search(&mut f, "needle");
        let mut rt = crate::testing::live_window(f.ide);
        rt.frame(0.3);
        crate::testing::click(&mut rt, "a.txt:0:4");
        assert!(rt.state.docs[0].is_preview());
        crate::testing::click(&mut rt, "a.txt:0:4");
        assert!(!rt.state.docs[0].is_preview());
    }

    #[test]
    fn a_match_that_moved_opens_the_line() {
        let mut f = fixture();
        search(&mut f, "needle");
        fs::write(f.path("a.txt"), "\n").unwrap();
        f.ide.open_hit("a.txt:0:4");
        assert_eq!(selection(&f), (0, 0));
        fs::write(f.path("b.txt"), "ไ").unwrap();
        f.ide.open_hit("b.txt:0:7");
        assert_eq!(selection(&f), (3, 3));
        // A file that is gone is said, and the keyboard stays.
        search(&mut f, "one");
        f.ide.remove_tab(0);
        fs::write(f.path("a.txt"), "one").unwrap();
        search(&mut f, "one");
        fs::remove_file(f.path("a.txt")).unwrap();
        f.ide.effects.clear();
        f.ide.open_hit("a.txt:0:0");
        assert!(f.ide.notice.is_some() && f.ide.effects.is_empty());
    }

    #[test]
    fn opening_a_match_keeps_unsaved_text() {
        let mut f = fixture();
        search(&mut f, "needle");
        f.open("a.txt");
        f.edit();
        f.ide.open_hit("a.txt:0:4");
        assert_eq!(f.ide.docs[0].text.text, "new one needle\n");
        assert_eq!(selection(&f), (4, 4));
    }

    #[test]
    fn unsaved_text_is_what_is_searched() {
        let mut f = fixture();
        // Windows finds the file by another case of its name.
        let name = if cfg!(windows) { "A.TXT" } else { "a.txt" };
        f.open(name);
        f.edit();
        search(&mut f, "new one");
        assert_eq!(rows(&f, Some("a.txt")), ["a.txt:0:0"]);
        assert!(f.ide.search.files[0].text.is_some());
    }

    #[test]
    fn a_bad_expression_is_said_and_runs_nothing() {
        let mut f = fixture();
        search(&mut f, "(");
        f.run("toggleSearchRegex");
        assert!(f.ide.search.error.is_some() && !f.ide.search.running());
        f.run("toggleSearchRegex");
        assert!(f.ide.search.error.is_none() && f.ide.search.running());
        f.ide.search.exclude = TextEdit::new("a{, b.txt");
        f.run("openide.search.run");
        assert!(f.ide.search.error.is_some() && !f.ide.search.running());
    }

    fn hits(id: String) -> FileHits {
        FileHits {
            path: id.clone().into(),
            id,
            stamp: (None, 0),
            hits: vec![Hit {
                line: 0,
                start: 0,
                end: 1,
            }],
            lines: vec!["x".to_owned()],
            text: None,
        }
    }

    #[test]
    fn more_than_one_poll_takes_wakes_again() {
        // Without a folder nothing else wakes.
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        let woken = Arc::new(AtomicUsize::new(0));
        let count = woken.clone();
        ide.set_waker(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let (tx, rx) = channel();
        for i in 0..450 {
            tx.send(Found::File(hits(format!("f{i}")))).ok();
        }
        drop(tx);
        ide.search.running = Some((rx, Arc::default()));
        assert!(ide.pump_search());
        assert_eq!(ide.search.files.len(), 200);
        assert_eq!(woken.load(Ordering::Relaxed), 1);
        assert!(ide.pump_search() && ide.pump_search());
        assert_eq!(ide.search.files.len(), 450);
        // The channel closed without a `Done`.
        assert!(!ide.search.running() && ide.search.partial);
    }

    #[test]
    fn another_folder_ends_the_search() {
        let mut f = fixture();
        f.ide.search.query = TextEdit::new("needle");
        f.run("openide.search.run");
        let (_, cancel) = f.ide.search.running.as_ref().unwrap();
        let cancel = cancel.clone();
        fs::create_dir(f.dir.path().join("other")).unwrap();
        f.ide.open_folder(f.dir.path().join("other"));
        crate::app::poll(&mut f.ide);
        assert!(f.ide.search.files.is_empty() && !f.ide.search.running());
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(f.ide.search.query.text, "needle");
    }

    #[test]
    fn stopping_and_starting_again_leaves_nothing_of_the_search_before() {
        let mut f = fixture();
        f.ide.search.query = TextEdit::new("one");
        f.run("openide.search.run");
        search(&mut f, "needle needle");
        assert_eq!(rows(&f, None), ["b.txt"]);
        assert!(!f.ide.search.partial);

        // One that has found something and goes on.
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        f.ide.search.clear();
        f.ide.search.ran = Some(Query::default());
        f.ide.search.running = Some((rx, cancel.clone()));
        tx.send(Found::File(hits("a.txt".to_owned()))).ok();
        assert!(f.ide.pump_search() && f.ide.search.running());
        f.run("search.action.cancel");
        assert!(!f.ide.search.running() && cancel.load(Ordering::Relaxed));
        assert_eq!(rows(&f, None), ["a.txt"]);
        assert_eq!(
            f.ide.search.status().unwrap(),
            "1 result in 1 file, stopped early"
        );
        // Stopping what has ended changes nothing.
        search(&mut f, "needle");
        f.run("search.action.cancel");
        assert!(!f.ide.search.partial);
    }

    #[test]
    fn only_what_the_screen_says_is_replaced() {
        let mut f = fixture();
        search(&mut f, "needle");
        let asks = |f: &mut Fixture| {
            f.run("search.action.replaceAll");
            let Overlay::Confirm(c) = std::mem::replace(&mut f.ide.overlay, Overlay::None) else {
                return None;
            };
            f.run("openide.confirm.cancel");
            Some(c.message)
        };
        let all = "Replace 3 places in 2 files with \"\"?";
        assert_eq!(asks(&mut f).unwrap(), all);
        // The fields say something else than what was searched for.
        for field in [
            (|s| &mut s.search.query) as fn(&mut Ide) -> &mut TextEdit,
            |s| &mut s.search.include,
            |s| &mut s.search.exclude,
        ] {
            let before = std::mem::replace(field(&mut f.ide), TextEdit::new("b.txt"));
            f.ide.search.tree.select("a.txt");
            assert_eq!(asks(&mut f), None);
            f.run("search.action.replaceAllInFile");
            f.ide.search.tree.select("a.txt:0:4");
            f.run("search.action.replace");
            assert!(!f.ide.writing());
            *field(&mut f.ide) = before;
        }
        f.ide.search.options.case = true;
        assert_eq!(asks(&mut f), None);
        f.ide.search.options.case = false;
        f.ide.search.cut = true;
        assert_eq!(asks(&mut f), None);
        // Of the last file only some matches may be listed.
        f.ide.search.tree.select("b.txt");
        f.run("search.action.replaceAllInFile");
        assert!(!f.ide.writing());
        f.ide.search.cut = false;
        // While it runs, and after it was stopped.
        f.ide.search.running = Some((channel().1, Arc::default()));
        assert_eq!(asks(&mut f), None);
        f.run("search.action.cancel");
        let partial = format!("{all} The search was stopped early, so other files may have more.");
        assert_eq!(asks(&mut f).unwrap(), partial);
    }

    #[test]
    fn replace_in_files_opens_the_field() {
        let mut f = fixture();
        f.run("workbench.action.replaceInFiles");
        assert!(f.ide.search.show_replace && f.ide.side == Side::Search);
        f.run("workbench.action.replaceInFiles");
        assert!(f.ide.search.show_replace);
        f.run("openide.search.toggleReplace");
        assert!(!f.ide.search.show_replace);
    }

    #[test]
    fn find_in_files_takes_a_selection_within_a_line() {
        let mut f = fixture();
        f.open("a.txt");
        f.ide.docs[0].text.set_selection(10, 4);
        f.run("workbench.action.findInFiles");
        assert_eq!(f.ide.search.query.text, "needle");
        assert_eq!(f.ide.side, Side::Search);
        assert_eq!(f.ide.effects, [Effect::Focus("search/query")]);
        f.ide.docs[0].text.set_selection(4, 11);
        f.run("workbench.action.findInFiles");
        assert_eq!(f.ide.search.query.text, "needle");
    }

    #[test]
    fn a_match_is_marked_only_if_it_is_shown() {
        let hit = |start, end| Hit {
            line: 0,
            start,
            end,
        };
        for (line, hit, want, place) in [
            ("  ab", hit(2, 4), "ab", Some(0..2)),
            ("\t ab", hit(1, 3), " ab", Some(0..2)),
            ("  ab", hit(3, 9), "ab", None),
            ("  ab", hit(400, 409), "ab", None),
            (" กab", hit(4, 6), "กab", Some(3..5)),
            // What does not show, or changes the order, is spelled out.
            (
                " \u{202e}a\u{202e}b\0",
                hit(4, 8),
                "<U+202E>a<U+202E>b␀",
                Some(8..17),
            ),
            ("\u{feff} ab", hit(4, 6), "ab", Some(0..2)),
            // The match is behind what is kept of the line, which is all indent.
            ("    ", hit(400, 409), "…", None),
        ] {
            assert_eq!(shown(line, &hit), (want.to_owned(), place), "{line:?}");
        }
    }

    #[test]
    fn the_status_says_what_is_missing() {
        let mut s = Search {
            ran: Some(Query::default()),
            files: vec![hits("a".to_owned())],
            cut: true,
            skipped: 2,
            ..Search::default()
        };
        assert_eq!(
            s.status().unwrap(),
            "1 result in 1 file, more than 10 000: narrow the search, 2 files skipped (binary or \
             over 5 MB)"
        );
        s.files.clear();
        s.cut = false;
        s.skipped = 0;
        assert_eq!(s.status().unwrap(), "No results");
    }

    /// Rune gives the keyboard to an editor if what has it goes, and then typing goes into a file.
    #[test]
    fn the_keyboard_stays_as_the_results_or_the_folder_go() {
        let mut f = fixture();
        f.open("a.txt");
        f.ide.side = Side::Search;
        search(&mut f, "needle");
        let mut rt = crate::testing::live_window(f.ide);
        let at = |rt: &mut rune::Runtime<Ide>, key: &'static str| {
            for _ in 0..3 {
                rt.update(|_, _| ());
                rt.frame(0.3);
            }
            rt.update(move |_, tx| {
                assert!(tx.focus_within(key), "{key}: it is at {:?}", tx.focused())
            });
        };
        rt.update(|_, tx| tx.focus("search/tree", false));
        at(&mut rt, "search/tree");
        rt.update(|s, _| s.search.query = TextEdit::new("nowhere"));
        rt.update(|s, tx| run_command(s, "openide.search.run", tx));
        at(&mut rt, "search/query");

        rt.update(|s, tx| run_command(s, "workbench.view.explorer", tx));
        at(&mut rt, "explorer/tree");
        rt.update(|s, tx| run_command(s, "workbench.action.closeFolder", tx));
        for _ in 0..3 {
            rt.update(|_, _| ());
            rt.frame(0.3);
        }
        rt.update(|s, tx| {
            assert!(
                s.folder.is_none() && tx.focused().is_none(),
                "{:?}",
                tx.focused()
            )
        });
    }
}
