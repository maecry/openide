//! Source Control: what git says of the open folder, asked for on a thread of its own.
//!
//! `Job::Status` can run programs that the folder's own git settings name, see `git.rs`. So nothing
//! sends one before `used` is set, which only `Ide::show_scm` does: the user opened the view. The jobs
//! that change something need a row or a staged file, so they come after that too. But
//! `Job::Switch`, which the user can also ask for from the status bar.

use std::fs;
use std::io::Read;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use openide_agent::workspace::Workspace;
use rune::TextEdit;
use rune_kit::diff::{DiffState, FileDiff, PreparedDiff};
use rune_kit::{GutterLineFill, Kit, TreeModel};

use crate::agent_panel::{split_hint, visible, visible_texts, was_split};
use crate::app::{Confirm, Effect, Ide, Overlay, Side, Wake};
use crate::bulk::{count, list, stamp_in};
use crate::doc::{Doc, normalise};
use crate::explorer::{self, deletable, entry};
use crate::follow::{self, Kind};
use crate::git::{self, Entry, GitError, Ran, Repo, State, Status, Switched, leads_out};
use crate::output;
use crate::save::same_file;
use crate::search::Stamp;
use crate::watch::Changes;

/// The ids of the two groups. A file's row has `staged:<path>` or `changed:<path>`.
pub const STAGED: &str = "staged";
pub const CHANGES: &str = "changes";

#[derive(Debug, PartialEq)]
pub enum Job {
    Head,
    Status,
    Diff {
        path: String,
        staged: bool,
    },
    Stage(Vec<String>),
    Unstage(Vec<String>),
    Discard(Vec<Asked>),
    Commit(String),
    Branches,
    Switch(String),
    /// Compares the text in the editor with the last commit.
    Lines {
        path: PathBuf,
        text: String,
    },
}

/// A file as it was when the user was asked whether to discard its changes.
#[derive(Debug, PartialEq)]
pub struct Asked {
    path: String,
    state: State,
    /// `None` if it is not on the disk.
    stamp: Option<Stamp>,
}

/// What the view shows for one change: a note and no diff, or a diff, with a note on it at most.
type Compared = (Option<String>, Option<PreparedDiff>);

#[allow(clippy::large_enum_variant)] // taken apart as soon as it is received
enum Done {
    Head(Option<String>),
    Status(Result<Status, GitError>),
    Diff {
        path: String,
        staged: bool,
        got: Compared,
    },
    Branches(Result<Vec<String>, GitError>),
    Lines(Vec<Mark>),
    /// A job that changes something.
    Changed {
        job: Job,
        got: Result<Rest, GitError>,
    },
}

/// The files that a job passed over.
#[derive(Default)]
struct Rest {
    left: Left,
    /// Git knows none of these. They go to the recycle bin.
    new: Vec<String>,
    /// What else there is to say.
    note: Option<String>,
}

/// Files and why each was passed over.
type Left = Vec<(String, &'static str)>;

/// Lines of the text in the editor, from 0, and what happened to them.
type Mark = (Range<usize>, Kind);

/// After an edit the text waits this long before it is compared.
const PAUSE: Duration = Duration::from_millis(300);

/// What the bars beside the lines are made of.
#[derive(Default)]
struct Bars {
    /// The document and its text that were sent last. `marks` are about that text, or until its
    /// answer comes about one before it with as many lines.
    // shortcut: they go when the number of lines changes, until the answer; shift them with the edits
    // if missed.
    path: PathBuf,
    text: String,
    marks: Vec<Mark>,
    /// The last commit may be another one since.
    stale: bool,
    /// An answer is to come. Until then no other text is sent, so no more than one is in the queue.
    waits: bool,
}

const CHANGED: &str = "Changed since the question";
const INNER: &str = "A repository inside this one is staged in the terminal";
const FOLDER: &str = "A folder is in its place: stage that in the terminal";
const LINK: &str = "It is behind a link: use the terminal";
const OLD_NAME: &str = "Its old name is not UTF-8: use the terminal";

/// One sentence or two for each reason.
fn left_alone(left: &Left) -> Option<String> {
    let mut whys: Vec<_> = left.iter().map(|(_, why)| *why).collect();
    whys.sort();
    whys.dedup();
    let said = whys.iter().map(|why| {
        let these = left.iter().filter(|(_, w)| w == why);
        let names: Vec<_> = these.map(|(path, _)| visible(path)).collect();
        format!("Left alone: {}. {why}.", list(&names))
    });
    (!left.is_empty()).then(|| said.collect::<Vec<_>>().join(" "))
}

/// Whether there is such a job in the queue, which will see what changes until it is taken out.
#[derive(Default)]
struct Waits {
    head: AtomicBool,
    status: AtomicBool,
}

impl Waits {
    fn of(&self, job: &Job) -> Option<&AtomicBool> {
        match job {
            Job::Head => Some(&self.head),
            Job::Status => Some(&self.status),
            _ => None,
        }
    }
}

/// With each answer come the gits that ran for it.
type Worker = (Sender<(Job, Repo)>, Receiver<(Vec<Ran>, Done)>);

/// A row of the tree.
pub struct Row {
    /// The place in `Status::entries`. For a group: how many files it has.
    pub entry: usize,
    pub staged: bool,
}

/// The change over the editor.
pub struct Shown {
    pub path: String,
    pub staged: bool,
    pub note: Option<String>,
}

pub struct Scm {
    pub status: Status,
    pub error: Option<String>,
    /// The branch or the short commit that is checked out.
    pub head: Option<String>,
    /// For the list of branches, or why there are none. `None` until git has said.
    pub branches: Option<Result<Vec<String>, String>>,
    bars: Bars,
    pub tree: TreeModel<Row>,
    /// The user opened the view in this folder. Before that `git status` must not run.
    pub used: bool,
    /// `status` or `error` says something.
    pub seen: bool,
    pub shown: Option<Shown>,
    /// One for good: a new one starts its `rev` over, and Rune would draw rows of the old one.
    pub diff: DiffState,
    /// For the next commit. Kept until git has made it.
    pub message: TextEdit,
    /// A job that changes something runs or waits, and this is what it does.
    pub busy: Option<&'static str>,
    /// Since when, if it is one that `Ide::writing` tells of.
    began: Option<Instant>,
    /// What the user is asked about.
    pub discarding: Vec<Asked>,
    worker: Option<Worker>,
    waits: Arc<Waits>,
}

impl Default for Scm {
    fn default() -> Scm {
        Scm {
            status: Status::default(),
            error: None,
            head: None,
            branches: None,
            bars: Bars::default(),
            tree: rows(&Status::default(), None),
            used: false,
            seen: false,
            shown: None,
            diff: DiffState::default(),
            message: TextEdit::default(),
            busy: None,
            began: None,
            discarding: Vec::new(),
            worker: None,
            waits: Arc::default(),
        }
    }
}

impl Scm {
    /// For another folder. What the worker of this one still sends goes nowhere.
    pub fn restarted(self) -> Scm {
        let mut diff = self.diff;
        diff.set_files(Vec::new());
        Scm {
            diff,
            ..Scm::default()
        }
    }

    pub fn writing(&self) -> bool {
        self.began.is_some()
    }

    /// For when the window goes: waits for the job that changes something. Each git has its limit.
    pub fn stop(&mut self) {
        if self.busy.take().is_some()
            && let Some((_, done)) = self.worker.take()
        {
            done.iter().find(|(_, d)| matches!(d, Done::Changed { .. }));
        }
    }

    /// The files of a group.
    fn group(&self, staged: bool) -> Vec<&Entry> {
        let group = if staged { STAGED } else { CHANGES };
        let rows = self.tree.children(Some(group));
        let rows = rows.filter_map(|id| self.tree.get(id));
        rows.map(|row| &self.status.entries[row.entry]).collect()
    }

    /// The file of the selected row, or all of the selected group. None if that is the other group.
    fn picked(&self, staged: bool) -> Vec<&Entry> {
        let id = self.tree.selected().next();
        let Some((id, row)) = id.and_then(|id| Some((id, self.tree.get(id)?))) else {
            return Vec::new();
        };
        match self.tree.is_branch(id) {
            _ if row.staged != staged => Vec::new(),
            true => self.group(staged),
            false => vec![&self.status.entries[row.entry]],
        }
    }

    fn send(&mut self, job: Job, repo: Repo, wake: Wake) {
        let waits = self.waits.of(&job);
        if waits.is_some_and(|w| w.swap(true, Ordering::Relaxed)) {
            return;
        }
        let waits = self.waits.clone();
        let (jobs, _) = self.worker.get_or_insert_with(|| {
            let (tx, jobs) = channel();
            let (done, rx) = channel();
            std::thread::spawn(move || {
                let wakes = wake.clone();
                // The channels close with it, which `pump_scm` has to see.
                catch_unwind(AssertUnwindSafe(|| work(jobs, done, waits, wakes))).ok();
                wake();
            });
            (tx, rx)
        });
        if jobs.send((job, repo)).is_err() {
            self.lost();
        }
    }

    /// The worker is gone, by a mistake in it. The next job starts another.
    fn lost(&mut self) {
        let error = "OpenIDE could not read what git says. Press Refresh to try again.";
        self.worker = None;
        self.waits = Arc::default();
        (self.busy, self.began) = (None, None);
        // The same text is not sent again: it may be what ended the worker.
        self.bars.waits = false;
        self.branches.get_or_insert(Err(error.into()));
        self.seen = true;
        self.error = Some(error.into());
        if let Some(shown) = &mut self.shown {
            shown.note.get_or_insert(error.into());
        }
    }
}

fn work(
    jobs: Receiver<(Job, Repo)>,
    done: Sender<(Vec<Ran>, Done)>,
    waits: Arc<Waits>,
    wake: Wake,
) {
    // What the last status said, for the diffs.
    let mut entries: Vec<Entry> = Vec::new();
    while let Ok((job, repo)) = jobs.recv() {
        if let Some(waits) = waits.of(&job) {
            waits.store(false, Ordering::Relaxed);
        }
        // The user asks for nothing by typing, and there would be one after another.
        let quiet = matches!(job, Job::Lines { .. });
        let (result, mut ran) = git::noted(|| match job {
            Job::Head => Done::Head(git::head(&repo)),
            Job::Status => {
                let got = git::status(&repo);
                entries = got.as_ref().map_or(Vec::new(), |s| s.entries.clone());
                Done::Status(got)
            }
            Job::Diff { path, staged } => {
                let entry = entry_of(&entries, &path, staged);
                let got = compare(&repo, &path, staged, entry).unwrap_or_else(|e| (Some(e), None));
                Done::Diff { path, staged, got }
            }
            Job::Branches => Done::Branches(git::branches(&repo)),
            Job::Lines { path, text } => {
                Done::Lines(changed_lines(&repo, &path, &text).unwrap_or_default())
            }
            job => {
                let got = change(&repo, &job);
                Done::Changed { job, got }
            }
        });
        if quiet {
            ran.clear();
        }
        if done.send((ran, result)).is_err() {
            return;
        }
        wake();
    }
}

/// The entry of a file in this group. One that is no longer tracked has another in the other group.
fn entry_of<'a>(entries: &'a [Entry], path: &str, staged: bool) -> Option<&'a Entry> {
    let has = |e: &Entry| if staged { e.staged } else { e.unstaged }.is_some();
    entries.iter().find(|e| e.path == path && has(e))
}

fn change(repo: &Repo, job: &Job) -> Result<Rest, GitError> {
    let mut rest = Rest::default();
    match job {
        Job::Stage(paths) => {
            let mut go = Vec::new();
            for path in paths {
                let at = repo.root.join(path);
                let meta = |p: &Path| p.symlink_metadata();
                // First, as a name may be a place on another computer.
                let why = if leads_out(&repo.root, path) {
                    LINK
                // For a folder git takes all that is in it, or the commit of a submodule.
                } else if !meta(&at).is_ok_and(|m| m.is_dir()) {
                    go.push(path.clone());
                    continue;
                } else if meta(&at.join(".git")).is_ok() {
                    INNER
                } else {
                    FOLDER
                };
                rest.left.push((path.clone(), why));
            }
            git::stage(repo, &go)?;
        }
        Job::Unstage(paths) => git::unstage(repo, paths)?,
        Job::Discard(files) => {
            let now = git::status(repo)?.entries;
            git::discard(repo, || {
                let mut go = Vec::new();
                for Asked { path, state, stamp } in files {
                    let same = |e: &Entry| e.path == *path && e.unstaged == Some(*state);
                    if !now.iter().any(same)
                        || !replaceable(&repo.root, path, *state)
                        || stamp_at(&repo.root, path) != *stamp
                    {
                        rest.left.push((path.clone(), CHANGED));
                    } else if *state == State::Untracked {
                        rest.new.push(path.clone());
                    } else {
                        go.push(path.clone());
                    }
                }
                go
            })?;
        }
        Job::Commit(message) => git::commit(repo, message)?,
        Job::Switch(name) => rest.note = switched(name, git::switch(repo, name)?),
        Job::Head | Job::Status | Job::Diff { .. } | Job::Branches | Job::Lines { .. } => {}
    }
    Ok(rest)
}

/// `None` if nothing but the switch happened, which can be seen.
fn switched(name: &str, got: Switched) -> Option<String> {
    let done = match got.hook_failed {
        true => SWITCHED.to_owned(),
        false => format!("Switched to {}.", visible(name)),
    };
    match got.left {
        Some(id) => Some(format!(
            "{done} The commits up to {id} are on no branch now."
        )),
        None => got.hook_failed.then_some(done),
    }
}

fn lines(text: &str) -> usize {
    text.matches('\n').count()
}

/// Where `text` differs from the file in the last commit. `None` if that has no such text.
fn changed_lines(repo: &Repo, path: &Path, text: &str) -> Option<Vec<Mark>> {
    let path = explorer::id_of(path.strip_prefix(&repo.root).ok()?);
    let before = git::blob(repo, "HEAD", &path).ok()??;
    // Of one with a NUL in it Rune makes no diff.
    Some(follow::marks(&normalise(&before).0, text))
}

/// Only for a path that is `replaceable`: another may be a place on another computer.
fn stamp_at(root: &Path, path: &str) -> Option<Stamp> {
    let meta = root.join(path).symlink_metadata().ok()?;
    Some(stamp_in(&meta))
}

/// Whether discarding this change loses that change and nothing else. Git deletes a file in the
/// place of a folder and a folder with all that is in it, and empties a file that was only announced
/// with `add -N`. Links are left to the terminal.
fn replaceable(root: &Path, path: &str, state: State) -> bool {
    let meta = |p: &Path| root.join(p).symlink_metadata().ok();
    let mut above = Path::new(path).ancestors().skip(1);
    if leads_out(root, path) || above.any(|p| meta(p).is_some_and(|m| !m.is_dir())) {
        return false;
    }
    let file = meta(Path::new(path));
    match state {
        State::Added | State::Renamed | State::Conflict => false,
        State::Deleted => file.is_none(),
        State::Untracked | State::Modified | State::TypeChanged => {
            file.is_some_and(|m| m.is_file())
        }
    }
}

/// The rows for `status`. A group is open unless it was closed in `old`, and the selected row stays
/// selected. A `TreeModel` cannot drop a row, so this is always a new one.
fn rows(status: &Status, old: Option<&TreeModel<Row>>) -> TreeModel<Row> {
    let mut tree = TreeModel::new().key("scm/tree");
    for (group, prefix, staged) in [(STAGED, "staged:", true), (CHANGES, "changed:", false)] {
        let has = |e: &Entry| if staged { e.staged } else { e.unstaged }.is_some();
        let entries = status.entries.iter().enumerate();
        let entries: Vec<_> = entries.filter(|(_, e)| has(e)).collect();
        if entries.is_empty() {
            continue;
        }
        let count = entries.len();
        let row = |entry| Row { entry, staged };
        tree.insert_branch(None, group, row(count));
        for (i, e) in entries {
            tree.insert(Some(group), format!("{prefix}{}", e.path), row(i));
        }
        let closed = old.is_some_and(|old| old.contains(group) && !old.is_expanded(group));
        tree.set_expanded(group, !closed);
    }
    if let Some(id) = old.and_then(|old| old.selected().next())
        && tree.contains(id)
    {
        tree.select(id);
    }
    tree
}

pub fn said(e: GitError) -> String {
    match e {
        GitError::Missing => "Git is not installed.".into(),
        GitError::NoRepository => "This folder is not in a git repository.".into(),
        GitError::Timeout => "Git took too long to answer.".into(),
        GitError::TooLong => "There are too many changes to show.".into(),
        GitError::NotText => "Git did not answer with UTF-8 text.".into(),
        GitError::Failed(said) if said.trim().is_empty() => "Git failed without saying why.".into(),
        GitError::Failed(said) => said,
        GitError::HookStopped => "Committed, but a hook took too long and was stopped.".into(),
    }
}

const SWITCHED: &str =
    "Switched, but the hook that ran after it (post-checkout) failed or took too long.";
const MIXED: &str = "Some files may already be those of the other branch: \
    look at Source Control before you commit.";
const TOO_LARGE: &str = "The file is larger than 512 kB, so its changes are not shown.";
const BINARY: &str = "This is a binary file, so its changes are not shown.";

fn blob(repo: &Repo, rev: &str, path: &str) -> Result<String, String> {
    match git::blob(repo, rev, path) {
        Ok(text) => Ok(text.unwrap_or_default()),
        Err(GitError::TooLong) => Err(TOO_LARGE.into()),
        Err(GitError::NotText) => Err(BINARY.into()),
        Err(e @ GitError::Failed(_)) => Err(format!("The changes cannot be shown: {}", said(e))),
        Err(e) => Err(said(e)),
    }
}

/// What the file holds now, "" if it is gone. `path` comes from git and may say anything.
fn on_disk(root: &Path, path: &str) -> Result<String, String> {
    let failed = |e: String| format!("The file cannot be read: {}", visible(&e));
    let ws = Workspace::new(root).map_err(|e| failed(e.to_string()))?;
    // Refuses what leads out of the folder.
    let real = ws.resolve_new(path).map_err(failed)?;
    let Ok(meta) = ws.root().join(path).symlink_metadata() else {
        return Ok(String::new());
    };
    if meta.is_symlink() {
        return Err("This is a link, so its changes are not shown.".into());
    }
    // The file is gone: a folder took its place.
    if meta.is_dir() {
        return Ok(String::new());
    }
    if !meta.is_file() {
        return Err("This is no file.".into());
    }
    let mut bytes = Vec::new();
    let max = git::BLOB.bytes as u64 + 1;
    fs::File::open(real)
        .and_then(|file| file.take(max).read_to_end(&mut bytes))
        .map_err(|e| failed(e.to_string()))?;
    if bytes.len() as u64 == max {
        return Err(TOO_LARGE.into());
    }
    String::from_utf8(bytes).map_err(|_| BINARY.into())
}

/// The change of `path`, or why there is no diff of it.
fn compare(
    repo: &Repo,
    path: &str,
    staged: bool,
    entry: Option<&Entry>,
) -> Result<Compared, String> {
    let state = entry.and_then(|e| if staged { e.staged } else { e.unstaged });
    let renamed = entry.filter(|_| state == Some(State::Renamed));
    let from = renamed.and_then(|e| e.from.as_deref()).unwrap_or(path);
    let plain = |p: &str| {
        let mut parts = Path::new(p).components();
        parts.all(|c| matches!(c, Component::Normal(_)))
    };
    if !plain(path) || !plain(from) {
        return Err("The file is outside the open folder.".into());
    }
    // Not each folder: one can take the place of a file.
    let inner = repo.root.join(path).join(".git");
    if inner.symlink_metadata().is_ok() {
        return Err("This is another repository, so its changes are not shown.".into());
    }
    let after = match staged {
        true => blob(repo, "", path)?,
        false => on_disk(&repo.root, path)?,
    };
    let before = match (staged, state) {
        (_, Some(State::Untracked)) => String::new(),
        (true, _) => blob(repo, "HEAD", from)?,
        // The index has no single text of it. This is the one of the branch that is checked out.
        (false, Some(State::Conflict)) => blob(repo, ":2", path)?,
        (false, _) => blob(repo, "", from)?,
    };
    // As `Doc::open` tells one.
    let binary = |t: &String| t.bytes().take(8 * 1024).any(|b| b == 0);
    if binary(&before) || binary(&after) {
        return Err(BINARY.into());
    }
    let [old, new] = [&before, &after].map(|t| normalise(t).0);
    if old == new {
        return Err(match before == after {
            true => "The text is the same.".into(),
            false => "Only the line endings differ.".into(),
        });
    }
    let [old, new] = visible_texts(&old, &new);
    let split = was_split(&old) || was_split(&new);
    let diff = FileDiff::from_texts(visible(path), &old, &new);
    let note = split.then(|| split_hint(true).trim().to_owned());
    Ok((note, Some(PreparedDiff::new(vec![diff]))))
}

impl Ide {
    /// Has git do this in the open folder, with the providers' keys as they are named now.
    fn send_scm(&mut self, job: Job) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let repo = Repo {
            root,
            scrub_env: self.key_envs(),
        };
        let wake = self.wake_handle();
        self.scm.send(job, repo, wake);
    }

    /// Opens the view. From here on git may look for changes in this folder.
    pub fn show_scm(&mut self) {
        self.scm.used = true;
        self.go_to_side(Side::Scm);
        self.refresh_scm();
    }

    pub fn refresh_scm(&mut self) {
        self.send_scm(Job::Head);
        self.refresh_status();
    }

    fn refresh_status(&mut self) {
        if self.scm.used {
            self.send_scm(Job::Status);
        }
    }

    /// The watcher told of these.
    pub fn scm_batch(&mut self, batch: &Changes) {
        if batch.git || batch.all {
            self.refresh_scm();
        } else {
            self.refresh_status();
        }
    }

    pub fn pump_scm(&mut self) -> bool {
        let mut hit = false;
        while let Some((_, rx)) = &self.scm.worker {
            let (ran, done) = match rx.try_recv() {
                Ok(done) => done,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.job_ended();
                    self.scm.lost();
                    return true;
                }
            };
            hit = true;
            let log = self.output.log(output::GIT);
            for Ran { command, error } in ran {
                log.push(&command, false);
                if let Some(error) = error {
                    log.push(&error, true);
                }
            }
            let scm = &mut self.scm;
            match done {
                Done::Head(head) => {
                    scm.head = head;
                    scm.bars.stale = true;
                }
                Done::Branches(got) => {
                    scm.branches = Some(got.map_err(said));
                    if matches!(self.overlay, Overlay::Branches(_)) {
                        self.fill_picker();
                    }
                }
                Done::Lines(marks) => {
                    scm.bars.marks = marks;
                    scm.bars.waits = false;
                }
                Done::Status(got) => {
                    scm.seen = true;
                    let (status, error) = match got {
                        Ok(status) => (status, None),
                        Err(e) => (Status::default(), Some(said(e))),
                    };
                    scm.error = error;
                    if status != scm.status {
                        scm.tree = rows(&status, Some(&scm.tree));
                        scm.status = status;
                        // It is about a row that may be gone, and holds back all keys.
                        if self.side == Side::Scm {
                            self.menu = None;
                        }
                    }
                    // What is on screen may be out of date too.
                    if let Some(Shown { path, staged, .. }) = &scm.shown {
                        let (path, staged) = (path.clone(), *staged);
                        self.send_scm(Job::Diff { path, staged });
                    }
                }
                Done::Changed { job, got } => self.changed(job, got),
                Done::Diff { path, staged, got } => {
                    let Some(shown) = &mut scm.shown else {
                        continue;
                    };
                    if shown.path != path || shown.staged != staged {
                        continue;
                    }
                    let (note, diff) = got;
                    shown.note = note;
                    match diff {
                        // The same again would lose the place.
                        Some(diff) if diff.files() == scm.diff.files() => {}
                        Some(diff) => {
                            scm.diff.adopt_prepared(diff);
                            scm.diff.set_wrap(self.cfg.editor.word_wrap);
                        }
                        None => scm.diff.set_files(Vec::new()),
                    }
                }
            }
        }
        hit
    }

    /// Sends a job that changes something. `what` it does is on the button meanwhile.
    fn send_change(&mut self, what: &'static str, job: Job) {
        self.notice = None;
        self.scm.busy = Some(what);
        // A commit may take minutes, in which an agent's work must show.
        self.scm.began = (!matches!(job, Job::Commit(_))).then(Instant::now);
        self.send_scm(job);
    }

    /// One job at a time, also of those that others do.
    fn refuse_change(&mut self) -> bool {
        self.refuse_writing() || self.refuse_unfinished()
    }

    /// However it ended.
    fn job_ended(&mut self) {
        self.scm.busy = None;
        if let Some(began) = self.scm.began.take() {
            self.follow.waited_since(began);
        }
    }

    fn changed(&mut self, job: Job, got: Result<Rest, GitError>) {
        self.job_ended();
        let what = match &job {
            Job::Stage(_) => "stage",
            Job::Unstage(_) => "unstage",
            Job::Discard(files) => {
                for path in self.disk_paths(files) {
                    self.follow.own(&path);
                }
                "discard"
            }
            Job::Switch(_) => {
                if let Some(root) = &self.folder {
                    self.follow.own(root);
                }
                self.stale_folders.extend(explorer::folders(&self.files));
                self.list_files_again();
                "switch"
            }
            _ => "commit",
        };
        // A hook may have written too.
        self.reload_clean_docs();
        // The watcher does not see each `.git`.
        self.refresh_scm();
        let mut rest = match got {
            Ok(rest) => rest,
            Err(GitError::HookStopped) => {
                self.notice = Some(said(GitError::HookStopped));
                Rest::default()
            }
            Err(GitError::Timeout) => {
                let lock = "If git now says index.lock exists, delete .git/index.lock.";
                self.notice = Some(format!(
                    "Could not {what}: Git took too long and was stopped. {lock}"
                ));
                self.also_say(matches!(job, Job::Switch(_)).then(|| MIXED.to_owned()));
                return;
            }
            Err(e) => {
                self.notice = Some(format!("Could not {what}: {}", said(e)));
                // Where a hook says why.
                return self.effects.push(Effect::ShowNoticeEnd);
            }
        };
        for path in rest.new {
            match self.trashable(&path) {
                Some(real) => self.effects.push(Effect::Trash(real)),
                None => rest.left.push((path, CHANGED)),
            }
        }
        // Not what was typed since.
        if let Job::Commit(message) = &job
            && self.scm.message.text == *message
        {
            self.scm.message = TextEdit::default();
        }
        self.also_say(left_alone(&rest.left));
        self.also_say(rest.note);
    }

    /// Adds to the notice, which may tell what was left out as the job was sent.
    fn also_say(&mut self, more: Option<String>) {
        if let Some(more) = more {
            let before = self.notice.take().map_or(String::new(), |n| n + " ");
            self.notice = Some(before + &more);
        }
    }

    fn disk_paths(&self, files: &[Asked]) -> Vec<PathBuf> {
        let root = self.folder.iter();
        root.flat_map(|root| files.iter().map(|f| root.join(&f.path)))
            .collect()
    }

    /// The real path of an untracked file, if it may still go to the recycle bin.
    fn trashable(&self, path: &str) -> Option<PathBuf> {
        let ws = Workspace::new(self.folder.as_ref()?).ok()?;
        let real = entry(&ws, path).and_then(deletable).ok()?;
        let unsaved = |d: &Doc| d.dirty() && same_file(&d.path, &real);
        (real.is_file() && !self.docs.iter().any(unsaved)).then_some(real)
    }

    /// Stages files, a renamed one with its old name: else its deletion stays out of the commit.
    /// `all`: the user did not name each, so conflicts stay: staging one says that it is resolved.
    fn stage(&mut self, files: Vec<Entry>, all: bool) {
        let mut paths = Vec::new();
        let mut other = None;
        let mut conflicts = Vec::new();
        for e in files {
            if all && e.unstaged == Some(State::Conflict) {
                conflicts.push(visible(&e.path));
                continue;
            }
            if e.path.ends_with('/') {
                other = Some(visible(&e.path));
                continue;
            }
            // If the renaming is staged, git knows the old name no more, and refuses it.
            paths.extend(e.from.filter(|_| e.unstaged == Some(State::Renamed)));
            paths.push(e.path);
        }
        match other {
            Some(other) if paths.is_empty() => {
                let why = "is another repository. Stage it in the terminal.";
                self.notice = Some(format!("{other} {why}"));
            }
            _ if paths.is_empty() => {}
            _ => self.send_change("Staging", Job::Stage(paths)),
        }
        if !conflicts.is_empty() {
            let (which, is) = match conflicts.len() {
                1 => ("it", "it is"),
                _ => ("each", "they are"),
            };
            self.notice = Some(format!(
                "Left alone, in conflict: {}. Stage {which} by its own button once {is} resolved.",
                list(&conflicts)
            ));
        }
    }

    /// Unstages files, a renamed one with its old name: else the next commit deletes that.
    fn unstage(&mut self, files: Vec<Entry>) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let (mut paths, mut left) = (Vec::new(), Left::new());
        for e in files {
            let renamed = e.staged == Some(State::Renamed);
            let from = e.from.filter(|_| renamed);
            if renamed && from.is_none() {
                left.push((e.path, OLD_NAME));
            } else if from.iter().chain([&e.path]).any(|p| leads_out(&root, p)) {
                left.push((e.path, LINK));
            } else {
                paths.extend(from);
                paths.push(e.path);
            }
        }
        if !paths.is_empty() {
            self.send_change("Unstaging", Job::Unstage(paths));
        }
        if !left.is_empty() {
            self.notice = left_alone(&left);
        }
    }

    pub fn stage_row(&mut self) {
        if !self.refuse_change() {
            let tree = &self.scm.tree;
            let all = tree.selected().any(|id| tree.is_branch(id));
            self.stage(self.scm.picked(false).into_iter().cloned().collect(), all);
        }
    }

    pub fn unstage_row(&mut self) {
        if !self.refuse_change() {
            self.unstage(self.scm.picked(true).into_iter().cloned().collect());
        }
    }

    /// Whether git has said what there is. Else opens the view, for a command from outside it.
    fn knows_changes(&mut self) -> bool {
        if !self.scm.seen {
            self.show_scm();
        }
        self.scm.seen
    }

    pub fn stage_all(&mut self) {
        if !self.knows_changes() || self.refuse_change() {
            return;
        }
        let files: Vec<_> = self.scm.group(false).into_iter().cloned().collect();
        if files.is_empty() {
            self.notice = Some("There is nothing to stage.".to_owned());
        }
        self.stage(files, true);
    }

    pub fn unstage_all(&mut self) {
        if !self.knows_changes() || self.refuse_change() {
            return;
        }
        let files: Vec<_> = self.scm.group(true).into_iter().cloned().collect();
        if files.is_empty() {
            self.notice = Some("Nothing in this folder is staged.".to_owned());
        }
        self.unstage(files);
    }

    /// Commits what is staged.
    pub fn commit(&mut self) {
        if !self.knows_changes() || self.refuse_change() {
            return;
        }
        let status = &self.scm.status;
        // Those that are not listed may be staged.
        let staged = status.more > 0 || status.entries.iter().any(|e| e.staged.is_some());
        let message = &self.scm.message.text;
        if !staged {
            let why = "Nothing in this folder is staged. Stage a change first.";
            self.notice = Some(why.to_owned());
        } else if message.trim().is_empty() {
            self.notice = Some("Write a message for the commit first.".to_owned());
        } else {
            self.send_change("Committing", Job::Commit(message.clone()));
        }
    }

    /// Opens the list of branches, which git has yet to say.
    pub fn pick_branch(&mut self) {
        if self.folder.is_some() {
            self.scm.branches = None;
            self.show_picker(Overlay::Branches);
            self.send_scm(Job::Branches);
        }
    }

    /// `name` comes from the list. Unsaved documents stay as they are.
    pub fn switch_branch(&mut self, name: &str) {
        if !self.refuse_change() {
            self.send_change("Switching", Job::Switch(name.to_owned()));
        }
    }

    /// Has the document in front compared with the last commit, if that has yet to be done and its
    /// text is not being typed in. When to call this again.
    pub fn compare_lines(&mut self, now: Instant) -> Option<Instant> {
        let doc = self.active_doc()?;
        let (text, bars) = (&doc.text.text, &self.scm.bars);
        let fits = text.len() <= git::BLOB.bytes && self.is_inside(&doc.path);
        if !fits || bars.waits || self.scm.head.is_none() {
            return None;
        }
        let same_doc = bars.path == doc.path;
        let same = same_doc && bars.text == *text;
        if same && !bars.stale {
            return None;
        }
        let at = doc.edited.map(|at| at + PAUSE).filter(|at| *at > now);
        if same_doc && at.is_some() {
            return at;
        }
        let (path, text) = (doc.path.clone(), text.clone());
        let bars = &mut self.scm.bars;
        if !same {
            if !same_doc || lines(&bars.text) != lines(&text) {
                bars.marks.clear();
            }
            (bars.path, bars.text) = (path.clone(), text.clone());
        }
        (bars.stale, bars.waits) = (false, true);
        self.send_scm(Job::Lines { path, text });
        None
    }

    /// What an agent changed, else what differs from the last commit. Those stay until
    /// the next answer while the user types within a line, and go if the number of lines changed.
    fn marks_of(&self, doc: &Doc) -> &[Mark] {
        let agents = follow::marks_of(self, doc);
        if !agents.is_empty() {
            return agents;
        }
        let bars = &self.scm.bars;
        let text = &doc.text.text;
        // A larger text gets no other answer.
        let fits = bars.path == doc.path
            && text.len() <= git::BLOB.bytes
            && lines(&bars.text) == lines(text);
        match fits && self.scm.head.is_some() {
            true => &bars.marks,
            false => &[],
        }
    }

    /// The first of these files that has unsaved edits, as a notice.
    fn unsaved(&self, files: &[Asked]) -> Option<String> {
        let paths = self.disk_paths(files);
        let dirty: Vec<_> = self.docs.iter().filter(|d| d.dirty()).collect();
        let is_open = |p: &PathBuf| dirty.iter().any(|d| same_file(&d.path, p));
        let i = paths.iter().position(is_open)?;
        Some(format!("Save or close {} first.", visible(&files[i].path)))
    }

    /// Asks whether to discard the changes that are not staged.
    pub fn ask_discard(&mut self) {
        if self.refuse_change() {
            return;
        }
        let Some(root) = self.folder.clone() else {
            return;
        };
        let picked = self.scm.picked(false);
        let one = picked.len() == 1;
        if let Some(e) = picked.iter().find(|e| e.unstaged == Some(State::Conflict)) {
            let which = match one {
                true => String::new(),
                false => format!("{} has a conflict. ", visible(&e.path)),
            };
            self.notice = Some(format!("{which}Resolve it in the terminal."));
            return;
        }
        let (mut files, mut left) = (Vec::new(), Vec::new());
        for e in picked {
            let Some(state) = e.unstaged else { continue };
            if !replaceable(&root, &e.path, state) {
                left.push(visible(&e.path));
                continue;
            }
            files.push(Asked {
                stamp: stamp_at(&root, &e.path),
                path: e.path.clone(),
                state,
            });
        }
        if let Some(why) = self.unsaved(&files) {
            self.notice = Some(why);
            return;
        }
        if files.is_empty() {
            if !left.is_empty() {
                let left = list(&left);
                self.notice = Some(format!("Discard this in the terminal: {left}."));
            }
            return;
        }
        let new = files.iter().filter(|f| f.state == State::Untracked).count();
        let tracked = files.len() - new;
        let what = |n| match one {
            true => visible(&files[0].path),
            false => count(n, "file"),
        };
        let mut message = match tracked {
            0 => format!("Move {} to the recycle bin?", what(new)),
            n => format!(
                "Discard the changes in {}? They cannot be brought back.",
                what(n)
            ),
        };
        if tracked > 0 && new > 0 {
            let go = if new == 1 { "goes" } else { "go" };
            message += &format!(" {} {go} to the recycle bin.", count(new, "new file"));
        }
        if !left.is_empty() {
            message += &format!(" Left alone: {}.", list(&left));
        }
        let button = if tracked == 0 { "Delete" } else { "Discard" };
        self.overlay = Overlay::Confirm(Confirm {
            message,
            buttons: vec![
                (button, "openide.git.confirmDiscard"),
                ("Cancel", "openide.confirm.cancel"),
            ],
            focus: "scm/tree",
        });
        // On the answer that changes nothing; Rune would take the cross in the corner.
        self.effects
            .push(Effect::Focus("confirm/openide.confirm.cancel"));
        self.scm.discarding = files;
    }

    pub fn confirm_discard(&mut self) {
        let files = std::mem::take(&mut self.scm.discarding);
        if files.is_empty() || self.refuse_change() {
            return;
        }
        if let Some(why) = self.unsaved(&files) {
            self.notice = Some(why);
            return;
        }
        for path in self.disk_paths(&files) {
            self.follow.own(&path);
        }
        self.send_change("Discarding", Job::Discard(files));
    }

    /// Shows the change of the row with this id over the editor. The keyboard stays where it is.
    pub fn open_change(&mut self, id: &str) {
        let scm = &mut self.scm;
        if scm.tree.is_branch(id) {
            return;
        }
        let Some(&Row { entry, staged }) = scm.tree.get(id) else {
            return;
        };
        let path = scm.status.entries[entry].path.clone();
        let again = |s: &Shown| s.path == path && s.staged == staged;
        if !scm.shown.as_ref().is_some_and(again) {
            scm.diff.set_files(Vec::new());
            scm.shown = Some(Shown {
                path: path.clone(),
                staged,
                note: None,
            });
        }
        // Else the editor would take the keyboard as it comes back.
        self.unfocus_docs();
        self.send_scm(Job::Diff { path, staged });
    }

    /// For Enter and a click, which select the row.
    pub fn open_selected_change(&mut self) {
        let id = self.scm.tree.selected().next().map(str::to_owned);
        if let Some(id) = id {
            self.open_change(&id);
        }
    }

    pub fn close_change(&mut self) {
        if self.scm.shown.take().is_some() {
            self.effects.push(Effect::Focus(self.keyboard));
        }
    }

    /// Opens the file of the change on screen.
    pub fn open_changed_file(&mut self) {
        let (Some(shown), Some(root)) = (&self.scm.shown, &self.folder) else {
            return;
        };
        let ws = Workspace::new(root).map_err(|e| e.to_string());
        // Refuses what leads out of the folder.
        match ws.and_then(|ws| ws.resolve(&shown.path)) {
            Ok(path) => {
                self.open_for_user(&path);
            }
            Err(e) => self.notice = Some(format!("Could not open the file: {}", visible(&e))),
        }
    }
}

/// The bars beside the changed lines.
pub fn gutter(s: &Ide, doc: &Doc, k: &Kit) -> Vec<GutterLineFill> {
    follow::bars(s.marks_of(doc), &doc.text.text, k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{on_key, poll};
    use crate::bulk::{BUSY, COMMITTING};
    use crate::commands::{Commands, Place};
    use crate::testing::{self, click, git, place, poll_until, window};
    use openide_agent::config::Provider;
    use rune::{Key, KeyEvent, Mods};
    use tempfile::TempDir;

    struct Fix {
        dir: TempDir,
        repo: Repo,
        ide: Ide,
        _cfg: TempDir,
    }

    /// A repository with `a.txt` and `b.txt` committed, open in the app. `None` without git.
    fn fixture() -> Option<Fix> {
        let (dir, repo) = testing::repo()?;
        for f in ["a.txt", "b.txt"] {
            fs::write(dir.path().join(f), "one\ntwo\n").unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "one"]);
        let cfg = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(cfg.path().join("config.json"));
        ide.open_folder(dir.path().to_owned());
        Some(Fix {
            dir,
            repo,
            ide,
            _cfg: cfg,
        })
    }

    impl Fix {
        fn write(&self, name: &str, text: impl AsRef<[u8]>) {
            fs::write(self.dir.path().join(name), text).unwrap();
        }

        fn run(&mut self, id: &str) {
            assert!(Commands::run(&mut self.ide, id));
        }

        /// Opens the view, and waits until it has these rows.
        fn show(&mut self, want: &[&str]) {
            self.run("workbench.view.scm");
            self.wait(want);
        }

        fn wait(&mut self, want: &[&str]) {
            poll_until(&mut self.ide, |s| s.scm.seen && ids(s) == want);
        }

        /// Opens a change and waits for what there is to see: the note, and whether there is a diff.
        fn open(&mut self, id: &str) -> (Option<String>, bool) {
            self.ide.open_change(id);
            let there = |s: &Ide| !s.scm.diff.files().is_empty();
            poll_until(&mut self.ide, |s| {
                there(s) || s.scm.shown.as_ref().unwrap().note.is_some()
            });
            let shown = self.ide.scm.shown.as_ref().unwrap();
            (shown.note.clone(), there(&self.ide))
        }

        fn lines(&self) -> Vec<String> {
            let hunks = self.ide.scm.diff.files().iter().flat_map(|f| &f.hunks);
            let lines = hunks.flat_map(|h| &h.lines);
            let sign = |kind| match kind {
                rune_kit::diff::LineKind::Added => '+',
                rune_kit::diff::LineKind::Removed => '-',
                rune_kit::diff::LineKind::Context => ' ',
            };
            let shown = lines.map(|l| format!("{}{}", sign(l.kind), l.text.trim_end()));
            shown.collect()
        }
    }

    /// The files' rows.
    fn ids(s: &Ide) -> Vec<String> {
        let groups = [STAGED, CHANGES].into_iter();
        let rows = groups.flat_map(|g| s.scm.tree.children(Some(g)));
        rows.map(str::to_owned).collect()
    }

    fn poll_for(ide: &mut Ide, time: Duration) {
        let start = Instant::now();
        while start.elapsed() < time {
            poll(ide);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Has `git status` leave the file `.git/ran`, as a repository from a stranger could.
    fn spy(f: &Fix) -> std::path::PathBuf {
        let clean = "echo x > .git/ran; cat";
        git(&f.repo, &["config", "filter.spy.clean", clean]);
        f.write(".gitattributes", "a.txt filter=spy\n");
        // Of the same length, so that git has to look into it.
        f.write("a.txt", "one\ntwx\n");
        f.dir.path().join(".git/ran")
    }

    #[test]
    fn status_waits_for_the_view() {
        let Some(mut f) = fixture() else { return };
        // First, as git cannot read its settings at the moment that `spy` replaces them.
        poll_until(&mut f.ide, |s| s.scm.head.as_deref() == Some("main"));
        let ran = spy(&f);
        assert!(!f.ide.scm.seen);
        // What else has git look again: the window's focus, news from the watcher, the command.
        crate::app::on_focus(&mut f.ide, true, &mut rune::Tx::default());
        f.write("new.txt", "x");
        git(&f.repo, &["branch", "other"]);
        f.run("git.refresh");
        poll_for(&mut f.ide, Duration::from_secs(1));
        assert!(f.ide.scm.status.entries.is_empty() && !f.ide.scm.seen);
        assert!(!f.ide.scm.used && !ran.exists());
        f.show(&["changed:a.txt", "changed:.gitattributes", "changed:new.txt"]);
        assert!(ran.exists());
    }

    /// The view that was open for one folder shows for the next too, but the user has not opened
    /// it there. The same goes for a view that is there from the start.
    #[test]
    fn a_view_that_is_open_already_asks_first() {
        let Some(mut f) = fixture() else { return };
        let ran = spy(&f);
        f.ide.side = Side::Scm;
        f.ide.open_folder(f.dir.path().to_owned());
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        f.write("new.txt", "x");
        poll_for(&mut f.ide, Duration::from_secs(1));
        assert!(!f.ide.scm.used && !ran.exists());
        let mut rt = window(f.ide);
        assert!(rt.find("scm/refresh").is_none());
        click(&mut rt, "scm/show");
        assert!(rt.state.scm.used);
        poll_until(&mut rt.state, |s| s.scm.seen);
        assert_eq!(ids(&rt.state).len(), 3);
        assert!(ran.exists());
    }

    #[test]
    fn a_commit_in_a_terminal_shows() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "changed\n");
        f.show(&["changed:a.txt"]);
        git(&f.repo, &["add", "."]);
        f.wait(&["staged:a.txt"]);
        git(&f.repo, &["commit", "-m", "two"]);
        f.wait(&[]);
        git(&f.repo, &["checkout", "-b", "other"]);
        poll_until(&mut f.ide, |s| s.scm.head.as_deref() == Some("other"));
    }

    #[test]
    fn a_change_is_shown_until_a_tab_comes_to_the_front() {
        let Some(mut f) = fixture() else { return };
        let (a, b) = (f.dir.path().join("a.txt"), f.dir.path().join("b.txt"));
        f.ide.open_file(&a);
        f.ide.open_file(&b);
        f.write("a.txt", "one\nchanged\n");
        f.show(&["changed:a.txt"]);
        for front in [
            (|s| s.show_tab(1)) as fn(&mut Ide),
            |s| s.show_tab(0),
            Ide::new_untitled,
            |s| s.remove_tab(s.active.unwrap()),
        ] {
            assert_eq!(f.open("changed:a.txt"), (None, true));
            assert_eq!(f.lines(), [" one", "-two", "+changed"]);
            front(&mut f.ide);
            assert!(f.ide.scm.shown.is_none());
        }
        // The group opens nothing.
        f.ide.open_change(CHANGES);
        assert!(f.ide.scm.shown.is_none());
        // Its button opens the file, here in a tab that is there.
        f.open("changed:a.txt");
        f.run("git.openFile");
        assert!(f.ide.scm.shown.is_none());
        assert_eq!(f.ide.active_doc().unwrap().text.text, "one\nchanged\n");
        // What is about the text shows it, and closing closes what is seen.
        f.open("changed:a.txt");
        f.run("actions.find");
        assert!(f.ide.scm.shown.is_none());
        f.open("changed:a.txt");
        let tabs = f.ide.docs.len();
        f.run("workbench.action.closeActiveEditor");
        assert!(f.ide.scm.shown.is_none() && f.ide.docs.len() == tabs);
        assert!(matches!(f.ide.overlay, Overlay::None));
    }

    #[test]
    fn what_changes_while_it_is_shown_shows() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\nchanged\n");
        f.show(&["changed:a.txt"]);
        f.open("changed:a.txt");
        f.write("a.txt", "one\nagain\n");
        let shows = |s: &Ide| {
            let file = &s.scm.diff.files()[0];
            file.hunks[0].lines.iter().any(|l| l.text.contains("again"))
        };
        poll_until(&mut f.ide, shows);
        git(&f.repo, &["commit", "-am", "two"]);
        poll_until(&mut f.ide, |s| s.scm.shown.as_ref().unwrap().note.is_some());
        let shown = f.ide.scm.shown.as_ref().unwrap();
        assert_eq!(shown.note.as_deref(), Some("The text is the same."));
    }

    #[test]
    fn only_the_endings_differ() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\r\ntwo\r\n");
        f.show(&["changed:a.txt"]);
        let note = Some("Only the line endings differ.".to_owned());
        assert_eq!(f.open("changed:a.txt"), (note, false));
    }

    #[test]
    fn each_kind_of_change() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\nstaged\n");
        git(&f.repo, &["add", "."]);
        f.write("a.txt", "one\nstaged\nmore\n");
        git(&f.repo, &["mv", "b.txt", "to.txt"]);
        f.write("to.txt", "one\ntwo\n");
        f.write("big.txt", "x".repeat(600_000));
        f.write("bin", b"a\0b");
        f.write("latin", b"a\xff");
        f.write("image", b"a\xff");
        git(&f.repo, &["add", "image"]);
        f.write("new.txt", "new\n");
        f.write("long.txt", "x".repeat(9000));
        fs::create_dir(f.dir.path().join("sub")).unwrap();
        let mut sub = f.repo.clone();
        sub.root = f.dir.path().join("sub");
        git(&sub, &["init"]);
        f.show(&[
            "staged:a.txt",
            "staged:image",
            "staged:to.txt",
            "changed:a.txt",
            "changed:big.txt",
            "changed:bin",
            "changed:latin",
            "changed:long.txt",
            "changed:new.txt",
            "changed:sub/",
        ]);
        assert_eq!(f.open("staged:a.txt"), (None, true));
        assert_eq!(f.lines(), [" one", "-two", "+staged"]);
        assert_eq!(f.open("changed:a.txt"), (None, true));
        assert_eq!(f.lines(), [" one", " staged", "+more"]);
        assert_eq!(f.open("changed:new.txt"), (None, true));
        assert_eq!(f.lines(), ["+new"]);
        // Against the name it had.
        let same = Some("The text is the same.".to_owned());
        assert_eq!(f.open("staged:to.txt"), (same, false));
        for (id, note) in [
            ("changed:big.txt", TOO_LARGE),
            ("changed:bin", BINARY),
            ("changed:latin", BINARY),
            ("staged:image", BINARY),
            (
                "changed:sub/",
                "This is another repository, so its changes are not shown.",
            ),
        ] {
            assert_eq!(f.open(id), (Some(note.to_owned()), false), "{id}");
        }
        let (note, diff) = f.open("changed:long.txt");
        assert!(diff && note.unwrap().starts_with("Long lines are split"));
        fs::remove_file(f.dir.path().join("a.txt")).unwrap();
        f.ide.open_change("changed:a.txt");
        let gone = |s: &Ide| s.scm.status.entries[0].unstaged == Some(State::Deleted);
        poll_until(&mut f.ide, gone);
        f.ide.scm.shown = None;
        assert_eq!(f.open("changed:a.txt"), (None, true));
        assert_eq!(f.lines(), ["-one", "-staged"]);
        // A plain folder in its place is no other repository.
        fs::create_dir(f.dir.path().join("a.txt")).unwrap();
        f.write("a.txt/x", "x");
        poll_until(&mut f.ide, |s| ids(s).contains(&"changed:a.txt/x".into()));
        f.ide.scm.shown = None;
        assert_eq!(f.open("changed:a.txt"), (None, true));
        assert_eq!(f.lines(), ["-one", "-staged"]);
    }

    #[test]
    fn no_error_is_empty() {
        for empty in ["", " \n"] {
            let why = said(GitError::Failed(empty.into()));
            assert_eq!(why, "Git failed without saying why.");
        }
        assert_eq!(said(GitError::Failed("why".into())), "why");
    }

    #[test]
    fn a_file_is_not_read_again_while_a_job_writes_it() {
        let Some(mut f) = fixture() else { return };
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.write("a.txt", "half");
        let read = |f: &mut Fix| {
            crate::app::on_focus(&mut f.ide, true, &mut rune::Tx::default());
            f.ide.docs[0].text.text.clone()
        };
        f.ide.scm.began = Some(Instant::now());
        assert_eq!(read(&mut f), "one\ntwo\n");
        f.ide.scm.began = None;
        assert_eq!(read(&mut f), "half");
    }

    #[test]
    fn a_covered_document_is_neither_told_to_the_agent_nor_described() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "changed\n");
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.show(&["changed:a.txt"]);
        assert_eq!(f.ide.agent_context(), "Open file: a.txt\n\n");
        f.open("changed:a.txt");
        assert_eq!(f.ide.agent_context(), "");
        let mut rt = window(f.ide);
        assert!(rt.find("status/place").is_none() && rt.find("status/language").is_none());
        rt.update(|s, _| s.close_change());
        rt.frame(0.3);
        assert!(rt.find("status/place").is_some());
    }

    #[test]
    fn a_worker_that_is_gone_is_said_and_replaced() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "changed\n");
        f.show(&["changed:a.txt"]);
        // Seen by the poll, with a job still in the queue.
        f.ide.scm.worker = Some((channel().0, channel().1));
        f.ide.scm.waits.status.store(true, Ordering::Relaxed);
        f.ide.scm.shown = Some(Shown {
            path: "a.txt".into(),
            staged: false,
            note: None,
        });
        assert!(f.ide.pump_scm());
        assert!(f.ide.scm.error.as_ref().unwrap().contains("Refresh"));
        assert!(f.ide.scm.shown.as_ref().unwrap().note.is_some());
        f.run("git.refresh");
        poll_until(&mut f.ide, |s| {
            s.scm.error.is_none() && !s.scm.diff.files().is_empty()
        });
        assert_eq!(ids(&f.ide), ["changed:a.txt"]);
        // Seen as a job is sent.
        f.ide.scm.worker = Some((channel().0, channel().1));
        f.ide.open_change("changed:a.txt");
        assert!(f.ide.scm.error.is_some() && f.ide.scm.worker.is_none());
    }

    #[test]
    fn a_name_that_changes_the_order_is_spelled_out_in_the_notice() {
        let Some(mut f) = fixture() else { return };
        f.write("a\u{202e}b", b"a\0b");
        f.show(&["changed:a\u{202e}b"]);
        f.open("changed:a\u{202e}b");
        f.run("git.openFile");
        let said = f.ide.notice.unwrap();
        assert_eq!(said, "Can't edit a<U+202E>b: it is a binary file");
    }

    #[test]
    fn a_path_that_leads_out_is_not_read() {
        let Some(f) = fixture() else { return };
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "secret").unwrap();
        let up = format!(
            "../{}/secret.txt",
            crate::app::name(&outside.path().canonicalize().unwrap())
        );
        // `compare` has other reasons to show no diff.
        let refused = |repo: &Repo, path: &str| {
            for staged in [true, false] {
                let why = compare(repo, path, staged, None).err();
                let want = "The file is outside the open folder.";
                assert_eq!(why.as_deref(), Some(want), "{path} {staged}");
            }
        };
        for path in [secret.to_str().unwrap(), &up, "../a.txt", "/a.txt"] {
            refused(&f.repo, path);
        }
        // Not even a file of the same repository, if it is above the open folder.
        let mut below = f.repo.clone();
        below.root = f.dir.path().join("sub");
        fs::create_dir(&below.root).unwrap();
        f.write("a.txt", "one\nstaged\n");
        git(&f.repo, &["add", "a.txt"]);
        refused(&below, "../a.txt");
        let link = f.dir.path().join("link");
        if testing::link_dir(outside.path(), &link) {
            assert!(on_disk(f.dir.path(), "link/secret.txt").is_err());
        }
        // Nor is it opened.
        let mut ide = f.ide;
        for path in [secret.to_str().unwrap(), &up, "link/secret.txt"] {
            ide.scm.shown = Some(Shown {
                path: path.to_owned(),
                staged: false,
                note: None,
            });
            ide.open_changed_file();
            assert!(ide.docs.is_empty() && ide.notice.take().is_some(), "{path}");
        }
    }

    #[test]
    fn another_folder_brings_another_repository() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "changed\n");
        f.show(&["changed:a.txt"]);
        f.open("changed:a.txt");
        // The old worker is at work as the folder changes.
        f.run("git.refresh");
        let plain = tempfile::tempdir().unwrap();
        f.ide.open_folder(plain.path().to_owned());
        let empty = |s: &Ide| {
            let scm = &s.scm;
            ids(s).is_empty() && scm.head.is_none() && scm.shown.is_none() && !scm.used
        };
        assert!(empty(&f.ide) && f.ide.scm.diff.files().is_empty());
        poll_for(&mut f.ide, Duration::from_secs(1));
        assert!(empty(&f.ide) && f.ide.scm.status == Status::default());
        f.run("workbench.view.scm");
        poll_until(&mut f.ide, |s| s.scm.seen);
        let error = f.ide.scm.error.as_deref();
        assert_eq!(error, Some("This folder is not in a git repository."));
    }

    #[test]
    fn a_new_status_keeps_the_place() {
        let entry = |path: &str, staged| Entry {
            path: path.into(),
            from: None,
            staged,
            unstaged: Some(State::Modified),
        };
        let mut status = Status {
            entries: vec![entry("a", Some(State::Added)), entry("b", None)],
            ..Status::default()
        };
        let mut tree = rows(&status, None);
        assert!(tree.is_expanded(STAGED) && tree.is_expanded(CHANGES));
        tree.set_expanded(STAGED, false);
        tree.select("changed:b");
        status.entries.insert(0, entry("0", None));
        let tree = rows(&status, Some(&tree));
        assert!(!tree.is_expanded(STAGED) && tree.is_expanded(CHANGES));
        assert!(tree.is_selected("changed:b"));
        assert_eq!(tree.get("changed:b").unwrap().entry, 2);
        status.entries.clear();
        assert!(rows(&status, Some(&tree)).is_empty());
    }

    #[test]
    fn one_job_of_a_kind_waits_at_most() {
        let mut scm = Scm::default();
        let (tx, jobs) = channel();
        scm.worker = Some((tx, channel().1));
        let repo = Repo {
            root: "x".into(),
            scrub_env: Vec::new(),
        };
        for _ in 0..3 {
            scm.send(Job::Head, repo.clone(), Arc::new(|| {}));
            scm.send(Job::Status, repo.clone(), Arc::new(|| {}));
        }
        let sent: Vec<_> = jobs.try_iter().map(|(job, _)| job).collect();
        assert_eq!(sent, [Job::Head, Job::Status]);
        // The worker took it, so what changes from now on needs another.
        scm.waits.status.store(false, Ordering::Relaxed);
        scm.send(Job::Status, repo, Arc::new(|| {}));
        assert_eq!(jobs.try_iter().count(), 1);
    }

    #[test]
    fn git_gets_no_key() {
        let Some(mut f) = fixture() else { return };
        let (tx, jobs) = channel();
        f.ide.scm.worker = Some((tx, channel().1));
        // Named only after the folder was opened.
        f.ide.cfg.providers = vec![Provider {
            name: "p".into(),
            base_url: "http://localhost".into(),
            key_env: Some("SECRET_KEY".into()),
            models: Vec::new(),
        }];
        f.run("workbench.view.scm");
        let sent: Vec<_> = jobs.try_iter().collect();
        // `Head` is not sent again while the one of opening the folder still waits.
        assert!(sent.iter().any(|(job, _)| *job == Job::Status));
        for (job, repo) in &sent {
            assert_eq!(repo.scrub_env, ["SECRET_KEY"], "{job:?}");
        }
    }

    fn press(rt: &mut rune::Runtime<Ide>, key: Key) {
        let mods = Mods::NONE;
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
    }

    #[test]
    fn typing_over_a_change_reaches_no_file() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\nchanged\n");
        f.ide.open_for_user(&f.dir.path().join("b.txt"));
        f.show(&["changed:a.txt"]);
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        rt.update(|_, tx| tx.focus("editor/code", false));
        assert_eq!(place(&mut rt), Place::Editor);
        let clean = |rt: &rune::Runtime<Ide>| !rt.state.docs.iter().any(|d| d.dirty());
        // A click leaves the keyboard in the tree.
        click(&mut rt, "changed:a.txt");
        assert!(rt.state.scm.shown.is_some());
        poll_until(&mut rt.state, |s| !s.scm.diff.files().is_empty());
        rt.update(|_, _| ());
        rt.frame(0.3);
        assert!(rt.find("scm/diff").is_some());
        let in_tree = std::cell::Cell::new(false);
        rt.update(|_, tx| in_tree.set(tx.focus_within("scm/tree")));
        assert!(in_tree.get());
        press(&mut rt, Key::Text("x".into()));
        assert!(clean(&rt));
        // Nor does the editor get it by its command, or by itself.
        rt.update(|s, tx| {
            crate::app::run_command(s, "workbench.action.focusActiveEditorGroup", tx)
        });
        rt.frame(0.3);
        press(&mut rt, Key::Text("x".into()));
        assert!(clean(&rt) && rt.state.scm.shown.is_some());
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.3);
        press(&mut rt, Key::Text("x".into()));
        assert!(clean(&rt));

        // Escape gives the keyboard back to where it was.
        let escape = |s: &mut Ide, tx: &mut rune::Tx| {
            let (key, mods) = (Key::Escape, Mods::NONE);
            assert!(on_key(s, &KeyEvent { key, mods }, tx));
        };
        rt.update(escape);
        rt.frame(0.3);
        assert!(rt.state.scm.shown.is_none() && rt.find("scm/change").is_none());
        assert_eq!(place(&mut rt), Place::Editor);
        press(&mut rt, Key::Text("x".into()));
        assert!(!clean(&rt));

        // From the tree Enter opens it, and closing it leaves the keyboard there.
        rt.update(|_, tx| tx.focus("scm/tree", false));
        rt.frame(0.3);
        press(&mut rt, Key::Enter);
        assert!(rt.state.scm.shown.is_some());
        click(&mut rt, "scm/close-diff");
        rt.frame(0.3);
        assert!(rt.state.scm.shown.is_none());
        rt.update(|_, tx| in_tree.set(tx.focus_within("scm/tree")));
        assert!(in_tree.get());
    }

    #[test]
    fn the_view_takes_the_keyboard_before_it_has_rows() {
        let Some(mut f) = fixture() else { return };
        f.ide.open_for_user(&f.dir.path().join("b.txt"));
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        rt.update(|s, tx| crate::app::run_command(s, "openide.side.scm", tx));
        assert_eq!(place(&mut rt), Place::Elsewhere);
        press(&mut rt, Key::Text("x".into()));
        assert!(!rt.state.docs[0].dirty() && rt.state.scm.used);
        // The button closes the side bar again.
        rt.update(|s, tx| crate::app::run_command(s, "openide.side.scm", tx));
        assert!(!rt.state.sidebar.is_open());
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn follow_mode_waits_while_a_change_is_open() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\nchanged\n");
        f.show(&["changed:a.txt"]);
        f.ide.follow.forced = Some(true);
        testing::sync(&mut f.ide, false);
        f.open("changed:a.txt");
        f.write("b.txt", "an agent was here\n");
        testing::sync(&mut f.ide, false);
        for _ in 0..200 {
            poll(&mut f.ide);
            f.ide.follow_step(Instant::now(), false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(f.ide.scm.shown.is_some() && f.ide.docs.is_empty());
        f.ide.close_change();
        testing::until(&mut f.ide, false, |s| s.active_doc().is_some());
    }

    #[test]
    fn no_command_changes_the_document_under_a_change() {
        let Some(mut f) = fixture() else { return };
        let b = f.dir.path().join("b.txt");
        f.ide.open_file(&b);
        f.ide.docs[0].text.insert("unsaved  ");
        f.ide.docs[0].text.set_selection(0, 7);
        f.ide.cfg.editor.trim_trailing_whitespace = true;
        f.write("a.txt", "one\nchanged\n");
        f.show(&["changed:a.txt"]);
        for id in ["save", "saveAs", "revert"] {
            f.ide.open_change("changed:a.txt");
            f.ide.effects.clear();
            f.run(&format!("workbench.action.files.{id}"));
            assert_eq!(f.ide.docs[0].text.text, "unsaved  one\ntwo\n", "{id}");
            assert_eq!(fs::read_to_string(&b).unwrap(), "one\ntwo\n", "{id}");
            assert!(f.ide.scm.shown.is_none(), "{id}");
            assert_eq!(f.ide.effects, [Effect::Focus(f.ide.keyboard)], "{id}");
        }
        // Nor is what is selected there used, which nobody sees.
        f.ide.agent.include_selection = Some(f.ide.docs[0].path.clone());
        assert!(f.ide.agent_context().contains("unsaved"));
        f.ide.open_change("changed:a.txt");
        assert!(!f.ide.agent_context().contains("unsaved"));
        f.run("workbench.action.findInFiles");
        assert_eq!(f.ide.search.query.text, "");
        // The answer to a question names its document, so that one is meant.
        f.ide.target = Some(f.ide.docs[0].path.clone());
        f.run("workbench.action.files.revert");
        assert_eq!(f.ide.docs[0].text.text, "one\ntwo\n");
    }

    fn question(f: &Fix) -> String {
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question")
        };
        c.message.clone()
    }

    impl Fix {
        /// Selects a row and runs a command on it.
        fn on(&mut self, row: &str, id: &str) {
            assert!(self.ide.scm.tree.contains(row), "{row}");
            self.ide.scm.tree.select(row);
            self.run(id);
        }

        fn idle(&mut self) {
            poll_until(&mut self.ide, |s| s.scm.busy.is_none());
        }

        fn answer(&mut self) {
            self.ide.overlay = Overlay::None;
            self.run("openide.git.confirmDiscard");
        }

        fn read(&self, name: &str) -> String {
            fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        fn commit(&mut self, message: &str) {
            self.ide.scm.message = TextEdit::new(message);
            self.run("git.commit");
        }
    }

    #[test]
    fn rows_groups_and_all_are_staged() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.write("b.txt", "2\n");
        f.write("new.txt", "x");
        // From the list of commands, before the view was open: it opens that.
        f.run("git.stageAll");
        assert!(f.ide.scm.busy.is_none() && f.ide.scm.used);
        let all = ["changed:a.txt", "changed:b.txt", "changed:new.txt"];
        f.wait(&all);
        // Nothing is selected, or something in the other group.
        f.run("git.stage");
        f.on("changed:a.txt", "git.unstage");
        assert!(f.ide.scm.busy.is_none());
        f.run("git.stage");
        assert!(f.ide.writing() && f.ide.unfinished());
        // One at a time.
        f.on("changed:b.txt", "git.stage");
        assert_eq!(f.ide.notice.take().as_deref(), Some(BUSY));
        f.ide.scm.tree.select("changed:a.txt");
        f.wait(&["staged:a.txt", "changed:b.txt", "changed:new.txt"]);
        assert!(!f.ide.writing() && !f.ide.unfinished());
        // The row is gone, and no other takes its place.
        assert_eq!(f.ide.scm.tree.selected().count(), 0);
        f.on(CHANGES, "git.stage");
        f.wait(&["staged:a.txt", "staged:b.txt", "staged:new.txt"]);
        f.on("staged:b.txt", "git.unstage");
        f.wait(&["staged:a.txt", "staged:new.txt", "changed:b.txt"]);
        f.on(STAGED, "git.unstage");
        f.wait(&all);
        f.run("git.stageAll");
        f.wait(&["staged:a.txt", "staged:b.txt", "staged:new.txt"]);
        f.run("git.unstageAll");
        f.wait(&all);
        f.run("git.unstageAll");
        assert!(f.ide.scm.busy.is_none() && f.ide.notice.is_some());
    }

    #[test]
    fn unstaging_a_rename_unstages_both_halves() {
        let Some(mut f) = fixture() else { return };
        git(&f.repo, &["mv", "a.txt", "to.txt"]);
        f.show(&["staged:to.txt"]);
        // Its old name is known to nobody by now, and git takes no such name.
        f.write("to.txt", "one\ntwo\nmore\n");
        f.wait(&["staged:to.txt", "changed:to.txt"]);
        f.on("changed:to.txt", "git.stage");
        f.wait(&["staged:to.txt"]);
        assert_eq!(f.ide.notice, None);
        f.on("staged:to.txt", "git.unstage");
        f.wait(&["changed:a.txt", "changed:to.txt"]);
        assert_eq!(git(&f.repo, &["diff", "--cached", "--name-only"]), "");
    }

    /// Git knows old names that are no UTF-8. Without its deletion the new name is not unstaged
    /// either: the next commit would delete the file.
    #[test]
    fn a_rename_is_not_halved() {
        let Some(mut f) = fixture() else { return };
        git(&f.repo, &["mv", "a.txt", "to.txt"]);
        f.show(&["staged:to.txt"]);
        f.ide.scm.status.entries[0].from = None;
        f.on("staged:to.txt", "git.unstage");
        assert!(f.ide.scm.busy.is_none());
        let said = f.ide.notice.take().unwrap();
        assert!(
            said.contains("to.txt") && said.contains("terminal"),
            "{said}"
        );
    }

    #[test]
    fn a_nested_repository_is_left_alone() {
        let Some(mut f) = fixture() else { return };
        let mut sub = f.repo.clone();
        sub.root = f.dir.path().join("sub");
        fs::create_dir(&sub.root).unwrap();
        git(&sub, &["init", "-b", "main"]);
        f.show(&["changed:sub/"]);
        for id in ["git.stage", "git.clean"] {
            f.on("changed:sub/", id);
            assert!(f.ide.scm.busy.is_none() && f.ide.notice.take().is_some());
            f.on(CHANGES, id);
            assert!(f.ide.scm.busy.is_none() && f.ide.notice.take().is_some());
        }
        // One that is checked in has no `/` at its end.
        f.write("sub/x", "1");
        for args in [
            &["config", "user.name", "t"][..],
            &["config", "user.email", "t@t"],
            &["add", "."],
            &["commit", "-m", "x"],
        ] {
            git(&sub, args);
        }
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-m", "two"]);
        f.write("sub/x", "2");
        f.write("a.txt", "2\n");
        f.run("git.refresh");
        f.wait(&["changed:a.txt", "changed:sub"]);
        f.on("changed:sub", "git.clean");
        assert!(f.ide.scm.discarding.is_empty() && f.ide.notice.take().is_some());
        f.on(CHANGES, "git.clean");
        assert_eq!(
            question(&f),
            "Discard the changes in 1 file? They cannot be brought back. Left alone: sub."
        );
        f.run("openide.confirm.cancel");
        f.on(CHANGES, "git.stage");
        f.wait(&["staged:a.txt", "changed:sub"]);
        let said = format!("Left alone: sub. {INNER}.");
        assert_eq!(f.ide.notice.take(), Some(said));
        assert_eq!(f.read("sub/x"), "2");
    }

    /// To write a file git deletes what is in its place.
    #[test]
    fn discard_deletes_nothing_in_the_way() {
        let Some(mut f) = fixture() else { return };
        fs::create_dir(f.dir.path().join("d")).unwrap();
        f.write("d/x", "1");
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-m", "two"]);
        fs::remove_dir_all(f.dir.path().join("d")).unwrap();
        f.write("d", "precious");
        fs::remove_file(f.dir.path().join("a.txt")).unwrap();
        fs::create_dir(f.dir.path().join("a.txt")).unwrap();
        f.write("a.txt/y", "precious");
        // Git keeps no text of a file that was only announced.
        f.write("new.txt", "precious");
        git(&f.repo, &["add", "-N", "new.txt"]);
        f.show(&[
            "changed:a.txt",
            "changed:d/x",
            "changed:new.txt",
            "changed:a.txt/y",
            "changed:d",
        ]);
        for file in ["a.txt", "d/x", "new.txt"] {
            f.on(&format!("changed:{file}"), "git.clean");
            assert!(f.ide.scm.discarding.is_empty(), "{file}");
            assert!(f.ide.notice.take().unwrap().contains(file), "{file}");
        }
        // Nor if it got there after the question.
        let state = State::Deleted;
        let job = |path: &str| {
            Job::Discard(vec![Asked {
                path: path.to_owned(),
                state,
                stamp: None,
            }])
        };
        for file in ["a.txt", "d/x"] {
            let rest = change(&f.repo, &job(file)).unwrap();
            assert_eq!(rest.left, [(file.to_owned(), CHANGED)]);
        }
        for file in ["a.txt/y", "d", "new.txt"] {
            assert_eq!(f.read(file), "precious");
        }
        // Nor a link, which is how git sees it in the place of a file, or if it leads elsewhere.
        let link = f.dir.path().join("link");
        if testing::link_dir(&f.dir.path().join("a.txt"), &link) {
            for state in [State::Modified, State::TypeChanged, State::Untracked] {
                assert!(!replaceable(f.dir.path(), "link", state), "{state:?}");
            }
        }
    }

    #[test]
    fn discard_asks_and_refuses_unsaved_edits() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.write("b.txt", "2\n");
        f.show(&["changed:a.txt", "changed:b.txt"]);
        f.on("changed:a.txt", "git.clean");
        let want = "Discard the changes in a.txt? They cannot be brought back.";
        assert_eq!(question(&f), want);
        // Neither the keyboard nor a list of commands answers it.
        let cancel = Effect::Focus("confirm/openide.confirm.cancel");
        assert_eq!(f.ide.effects.last(), Some(&cancel));
        let ids = ["openide.git.confirmDiscard", "git.clean"];
        assert!(ids.iter().all(|id| f.ide.commands.bindable(id).is_none()));
        f.run("openide.confirm.cancel");
        assert!(f.ide.scm.discarding.is_empty());
        f.answer();
        assert!(f.ide.scm.busy.is_none());

        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.ide.docs[0].text.insert("typed ");
        for row in ["changed:a.txt", CHANGES] {
            f.on(row, "git.clean");
            assert_eq!(f.ide.notice.take().unwrap(), "Save or close a.txt first.");
            assert!(f.ide.scm.discarding.is_empty());
        }
        f.on("changed:b.txt", "git.clean");
        f.answer();
        assert!(f.ide.writing() && f.ide.unfinished());
        // It would write over a save.
        f.run("workbench.action.files.save");
        assert_eq!(f.ide.notice.take().as_deref(), Some(BUSY));
        f.wait(&["changed:a.txt"]);
        assert_eq!(
            (f.read("a.txt"), f.read("b.txt")),
            ("2\n".into(), "one\ntwo\n".into())
        );
    }

    #[test]
    fn what_is_written_after_the_question_stays() {
        let Some(mut f) = fixture() else { return };
        for name in ["a.txt", "b.txt", "new.txt", "other.txt"] {
            f.write(name, "2\n");
        }
        f.show(&[
            "changed:a.txt",
            "changed:b.txt",
            "changed:new.txt",
            "changed:other.txt",
        ]);
        f.on(CHANGES, "git.clean");
        f.ide.effects.clear();
        // Of the same length.
        f.write("a.txt", "3\n");
        f.write("new.txt", "3\n");
        f.answer();
        f.idle();
        let said = "Left alone: a.txt, new.txt. Changed since the question.";
        assert_eq!(f.ide.notice.take().as_deref(), Some(said));
        assert_eq!(
            (f.read("a.txt"), f.read("new.txt")),
            ("3\n".into(), "3\n".into())
        );
        assert_eq!(f.read("b.txt"), "one\ntwo\n");
        assert!(matches!(&f.ide.effects[..], [Effect::Trash(p)] if p.ends_with("other.txt")));
    }

    #[test]
    fn each_file_is_left_alone_for_its_own_reason() {
        let Some(mut f) = fixture() else { return };
        fs::create_dir(f.dir.path().join("d")).unwrap();
        f.write("d/x", "1");
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-m", "two"]);
        f.write("d/x", "2");
        f.write("b.txt", "2\n");
        git(&f.repo, &["add", "."]);
        fs::remove_file(f.dir.path().join("a.txt")).unwrap();
        fs::create_dir(f.dir.path().join("a.txt")).unwrap();
        f.write("a.txt/y", "2");
        let rest = change(&f.repo, &Job::Stage(vec!["a.txt".into()])).unwrap();
        assert_eq!(rest.left, [("a.txt".to_owned(), FOLDER)]);
        // One below a link does not keep the others from being unstaged.
        fs::remove_dir_all(f.dir.path().join("d")).unwrap();
        if !testing::link_dir(&f.dir.path().join("a.txt"), &f.dir.path().join("d")) {
            return;
        }
        f.run("workbench.view.scm");
        poll_until(&mut f.ide, |s| ids(s).contains(&"staged:d/x".into()));
        f.run("git.unstageAll");
        poll_until(&mut f.ide, |s| !ids(s).contains(&"staged:b.txt".into()));
        assert!(ids(&f.ide).contains(&"staged:d/x".into()));
        let said = format!("Left alone: d/x. {LINK}.");
        assert_eq!(f.ide.notice.take(), Some(said));
    }

    #[test]
    fn a_commit_whose_hook_was_stopped_is_a_commit() {
        let Some(mut f) = fixture() else { return };
        f.ide.scm.message = TextEdit::new("two");
        let job = Job::Commit("two".into());
        f.ide.changed(job, Err(GitError::HookStopped));
        assert!(f.ide.scm.message.text.is_empty());
        let said = "Committed, but a hook took too long and was stopped.";
        assert_eq!(f.ide.notice.as_deref(), Some(said));
    }

    #[test]
    fn staged_files_outside_the_folder_are_told() {
        let Some(mut f) = fixture() else { return };
        fs::create_dir(f.dir.path().join("sub")).unwrap();
        f.write("sub/x", "1");
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "a.txt"]);
        f.ide.open_folder(f.dir.path().join("sub"));
        f.show(&["changed:x"]);
        let mut rt = window(f.ide);
        assert!(rt.find("scm/outside").is_some());
        rt.update(|s, _| s.scm.status.outside = 0);
        rt.frame(0.3);
        assert!(rt.find("scm/outside").is_none());
    }

    /// Its list takes a later place in Rune's tables than the results it replaces, and Quick Open's
    /// then one of theirs. See `screen_box` in `app::view`.
    #[test]
    fn three_lists_on_screen_are_drawn_whatever_their_order() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        f.ide.show_side(Side::Search);
        f.ide.search.query = rune::TextEdit::new("t");
        f.ide.run_search();
        poll_until(&mut f.ide, |s| !s.search.running());
        f.ide.show_side(Side::Explorer);
        let mut rt = window(f.ide);
        testing::rest(&mut rt);
        for side in [Side::Search, Side::Scm] {
            rt.update(|s, _| s.show_side(side));
            testing::rest(&mut rt);
        }
        rt.update(|s, tx| crate::app::run_command(s, "workbench.action.quickOpen", tx));
        testing::rest(&mut rt);
        assert!(rt.find("quick-open/list-content").is_some() && rt.find("scm/tree").is_some());
    }

    #[test]
    fn a_git_that_was_stopped_may_have_left_a_lock() {
        let Some(mut f) = fixture() else { return };
        f.ide
            .changed(Job::Stage(vec!["a.txt".into()]), Err(GitError::Timeout));
        assert_eq!(
            f.ide.notice.unwrap(),
            "Could not stage: Git took too long and was stopped. \
             If git now says index.lock exists, delete .git/index.lock."
        );
    }

    #[test]
    fn the_reason_of_a_hook_that_says_much_is_shown() {
        let Some(mut f) = fixture() else { return };
        let script = "i=0; while [ $i -lt 300 ]; do echo \"check $i ..... Passed \u{fc}\"; \
            i=$((i+1)); done; echo no; exit 1";
        testing::hook(f.dir.path(), "pre-commit", script);
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "."]);
        f.show(&["staged:a.txt"]);
        f.commit("two");
        f.idle();
        let said = f.ide.notice.take().unwrap();
        assert!(said.starts_with("Could not commit: \u{2026}"), "{said}");
        assert!(said.ends_with("Passed \u{fc}\nno"), "{said}");
        assert_eq!(f.ide.effects.last(), Some(&Effect::ShowNoticeEnd));
        assert!((1_900..2_100).contains(&said.len()), "{}", said.len());
    }

    /// The main branch and another changed `a.txt`, and the merge stopped there.
    fn conflict() -> Option<Fix> {
        let f = fixture()?;
        git(&f.repo, &["checkout", "-b", "other"]);
        f.write("a.txt", "other\n");
        git(&f.repo, &["commit", "-am", "other"]);
        git(&f.repo, &["checkout", "main"]);
        f.write("a.txt", "main\n");
        git(&f.repo, &["commit", "-am", "main"]);
        let limit = git::Limit {
            time: Duration::from_secs(20),
            bytes: 10_000,
        };
        assert!(git::run(&f.repo, &["merge", "other"], b"", limit).is_err());
        f.write("b.txt", "2\n");
        Some(f)
    }

    #[test]
    fn a_conflict_is_staged_by_its_own_button_only() {
        let Some(mut f) = conflict() else { return };
        f.show(&["changed:b.txt", "changed:a.txt"]);
        let said = "Left alone, in conflict: a.txt. \
            Stage it by its own button once it is resolved.";
        for (row, id) in [(CHANGES, "git.stage"), (CHANGES, "git.stageAll")] {
            f.on(row, id);
            f.wait(&["staged:b.txt", "changed:a.txt"]);
            assert_eq!(f.ide.notice.take().as_deref(), Some(said));
            // Nothing else is left now.
            f.on(row, id);
            assert!(f.ide.scm.busy.is_none());
            assert_eq!(f.ide.notice.take().as_deref(), Some(said));
            f.on("staged:b.txt", "git.unstage");
            f.wait(&["changed:b.txt", "changed:a.txt"]);
        }
        f.on("changed:a.txt", "git.stage");
        f.wait(&["staged:a.txt", "changed:b.txt"]);
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn a_conflict_is_not_discarded() {
        let Some(mut f) = conflict() else { return };
        f.show(&["changed:b.txt", "changed:a.txt"]);
        f.on("changed:a.txt", "git.clean");
        let want = "Resolve it in the terminal.";
        assert_eq!(f.ide.notice.take().unwrap(), want);
        f.on(CHANGES, "git.clean");
        let said = f.ide.notice.take().unwrap();
        assert!(said.contains("a.txt") && said.ends_with(want), "{said}");
        assert!(f.ide.scm.discarding.is_empty());
    }

    #[test]
    fn discard_looks_again_on_the_answer() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.write("b.txt", "2\n");
        f.write("new.txt", "x");
        f.show(&["changed:a.txt", "changed:b.txt", "changed:new.txt"]);
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.on("changed:a.txt", "git.clean");
        f.ide.docs[0].text.insert("typed ");
        f.answer();
        assert_eq!(f.ide.notice.take().unwrap(), "Save or close a.txt first.");
        assert!(f.ide.scm.busy.is_none() && f.ide.scm.discarding.is_empty());
        assert_eq!(f.ide.docs[0].text.text, "typed 2\n");
        assert_eq!(f.read("a.txt"), "2\n");

        f.ide.docs[0].text.undo();
        assert!(!f.ide.docs[0].dirty());
        f.on(CHANGES, "git.clean");
        let want = "Discard the changes in 2 files? They cannot be brought back. \
            1 new file goes to the recycle bin.";
        assert_eq!(question(&f), want);
        // Before anything is taken in from outside.
        git(&f.repo, &["add", "a.txt", "new.txt"]);
        f.ide.effects.clear();
        f.answer();
        f.idle();
        let said = f.ide.notice.take().unwrap();
        assert!(
            said.contains("a.txt, new.txt") && !said.contains("b.txt"),
            "{said}"
        );
        assert_eq!(f.ide.effects, []);
        assert_eq!(
            (f.read("a.txt"), f.read("b.txt")),
            ("2\n".into(), "one\ntwo\n".into())
        );
    }

    #[test]
    fn an_untracked_file_goes_to_the_bin() {
        let Some(mut f) = fixture() else { return };
        fs::create_dir(f.dir.path().join("sub")).unwrap();
        f.write("sub/a.rs", "x");
        f.show(&["changed:sub/a.rs"]);
        f.on("changed:sub/a.rs", "git.clean");
        assert_eq!(question(&f), "Move sub/a.rs to the recycle bin?");
        f.ide.effects.clear();
        f.answer();
        f.idle();
        let path = f.ide.folder.clone().unwrap().join("sub").join("a.rs");
        let [Effect::Trash(got)] = &f.ide.effects[..] else {
            panic!("{:?}", f.ide.effects)
        };
        // As the system writes it, whose shell gets it.
        assert_eq!(got.as_os_str(), path.as_os_str());
        // It is staged as deleted too, and that row has no such command.
        f.ide.effects.clear();
        git(&f.repo, &["rm", "--cached", "a.txt"]);
        f.wait(&["staged:a.txt", "changed:a.txt", "changed:sub/a.rs"]);
        f.on("staged:a.txt", "git.clean");
        assert!(matches!(f.ide.overlay, Overlay::None));
        f.on("changed:a.txt", "git.clean");
        assert_eq!(question(&f), "Move a.txt to the recycle bin?");
        f.on("staged:a.txt", "git.unstage");
        f.wait(&["changed:sub/a.rs"]);
    }

    #[test]
    fn follow_mode_leaves_a_discard_alone() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.show(&["changed:a.txt"]);
        f.ide.follow.forced = Some(true);
        testing::sync(&mut f.ide, false);
        // Its own file, which shows only now.
        testing::until(&mut f.ide, false, |s| s.docs.len() == 2);
        f.on("changed:a.txt", "git.clean");
        f.answer();
        f.idle();
        assert_eq!(f.ide.docs[0].text.text, "one\ntwo\n");
        testing::sync(&mut f.ide, false);
        assert!(f.ide.follow.session().is_empty());
    }

    #[test]
    fn closing_waits_for_a_commit() {
        let Some(mut f) = fixture() else { return };
        testing::hook(f.dir.path(), "pre-commit", "sleep 1");
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "."]);
        f.show(&["staged:a.txt"]);
        f.ide.effects.clear();
        f.commit("two");
        // An agent's work meanwhile shows, and the user may save.
        assert!(!f.ide.writing() && f.ide.unfinished());
        f.ide.open_file(&f.dir.path().join("b.txt"));
        f.ide.docs[0].text.insert("x");
        f.run("workbench.action.files.save");
        assert!(!f.ide.docs[0].dirty());
        let folder = f.ide.folder.clone();
        f.ide.open_folder(f.dir.path().join(".git"));
        assert_eq!(f.ide.folder, folder);
        f.run("workbench.action.closeWindow");
        assert_eq!(f.ide.notice.take().as_deref(), Some(COMMITTING));
        assert_eq!(f.ide.effects, []);
        f.idle();
        f.run("workbench.action.closeWindow");
        assert_eq!(f.ide.effects, [Effect::CloseWindow]);
        assert_eq!(git(&f.repo, &["log", "-1", "--format=%s"]), "two\n");
    }

    #[test]
    fn the_end_waits_for_a_commit() {
        let Some(mut f) = fixture() else { return };
        testing::hook(f.dir.path(), "pre-commit", "sleep 1");
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "."]);
        f.show(&["staged:a.txt"]);
        f.commit("two");
        f.ide.effects.push(Effect::CloseWindow);
        f.ide.run_effects(&mut rune::Tx::default());
        assert_eq!(git(&f.repo, &["log", "-1", "--format=%s"]), "two\n");
    }

    #[test]
    fn hooks_do_not_see_the_keys() {
        let Some(mut f) = fixture() else { return };
        testing::hook(f.dir.path(), "pre-commit", "env > .git/seen.txt");
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "."]);
        f.show(&["staged:a.txt"]);
        // Set by cargo for every test.
        for (key, sees) in [(None, true), (Some("CARGO_PKG_NAME"), false)] {
            f.ide.cfg.providers = vec![Provider {
                name: "p".into(),
                base_url: "http://localhost".into(),
                key_env: key.map(str::to_owned),
                models: Vec::new(),
            }];
            f.write("a.txt", format!("{sees}\n"));
            git(&f.repo, &["add", "."]);
            f.commit("two");
            f.idle();
            assert_eq!(f.ide.notice, None);
            let seen = f.read(".git/seen.txt");
            assert_eq!(seen.contains("CARGO_PKG_NAME="), sees);
            f.wait(&[]);
            f.write("a.txt", "again\n");
            git(&f.repo, &["add", "."]);
            f.wait(&["staged:a.txt"]);
        }
    }

    #[test]
    fn commit_keeps_the_message_on_failure() {
        let Some(mut f) = fixture() else { return };
        testing::hook(f.dir.path(), "commit-msg", "echo no; exit 1");
        f.write("a.txt", "2\n");
        git(&f.repo, &["add", "."]);
        f.show(&["staged:a.txt"]);
        f.commit("two");
        f.idle();
        assert_eq!(f.ide.notice.take().unwrap(), "Could not commit: no");
        assert_eq!(f.ide.scm.message.text, "two");
        f.wait(&["staged:a.txt"]);
        testing::hook(f.dir.path(), "commit-msg", "echo changed > b.txt");
        f.ide.open_file(&f.dir.path().join("b.txt"));
        f.run("git.commit");
        f.idle();
        assert!(f.ide.scm.message.text.is_empty() && f.ide.notice.is_none());
        // What a hook wrote shows.
        assert_eq!(f.ide.docs[0].text.text, "changed\n");
        f.wait(&["changed:b.txt"]);
    }

    #[test]
    fn commit_without_staged_files_runs_nothing() {
        let Some(mut f) = fixture() else { return };
        testing::hook(f.dir.path(), "pre-commit", "echo x > .git/ran");
        // Before the view was open it opens that.
        f.commit("two");
        assert!(f.ide.scm.busy.is_none() && f.ide.scm.used);
        f.write("a.txt", "2\n");
        f.wait(&["changed:a.txt"]);
        f.run("git.commit");
        assert!(f.ide.scm.busy.is_none());
        assert!(f.ide.notice.take().unwrap().contains("staged"));
        assert_eq!(f.ide.scm.message.text, "two");
        git(&f.repo, &["add", "."]);
        f.wait(&["staged:a.txt"]);
        f.commit(" \n");
        assert!(f.ide.scm.busy.is_none());
        assert!(f.ide.notice.take().unwrap().contains("message"));
        assert!(!f.dir.path().join(".git/ran").exists());
        assert_eq!(git(&f.repo, &["log", "-1", "--format=%s"]), "one\n");
    }

    #[test]
    fn a_worker_that_is_lost_leaves_nothing_busy() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        // Seen by the poll, and as the job is sent.
        let (tx, _jobs) = channel();
        f.ide.scm.worker = Some((tx, channel().1));
        f.on("changed:a.txt", "git.stage");
        assert!(f.ide.writing());
        // What the app did before it waited as long as the news of it did.
        let path = f.dir.path().join("b.txt");
        f.ide.follow.own(&path);
        let until = f.ide.follow.owned_until(&path);
        std::thread::sleep(Duration::from_millis(20));
        f.ide.pump_scm();
        assert!(f.ide.follow.owned_until(&path) > until);
        assert!(!f.ide.writing() && !f.ide.unfinished());
        f.ide.scm.worker = Some((channel().0, channel().1));
        f.on("changed:a.txt", "git.stage");
        assert!(!f.ide.writing() && !f.ide.unfinished());
    }

    #[test]
    fn the_buttons_and_the_message_field() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.write("b.txt", "2\n");
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.show(&["changed:a.txt", "changed:b.txt"]);
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        let wait = |rt: &mut rune::Runtime<Ide>, want: &[&str]| {
            poll_until(&mut rt.state, |s| s.scm.busy.is_none() && ids(s) == want);
            rt.update(|_, _| ());
            rt.frame(0.3);
        };
        click(&mut rt, "scm/stage/changed:b.txt");
        // It did not open the change, and the others are off.
        assert!(rt.state.scm.shown.is_none() && rt.state.scm.busy.is_some());
        click(&mut rt, "scm/stage/changed:a.txt");
        assert_eq!(rt.state.notice, None);
        wait(&mut rt, &["staged:b.txt", "changed:a.txt"]);
        click(&mut rt, "scm/unstage/staged:b.txt");
        wait(&mut rt, &["changed:a.txt", "changed:b.txt"]);
        click(&mut rt, "scm/stage-all");
        wait(&mut rt, &["staged:a.txt", "staged:b.txt"]);
        click(&mut rt, "scm/unstage-all");
        wait(&mut rt, &["changed:a.txt", "changed:b.txt"]);
        click(&mut rt, "scm/discard/changed:b.txt");
        rt.frame(0.3);
        // Space or Enter on what has the keyboard then discards nothing.
        press(&mut rt, Key::Text(" ".into()));
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::None));
        assert!(rt.state.scm.discarding.is_empty() && rt.state.scm.busy.is_none());
        click(&mut rt, "scm/stage/changed:b.txt");
        wait(&mut rt, &["staged:b.txt", "changed:a.txt"]);

        rt.update(|_, tx| tx.focus("scm/message", false));
        rt.frame(0.3);
        press(&mut rt, Key::Text("one".into()));
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Text("two".into()));
        assert_eq!(rt.state.scm.message.text, "one\ntwo");
        assert!(rt.state.scm.busy.is_none() && !rt.state.docs[0].dirty());
        let (key, mut mods) = (Key::Enter, Mods::NONE);
        (mods.ctrl, mods.cmd) = (true, true);
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
        assert!(rt.state.scm.busy.is_some());
        wait(&mut rt, &["changed:a.txt"]);
        assert!(rt.state.scm.message.text.is_empty());
        assert_eq!(git(&f.repo, &["log", "-1", "--format=%s"]), "one two\n");
    }

    #[test]
    fn a_menu_goes_with_its_row() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        let mut rt = window(f.ide);
        let (x, y) = rt.find("changed:a.txt").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.3);
        // Not that of the explorer, which is there behind this view.
        assert!(rt.find("scm/menu/git.stage").is_some());
        assert!(rt.find("explorer/explorer.newFile").is_none());
        git(&f.repo, &["checkout", "a.txt"]);
        poll_until(&mut rt.state, |s| ids(s).is_empty());
        assert!(rt.state.menu.is_none());
    }

    impl Fix {
        fn open_a(&mut self) {
            self.ide.open_file(&self.dir.path().join("a.txt"));
            poll_until(&mut self.ide, |s| s.scm.head.is_some());
        }

        /// The document in front, as the editor changes it.
        fn text(&mut self, change: impl Fn(&mut TextEdit)) {
            let doc = &mut self.ide.docs[self.ide.active.unwrap()];
            change(&mut doc.text);
            doc.edited = Some(Instant::now());
        }

        /// The marks once nothing is left to compare.
        fn marks(&mut self) -> Vec<Mark> {
            let start = Instant::now();
            loop {
                poll(&mut self.ide);
                let next = self.ide.tick(Instant::now()).1;
                if next.is_none() && !self.ide.scm.bars.waits {
                    let doc = self.ide.active_doc().unwrap();
                    return self.ide.marks_of(doc).to_vec();
                }
                assert!(start.elapsed().as_secs() < 30, "no answer");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        /// `other`, where `a.txt` has another text and `c.txt` is there too. `main` is checked out.
        fn other_branch(&self) {
            git(&self.repo, &["checkout", "-b", "other"]);
            self.write("a.txt", "one\nother\n");
            self.write("c.txt", "c\n");
            git(&self.repo, &["add", "."]);
            git(&self.repo, &["commit", "-m", "other"]);
            git(&self.repo, &["checkout", "main"]);
        }

        /// Picks a branch from the list, as far as the state is concerned, and waits for the end.
        fn switch(&mut self, to: &str) {
            self.run("git.checkout");
            poll_until(&mut self.ide, |s| s.scm.branches.is_some());
            crate::quick_open::choose(&mut self.ide, to);
            assert!(self.ide.writing() && self.ide.unfinished());
            self.idle();
        }
    }

    #[test]
    fn bars_follow_typing() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "a\nb\n");
        git(&f.repo, &["commit", "-am", "two"]);
        f.open_a();
        assert_eq!(f.marks(), []);
        f.text(|t| {
            t.set_caret(2);
            t.insert("x\n");
        });
        // Not at once, but without another event.
        let edited = f.ide.docs[0].edited.unwrap();
        assert_eq!(f.ide.tick(edited), (false, Some(edited + PAUSE)));
        assert!(!f.ide.scm.bars.waits);
        assert_eq!(f.marks(), [(1..2, Kind::Added)]);
        let bars = gutter(&f.ide, &f.ide.docs[0], &Kit::neutral(true));
        assert_eq!(bars.len(), 1);
        f.text(|t| {
            t.undo();
        });
        assert_eq!(f.marks(), []);
        f.text(|t| t.replace_text_recorded("B\nb\n"));
        assert_eq!(f.marks(), [(0..1, Kind::Changed)]);
        f.text(|t| t.replace_text_recorded("a\n"));
        assert_eq!(f.marks(), [(1..2, Kind::Removed)]);
        // Without the view, and so without its filters.
        assert!(!f.ide.scm.used && !f.ide.scm.seen);

        // A commit elsewhere, with this very text.
        f.run("workbench.action.files.save");
        assert_eq!(f.marks(), [(1..2, Kind::Removed)]);
        git(&f.repo, &["commit", "-am", "three"]);
        poll_until(&mut f.ide, |s| s.scm.bars.stale);
        assert_eq!(f.marks(), []);
    }

    #[test]
    fn bars_stay_while_no_line_moves() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "one\nTWO\n");
        f.open_a();
        let two = [(1..2, Kind::Changed)];
        assert_eq!(f.marks(), two);
        f.text(|t| t.insert("x"));
        assert_eq!(f.ide.marks_of(&f.ide.docs[0]), two);
        // Also while git is asked, which may take as long as a commit.
        f.ide.tick(Instant::now() + PAUSE);
        assert!(f.ide.scm.bars.waits);
        assert_eq!(f.ide.marks_of(&f.ide.docs[0]), two);
        let both = [(0..2, Kind::Changed)];
        assert_eq!(f.marks(), both);
        f.text(|t| t.insert("\n"));
        assert_eq!(f.ide.marks_of(&f.ide.docs[0]), []);
        f.ide.tick(Instant::now() + PAUSE);
        assert!(f.ide.scm.bars.waits);
        assert_eq!(f.ide.marks_of(&f.ide.docs[0]), []);
        assert_eq!(f.marks(), [(0..1, Kind::Added), (2..3, Kind::Changed)]);
        // One that got too large is not compared any more.
        f.text(|t| t.insert(&"x".repeat(600_000)));
        assert_eq!(f.marks(), []);
    }

    #[test]
    fn commits_that_a_switch_leaves_behind_are_told() {
        let Some(mut f) = fixture() else { return };
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        git(&f.repo, &["checkout", "--detach"]);
        f.switch("main");
        assert_eq!(f.ide.notice, None);
        // By a tag they can still be found. One of something else is no reason to fail.
        git(&f.repo, &["tag", "blob", "HEAD:a.txt"]);
        for (hook, tag) in [("", true), ("", false), ("exit 1", false)] {
            testing::hook(f.dir.path(), "post-checkout", "");
            git(&f.repo, &["checkout", "--detach"]);
            f.write("a.txt", format!("{hook}{tag}\n"));
            git(&f.repo, &["commit", "-am", "two"]);
            let short = git(&f.repo, &["rev-parse", "--short", "HEAD"]);
            if tag {
                git(&f.repo, &["tag", "kept"]);
            }
            testing::hook(f.dir.path(), "post-checkout", hook);
            f.switch("main");
            let start = if hook.is_empty() {
                "Switched to main."
            } else {
                SWITCHED
            };
            let short = short.trim_end();
            let said = format!("{start} The commits up to {short} are on no branch now.");
            assert_eq!(f.ide.notice.take(), (!tag).then_some(said));
        }
    }

    #[test]
    fn an_old_answer_is_dropped() {
        let Some(mut f) = fixture() else { return };
        f.open_a();
        assert_eq!(f.marks(), []);
        f.text(|t| t.insert("x\n"));
        let later = Instant::now() + PAUSE;
        f.ide.tick(later);
        assert!(f.ide.scm.bars.waits);
        f.text(|t| t.insert("y\n"));
        // The answer to come is the only one: no other text gets into the queue behind it.
        f.ide.tick(later + PAUSE);
        poll_until(&mut f.ide, |s| !s.scm.bars.waits);
        assert_eq!(f.ide.scm.bars.marks, [(0..1, Kind::Added)]);
        assert_eq!(f.ide.marks_of(&f.ide.docs[0]), []);
        assert_eq!(f.marks(), [(0..2, Kind::Added)]);

        // Nor does one count for another document.
        f.text(|t| t.insert("z\n"));
        f.ide.tick(later + 2 * PAUSE);
        f.ide.open_file(&f.dir.path().join("b.txt"));
        poll_until(&mut f.ide, |s| !s.scm.bars.waits);
        assert_eq!(f.ide.scm.bars.marks.len(), 1);
        assert_eq!(f.ide.marks_of(&f.ide.docs[1]), []);
        assert_eq!(f.marks(), []);
    }

    #[test]
    fn crlf_alone_gives_no_bars() {
        let Some(mut f) = fixture() else { return };
        git(&f.repo, &["config", "core.autocrlf", "true"]);
        f.write("a.txt", "one\r\ntwo\r\n");
        f.open_a();
        assert_eq!(f.marks(), []);
        assert_eq!(f.ide.scm.bars.path, f.ide.docs[0].path);
        // And the other way round.
        git(&f.repo, &["config", "core.autocrlf", "false"]);
        git(&f.repo, &["commit", "-am", "two"]);
        assert!(git(&f.repo, &["cat-file", "blob", "HEAD:a.txt"]).contains('\r'));
        f.write("a.txt", "one\ntwo\nthree\n");
        poll_until(&mut f.ide, |s| s.docs[0].text.text.contains("three"));
        assert_eq!(f.marks(), [(2..3, Kind::Added)]);
    }

    #[test]
    fn what_has_no_text_to_compare_with_gets_no_bars() {
        let Some(mut f) = fixture() else { return };
        f.write("odd", b"a\xff");
        f.write("bin", b"a\0b");
        f.write("big", "x\n".repeat(300_000));
        git(&f.repo, &["add", "."]);
        git(&f.repo, &["commit", "-m", "two"]);
        for name in ["odd", "bin", "big", "new"] {
            f.write(name, "text\n");
        }
        f.open_a();
        for name in ["odd", "bin", "big", "new"] {
            f.ide.open_file(&f.dir.path().join(name));
            assert_eq!(f.marks(), [], "{name}");
            assert_eq!(f.ide.scm.bars.path, f.ide.active_doc().unwrap().path);
        }
        // These are not even asked about.
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.marks();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("a.txt"), "text\n").unwrap();
        f.ide.open_file(&outside.path().join("a.txt"));
        assert_eq!(f.marks(), []);
        f.ide.new_untitled();
        f.text(|t| t.insert("x"));
        assert_eq!(f.marks(), []);
        assert_eq!(f.ide.scm.bars.path, f.ide.docs[0].path);
        f.ide.open_file(&f.dir.path().join("a.txt"));
        f.text(|t| t.insert(&"x\n".repeat(300_000)));
        assert_eq!(f.marks(), []);
        assert_eq!(f.ide.scm.bars.text, "one\ntwo\n");
    }

    #[test]
    fn the_bars_run_nothing_from_the_repository() {
        let Some(mut f) = fixture() else { return };
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        let ran = spy(&f);
        for (key, value) in [
            ("filter.spy.smudge", "echo x > .git/ran; cat"),
            ("diff.spy.textconv", "echo x > .git/ran; cat"),
            ("diff.spy.command", "echo x > .git/ran; cat"),
        ] {
            git(&f.repo, &["config", key, value]);
        }
        f.write(".gitattributes", "a.txt filter=spy diff=spy\n");
        f.open_a();
        assert_eq!(f.marks(), [(1..2, Kind::Changed)]);
        assert!(!ran.exists());
    }

    #[test]
    fn follow_modes_marks_come_first() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "0\none\ntwo\n");
        f.open_a();
        assert_eq!(f.marks(), [(0..1, Kind::Added)]);
        f.ide.follow.forced = Some(true);
        testing::sync(&mut f.ide, false);
        f.write("a.txt", "0\none\ntwo\nthree\n");
        let agents = [(3..4, Kind::Added)];
        testing::until(&mut f.ide, false, |s| {
            let doc = s.docs.iter().find(|d| d.path.ends_with("a.txt"));
            doc.is_some_and(|d| follow::marks_of(s, d) == agents)
        });
        assert_eq!(f.marks(), agents);
        // Typing ends them, and the last commit is left.
        f.text(|t| {
            t.set_caret(2);
            t.insert("x\n");
        });
        assert_eq!(f.marks(), [(0..2, Kind::Added), (4..5, Kind::Added)]);
    }

    #[test]
    fn switching_updates_clean_tabs_and_keeps_unsaved_ones() {
        let Some(mut f) = fixture() else { return };
        f.other_branch();
        git(&f.repo, &["checkout", "other"]);
        f.write("b.txt", "other\n");
        git(&f.repo, &["commit", "-am", "b"]);
        git(&f.repo, &["checkout", "main"]);
        f.ide.open_folder(f.dir.path().to_owned());
        f.ide.open_file(&f.dir.path().join("b.txt"));
        f.open_a();
        assert_eq!(f.marks(), []);
        f.ide.cfg.editor.auto_save = openide_agent::config::AutoSave::AfterDelay;
        f.ide.docs[0].text.insert("mine ");
        f.ide.docs[0].edited = Some(Instant::now());
        f.switch("other");
        assert_eq!(f.ide.notice, None);
        assert_eq!(f.ide.docs[1].text.text, "one\nother\n");
        assert_eq!(f.marks(), []);
        // The tree and the list of files know the new one.
        poll_until(&mut f.ide, |s| {
            s.files.contains("c.txt") && s.file_list.has("c.txt") == Some(true)
        });
        poll_until(&mut f.ide, |s| s.scm.head.as_deref() == Some("other"));
        // Unsaved text stays, and is written over nothing unasked.
        assert_eq!(f.ide.docs[0].text.text, "mine one\ntwo\n");
        f.ide.tick(Instant::now() + Duration::from_secs(60));
        assert_eq!(f.read("b.txt"), "other\n");
        assert!(f.ide.docs[0].dirty());
        f.ide.show_tab(0);
        f.run("workbench.action.files.save");
        assert_eq!(question(&f), "b.txt changed on disk since you opened it.");
        assert_eq!(f.read("b.txt"), "other\n");
    }

    #[test]
    fn a_refused_switch_says_why_and_changes_nothing() {
        let Some(mut f) = fixture() else { return };
        f.other_branch();
        f.write("a.txt", "mine\n");
        f.open_a();
        f.switch("other");
        let said = f.ide.notice.take().unwrap();
        assert!(said.starts_with("Could not switch: error: "), "{said}");
        assert!(said.contains("a.txt"), "{said}");
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        assert_eq!(f.ide.scm.head.as_deref(), Some("main"));
        assert_eq!(f.read("a.txt"), "mine\n");
        assert!(!f.dir.path().join("c.txt").exists());
        assert!(!f.ide.writing() && !f.ide.unfinished());
        // One that git had to stop may have left something.
        let job = Job::Switch("other".into());
        f.ide.changed(job, Err(GitError::Timeout));
        let said = f.ide.notice.take().unwrap();
        assert!(said.starts_with("Could not switch: Git took too long"));
        assert!(said.contains("index.lock"));
        assert!(said.contains(MIXED), "{said}");
        let job = Job::Stage(vec!["a.txt".into()]);
        f.ide.changed(job, Err(GitError::Timeout));
        assert!(!f.ide.notice.take().unwrap().contains(MIXED));
    }

    #[test]
    fn follow_mode_leaves_a_switch_alone() {
        let Some(mut f) = fixture() else { return };
        f.other_branch();
        f.ide.open_folder(f.dir.path().to_owned());
        f.open_a();
        f.ide.follow.forced = Some(true);
        testing::sync(&mut f.ide, false);
        testing::until(&mut f.ide, false, |s| s.docs.len() == 2);
        f.switch("other");
        assert_eq!(f.ide.docs[0].text.text, "one\nother\n");
        // The news of it comes only now, and the next file is an agent's again after a while.
        let root = f.ide.folder.clone().unwrap();
        let new = root.join("c.txt");
        testing::until(&mut f.ide, false, |s| s.follow.knows(&new));
        assert!(f.ide.follow.session().is_empty());
        testing::until(&mut f.ide, false, |s| {
            s.follow.owned_until(&root) < Some(Instant::now())
        });
        testing::sync(&mut f.ide, false);
        assert!(f.ide.follow.session().is_empty());
    }

    #[test]
    fn a_switch_runs_no_status_before_the_view_was_opened() {
        let Some(mut f) = fixture() else { return };
        f.other_branch();
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        f.write("new.txt", "x");
        f.switch("other");
        poll_until(&mut f.ide, |s| s.scm.head.as_deref() == Some("other"));
        poll_for(&mut f.ide, Duration::from_millis(500));
        assert!(!f.ide.scm.used && !f.ide.scm.seen);
        assert!(f.ide.scm.status.entries.is_empty());
        // Once it was, a switch brings the changes up to date.
        f.show(&["changed:new.txt"]);
        f.switch("main");
        assert!(f.ide.scm.waits.status.load(Ordering::Relaxed));
        f.wait(&["changed:new.txt"]);
    }

    #[test]
    fn the_hook_of_a_switch_sees_no_keys_and_its_failure_is_told() {
        let Some(mut f) = fixture() else { return };
        git(&f.repo, &["branch", "other"]);
        testing::hook(f.dir.path(), "post-checkout", "env > .git/seen.txt");
        // Set by cargo for every test.
        for (key, to) in [(None, "other"), (Some("CARGO_PKG_NAME"), "main")] {
            f.ide.cfg.providers = vec![Provider {
                name: "p".into(),
                base_url: "http://localhost".into(),
                key_env: key.map(str::to_owned),
                models: Vec::new(),
            }];
            f.switch(to);
            assert_eq!(f.ide.notice, None);
            let seen = f.read(".git/seen.txt");
            assert_eq!(seen.contains("CARGO_PKG_NAME="), key.is_none());
        }
        testing::hook(f.dir.path(), "post-checkout", "exit 1");
        f.switch("other");
        assert_eq!(f.ide.notice.as_deref(), Some(SWITCHED));
        assert_eq!(git::head(&f.repo).as_deref(), Some("other"));
    }

    #[test]
    fn the_branch_in_the_status_bar_opens_the_list() {
        let Some(mut f) = fixture() else { return };
        git(&f.repo, &["branch", "other"]);
        git(&f.repo, &["branch", "side"]);
        f.ide.open_for_user(&f.dir.path().join("b.txt"));
        poll_until(&mut f.ide, |s| s.scm.head.is_some());
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        let rows = |s: &Ide| match &s.overlay {
            Overlay::Branches(p) => {
                let all = p.rows.iter();
                all.map(|r| (r.id.clone(), !r.detail.is_empty())).collect()
            }
            _ => Vec::new(),
        };
        let open = |rt: &mut rune::Runtime<Ide>| {
            click(rt, "status/branch");
            assert!(matches!(rt.state.overlay, Overlay::Branches(_)));
            poll_until(&mut rt.state, |s| s.scm.branches.is_some());
            rt.update(|_, _| ());
            rt.frame(0.3);
        };
        open(&mut rt);
        let all = [("main", true), ("other", false), ("side", false)];
        assert_eq!(rows(&rt.state), all.map(|(n, on)| (n.to_owned(), on)));
        // Typing is for the list, and Escape gives the keyboard back.
        press(&mut rt, Key::Text("x".into()));
        assert!(rows(&rt.state).is_empty() && !rt.state.docs[0].dirty());
        press(&mut rt, Key::Escape);
        assert!(matches!(rt.state.overlay, Overlay::None));
        assert_eq!(place(&mut rt), Place::Editor);

        open(&mut rt);
        press(&mut rt, Key::Text("sid".into()));
        press(&mut rt, Key::Enter);
        assert!(rt.state.writing());
        assert_eq!(place(&mut rt), Place::Editor);
        poll_until(&mut rt.state, |s| s.scm.head.as_deref() == Some("side"));
        // Without a branch the short commit, and none in the list is marked.
        git(&f.repo, &["checkout", "--detach"]);
        let short = git(&f.repo, &["rev-parse", "--short", "HEAD"]);
        poll_until(&mut rt.state, |s| {
            s.scm.head.as_deref() == Some(short.trim_end())
        });
        rt.update(|_, _| ());
        rt.frame(0.3);
        open(&mut rt);
        assert!(rows(&rt.state).iter().all(|(_, on)| !on));
        assert_eq!(rows(&rt.state).len(), 3);
        press(&mut rt, Key::Escape);
        rt.update(|s, _| s.scm.head = None);
        rt.frame(0.3);
        assert!(rt.find("status/branch").is_none());
    }

    #[test]
    fn a_file_with_two_entries_is_compared_by_the_right_one() {
        let Some(f) = fixture() else { return };
        git(&f.repo, &["mv", "a.txt", "to.txt"]);
        let two = |path: &str, staged, unstaged, from: Option<&str>| Entry {
            path: path.into(),
            from: from.map(str::to_owned),
            staged,
            unstaged,
        };
        let entries = [
            two("to.txt", None, Some(State::Untracked), None),
            two("to.txt", Some(State::Renamed), None, Some("a.txt")),
        ];
        let entry = entry_of(&entries, "to.txt", true);
        assert_eq!(entry, Some(&entries[1]));
        assert_eq!(entry_of(&entries, "to.txt", false), Some(&entries[0]));
        let why = compare(&f.repo, "to.txt", true, entry).err();
        assert_eq!(why.as_deref(), Some("The text is the same."));
    }
    /// What is typed next must not go into the file.
    #[test]
    fn the_side_bar_takes_the_keyboard_before_the_view_is_used() {
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.side = Side::Scm;
        let mut rt = window(f.ide);
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.1);
        rt.update(|s, tx| crate::app::run_command(s, "workbench.action.focusSideBar", tx));
        rt.frame(0.1);
        rt.update(|s, tx| assert!(tx.focus_within("scm/show") && !s.scm.used));
        rt.update(|s, tx| crate::app::run_command(s, "workbench.view.scm", tx));
        assert!(rt.state.scm.used);
        rt.frame(0.1);
        rt.update(|_, tx| assert!(tx.focus_within("scm/refresh")));
    }

    /// Two groups, the right one in use. Rune gives the keyboard to something else if what has it
    /// goes, and an editor that gets it takes the group along.
    fn two_groups(mut ide: Ide, root: &Path) -> rune::Runtime<Ide> {
        ide.open_file(&root.join("a.txt"));
        ide.open_file(&root.join("b.txt"));
        assert!(Commands::run(&mut ide, "workbench.action.splitEditor"));
        let mut rt = crate::testing::live_window(ide);
        rt.update(|_, tx| tx.focus("editor2/code", false));
        rt.frame(0.3);
        assert!(rt.state.groups.split && rt.state.groups.focused == 1);
        rt
    }

    fn keyboard_at(rt: &mut rune::Runtime<Ide>, key: &'static str) {
        for _ in 0..3 {
            rt.update(|_, _| ());
            rt.frame(0.3);
        }
        rt.update(move |s, tx| {
            assert!(tx.focus_within(key), "{key}: it is at {:?}", tx.focused());
            assert_eq!(s.groups.focused, 1);
        });
    }

    fn wait_in(rt: &mut rune::Runtime<Ide>, want: &[&str]) {
        poll_until(&mut rt.state, |s| {
            s.scm.busy.is_none() && s.scm.seen && ids(s) == want
        });
    }

    #[test]
    fn the_keyboard_stays_as_the_first_changes_come() {
        let Some(f) = fixture() else { return };
        f.write("a.txt", "2\n");
        let mut rt = two_groups(f.ide, f.dir.path());
        rt.update(|s, tx| crate::app::run_command(s, "workbench.view.scm", tx));
        keyboard_at(&mut rt, "scm/refresh");
        wait_in(&mut rt, &["changed:a.txt"]);
        keyboard_at(&mut rt, "scm/refresh");
        assert!(rt.find("scm/tree").is_some());
    }

    /// Closes the folder or opens another with the keyboard on `from`. Where it is then: at the end
    /// of `to`, or nowhere. The left group shows an untitled document, which stays.
    fn leave_folder(from: &'static str, close: bool, menu: bool, to: Option<&'static str>) {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        f.ide.new_untitled();
        f.ide.open_file(&f.dir.path().join("b.txt"));
        assert!(Commands::run(&mut f.ide, "workbench.action.splitEditor"));
        if from.starts_with("search/") {
            f.ide.side = Side::Search;
        }
        let mut rt = crate::testing::live_window(f.ide);
        // What going to a group leaves to do is done before the next one.
        for key in ["editor2/code", from] {
            rt.frame(0.3);
            rt.update(move |_, tx| tx.focus(key, false));
            rt.frame(0.3);
        }
        keyboard_at(&mut rt, from);
        let other = tempfile::tempdir().unwrap();
        if menu {
            click(&mut rt, "menu/file");
            rt.frame(0.3);
            click(&mut rt, "menu/workbench.action.closeFolder");
        } else if close {
            rt.update(|s, tx| crate::app::run_command(s, "workbench.action.closeFolder", tx));
        } else {
            // As the dialog's answer does it.
            rt.update(|s, _| s.open_folder(other.path().to_owned()));
        }
        for _ in 0..4 {
            rt.update(|_, _| ());
            rt.frame(0.3);
        }
        press(&mut rt, Key::Text("zz".into()));
        rt.update(move |s, tx| {
            let at = tx.focused();
            match to {
                Some(to) => assert!(tx.focus_within(to), "{from} {close}: {at:?}"),
                None => assert_eq!(at, None, "{from} {close} {menu}"),
            }
            assert_eq!(s.groups.focused, 1, "{from} {close}");
            assert!(s.docs.iter().all(|d| !d.text.text.contains("zz")));
        });
    }

    #[test]
    fn the_keyboard_falls_into_no_editor_as_the_folder_goes() {
        for from in ["scm/refresh", "scm/commit", "scm/message", "scm/tree"] {
            leave_folder(from, true, false, None);
            leave_folder(from, false, false, Some("scm/show"));
        }
        leave_folder("scm/refresh", true, true, None);
        leave_folder("search/run", true, false, None);
        leave_folder("search/run", false, false, Some("search/query"));
    }

    #[test]
    fn the_keyboard_leaves_a_tree_that_an_error_hides() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        let mut rt = two_groups(f.ide, f.dir.path());
        rt.update(|_, tx| tx.focus("scm/tree", false));
        keyboard_at(&mut rt, "scm/tree");
        rt.state.scm.lost();
        assert!(!rt.state.scm.status.entries.is_empty());
        keyboard_at(&mut rt, "scm/refresh");
    }

    #[test]
    fn the_keyboard_stays_as_the_last_change_goes() {
        let Some(mut f) = fixture() else { return };
        f.write("a.txt", "2\n");
        f.show(&["changed:a.txt"]);
        let mut rt = two_groups(f.ide, f.dir.path());
        // Typing a message while an agent undoes the change.
        rt.update(|_, tx| tx.focus("scm/message", false));
        keyboard_at(&mut rt, "scm/message");
        git(&f.repo, &["checkout", "a.txt"]);
        wait_in(&mut rt, &[]);
        keyboard_at(&mut rt, "scm/message");
        fs::write(f.dir.path().join("a.txt"), "3\n").unwrap();
        wait_in(&mut rt, &["changed:a.txt"]);
        keyboard_at(&mut rt, "scm/message");
        // The tree itself goes.
        rt.update(|_, tx| tx.focus("scm/tree", false));
        keyboard_at(&mut rt, "scm/tree");
        rt.update(|s, tx| {
            s.scm.tree.select("changed:a.txt");
            crate::app::run_command(s, "git.clean", tx);
        });
        rt.frame(0.3);
        click(&mut rt, "confirm/openide.git.confirmDiscard");
        rt.frame(0.3);
        wait_in(&mut rt, &[]);
        keyboard_at(&mut rt, "scm/refresh");
    }
}
