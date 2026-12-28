//! Follow mode: what an agent changes on disk is shown in the editor as it happens.
//!
//! `Follow` is the model: what changed, from what, and what is to be shown next. `Following` holds
//! the threads and what is on screen. The watcher's batches come in through `Ide::follow_batch`,
//! before open documents are read again; `poll` moves everything on.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

use openide_agent::workspace::Workspace;
use rune::{El, TextHighlight, Transition, Tx, WakeKey, col, row, text};
use rune_kit::diff::{DiffState, FileDiff, LineKind, PreparedDiff};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, GutterLineFill, Kit, ListRow, Switch, TextRole,
};

use crate::agent_panel::visible_texts;
use crate::app::{Effect, Ide, Overlay, Wake, name, new_diff, run_command};
use crate::bulk::BUSY;
use crate::doc::{Doc, Eol, Opened, denormalise, normalise};
use crate::git::{self, GitError, Repo};
use crate::procs::agent_under;
use crate::watch::Changes;
use crate::{editor, explorer};

/// Each change is on screen at least this long before the next takes its place.
pub const MIN_SHOW: Duration = Duration::from_millis(700);
/// After this the diff gives way to the editor.
pub const SETTLE: Duration = Duration::from_secs(2);
/// More changes than this waiting are not shown one by one.
pub const BURST: usize = 5;
pub const DEFAULT_AGENTS: &[&str] = &[
    "claude", "opencode", "codex", "aider", "gemini", "amp", "goose",
];

/// Files with more text are not followed, and saves of them not remembered.
pub(crate) const MAX_TEXT: usize = 512 * 1024;
/// Text kept for baselines, and again for the session.
const MAX_BYTES: usize = 32 * 1024 * 1024;
// Fewer in tests, where each file that is written costs a slow disk a fifth of a second.
const MAX_BASELINES: usize = if cfg!(test) { 64 } else { 256 };
/// Files in the session, and files read from one batch.
const MAX_SESSION: usize = if cfg!(test) { 50 } else { 200 };
/// How long follow mode stays on after the agent ended: its last writes are still on their way.
const LINGER: Duration = Duration::from_secs(2);
/// How long the news of what the app itself renamed or deleted may take to come back.
const OWN: Duration = Duration::from_secs(3);
const UNKNOWN: &str = "its earlier text is not known";
const SCAN: Duration = Duration::from_secs(1);
const WAKE: WakeKey = WakeKey::new(0x666f_6c6c_6f77);
/// The key of the highlight on the first changed line, for scrolling to it.
pub const FIRST_LINE: &str = "follow/line";

/// Where `Change::before` comes from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Origin {
    /// The file's text just before, from a tab or from what was seen earlier.
    Known,
    /// The last commit. What was changed since then and not seen is not in it.
    Git,
    /// The file was not there.
    New,
    /// The file was there, and nobody knows with what in it.
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
    /// The line ending of the file `before` is from.
    pub eol: Eol,
    pub after_eol: Eol,
    pub origin: Origin,
    /// The file was deleted. `after` is empty.
    pub gone: bool,
}

impl Change {
    fn bytes(&self) -> usize {
        self.before.len() + self.after.len()
    }
}

/// What a file held when last seen.
struct Baseline {
    path: PathBuf,
    text: String,
    eol: Eol,
    /// The user wrote this, not an agent.
    own: bool,
}

#[derive(Default)]
pub struct Follow {
    /// What the user chose; `None` follows whenever an agent runs.
    pub forced: Option<bool>,
    /// Oldest first.
    baselines: VecDeque<Baseline>,
    /// Waiting to be shown, one per path, newest last.
    queue: Vec<Change>,
    session: Vec<Change>,
    last_shown: Option<Instant>,
    /// More changed than `session` holds.
    cut: bool,
    /// What the app itself renamed, deleted or replaced.
    own: HashMap<PathBuf, Own>,
}

struct Own {
    at: Instant,
    /// The same time, to compare with that of a file.
    clock: SystemTime,
    /// Until when the news of it may come.
    until: Instant,
    /// `text_hash` of what the app wrote, if it says: another text is another's work then.
    hash: Option<u64>,
    /// The hashes of what it wrote before that, while news of it could still come.
    earlier: Vec<u64>,
}

impl Follow {
    pub fn active(&self, builtin_running: bool, terminal_agent: bool) -> bool {
        self.forced.unwrap_or(builtin_running || terminal_agent)
    }

    /// For another folder: only the user's choice stays.
    pub fn restarted(&self) -> Follow {
        Follow {
            forced: self.forced,
            ..Follow::default()
        }
    }

    /// Records a disk change. `before` is the open text, else the baseline, else `git_head`, else
    /// empty. False, and nothing recorded, if nothing changed. The baseline becomes `after`.
    /// Each text comes with the line ending of its file.
    pub fn on_disk_change(
        &mut self,
        path: &Path,
        open_text: Option<(&str, Eol)>,
        git_head: &dyn Fn() -> Option<(String, Eol)>,
        (after, after_eol): (String, Eol),
    ) -> bool {
        let known = self.baselines.iter().find(|b| b.path == path);
        // Old news, or the user's own save coming back.
        if known.is_some_and(|b| b.text == after) {
            // Or only the line endings changed. The list says what there is now, to compare with.
            let listed = |c: &&mut Change| c.path == path && c.after == after;
            if let Some(c) = self.session.iter_mut().find(listed) {
                c.after_eol = after_eol;
            }
            return false;
        }
        let unbroken = known.is_some_and(|b| !b.own);
        let (before, eol, origin) = if let Some((text, eol)) = open_text {
            // A baseline of the same text knows the ending from before an agent changed only that.
            let eol = known.filter(|b| b.text == text).map_or(eol, |b| b.eol);
            (text.to_owned(), eol, Origin::Known)
        } else if let Some(b) = known {
            (b.text.clone(), b.eol, Origin::Known)
        } else if let Some((text, eol)) = git_head() {
            (text, eol, Origin::Git)
        } else {
            (String::new(), after_eol, Origin::New)
        };
        let same = before == after;
        self.learn(path, &after, if same { eol } else { after_eol }, false);
        if same {
            return false;
        }
        let change = Change {
            path: path.to_owned(),
            before,
            after,
            eol,
            after_eol,
            origin,
            gone: false,
        };
        let mut total = change.clone();
        if let Some(i) = self.session.iter().position(|c| c.path == path) {
            let first = self.session.remove(i);
            // Going back to `first` would lose what the user wrote since, or what nobody read.
            if unbroken || first.gone {
                (total.before, total.eol, total.origin) = (first.before, first.eol, first.origin);
            }
        }
        if total.before != total.after {
            self.session.push(total);
        }
        self.queue.retain(|c| c.path != path);
        self.queue.push(change);
        self.trim_session();
        true
    }

    /// Records that a file is gone of which nobody knows any more what the user had in it.
    fn gone_unknown(&mut self, path: &Path) {
        self.session.retain(|c| c.path != path);
        self.queue.retain(|c| c.path != path);
        self.session.push(Change {
            path: path.to_owned(),
            before: String::new(),
            after: String::new(),
            eol: Eol::Lf,
            after_eol: Eol::Lf,
            origin: Origin::Unknown,
            gone: true,
        });
        self.trim_session();
    }

    fn trim_session(&mut self) {
        let mut bytes: usize = self.session.iter().map(Change::bytes).sum();
        while self.session.len() > MAX_SESSION || bytes > MAX_BYTES {
            let oldest = self.session.remove(0);
            bytes -= oldest.bytes();
            self.cut = true;
            self.queue.retain(|c| c.path != oldest.path);
        }
    }

    /// What `on_disk_change` cannot know about the change it just recorded.
    fn note(&mut self, path: &Path, existed: bool, gone: bool) {
        for c in self.session.iter_mut().filter(|c| c.path == path) {
            c.gone = gone;
            if existed && c.origin == Origin::New {
                c.origin = Origin::Unknown;
            }
        }
        if gone {
            // There is nothing to open, and what comes back is a new file.
            self.queue.retain(|c| c.path != path);
            self.baselines.retain(|b| b.path != path);
        }
    }

    /// Whether an agent emptied the file and its earlier text is in the list.
    fn emptied(&self, path: &Path) -> bool {
        self.change(path).is_some_and(|c| c.after.is_empty()) && self.is_agents(path)
    }

    /// Remembers what the file holds, without recording a change. `own`: the user wrote it.
    pub fn learn(&mut self, path: &Path, text: &str, eol: Eol, own: bool) {
        self.baselines.retain(|b| b.path != path);
        if own {
            // What waits to be shown is no longer what the file holds.
            self.queue.retain(|c| c.path != path);
        }
        if text.len() > MAX_TEXT {
            return;
        }
        self.baselines.push_back(Baseline {
            path: path.to_owned(),
            text: text.to_owned(),
            eol,
            own,
        });
        let mut bytes: usize = self.baselines.iter().map(|b| b.text.len()).sum();
        while self.baselines.len() > MAX_BASELINES || bytes > MAX_BYTES {
            bytes -= self.baselines.pop_front().map_or(0, |b| b.text.len());
        }
    }

    /// Whether this is what the file held when last seen.
    fn is_old_news(&self, path: &Path, text: &(String, Eol)) -> bool {
        let same = |b: &Baseline| b.path == path && b.text == text.0 && b.eol == text.1;
        self.baselines.iter().any(same)
    }

    pub fn knows(&self, path: &Path) -> bool {
        self.baselines.iter().any(|b| b.path == path)
    }

    /// The next change to show: at most one per `MIN_SHOW`. Of more than `BURST` only the newest;
    /// the rest are in `session`.
    pub fn next(&mut self, now: Instant) -> Option<Change> {
        if self.queue.is_empty() || self.next_at().is_some_and(|t| now < t) {
            return None;
        }
        self.last_shown = Some(now);
        if self.queue.len() > BURST {
            let newest = self.queue.pop();
            self.queue.clear();
            return newest;
        }
        Some(self.queue.remove(0))
    }

    /// After a pause: what came first is old news by now.
    fn keep_newest(&mut self) {
        let old = self.queue.len().saturating_sub(1);
        self.queue.drain(..old);
    }

    /// Takes back what `next` gave but could not be shown, unless there is something newer.
    fn requeue(&mut self, change: Change) {
        if self.queue.iter().all(|c| c.path != change.path) {
            self.queue.insert(0, change);
        }
    }

    /// When `next` has something again, if something waits for its turn.
    fn next_at(&self) -> Option<Instant> {
        let last = self.last_shown.filter(|_| !self.queue.is_empty())?;
        Some(last + MIN_SHOW)
    }

    /// One entry per path: the first `before` and the latest `after`. The latest change is last.
    pub fn session(&self) -> &[Change] {
        &self.session
    }

    fn change(&self, path: &Path) -> Option<&Change> {
        self.session.iter().find(|c| c.path == path)
    }

    /// The first `before` for that path, as the file had it.
    pub fn revert_text(&self, path: &Path) -> Option<String> {
        self.change(path).map(|c| denormalise(&c.before, c.eol))
    }

    pub fn clear_session(&mut self) {
        self.session.clear();
        self.queue.clear();
        self.cut = false;
    }

    /// The app itself renames or deletes this, so it is no agent's work.
    pub fn own(&mut self, path: &Path) {
        self.own_text(path, None);
    }

    /// The app itself wrote the text with this `text_hash`. `learn` is not enough for many files,
    /// as it forgets the oldest.
    pub fn own_text(&mut self, path: &Path, hash: Option<u64>) {
        let at = Instant::now();
        let before = self.own.remove(path).filter(|own| at < own.until);
        let mut earlier = Vec::new();
        if let Some(own) = before.filter(|_| hash.is_some()) {
            earlier = own.earlier;
            earlier.extend(own.hash);
        }
        let own = Own {
            at,
            clock: SystemTime::now(),
            until: at + OWN,
            hash,
            earlier,
        };
        self.own.insert(path.to_owned(), own);
    }

    /// Whether an agent wrote what the file held when last seen.
    fn is_agents(&self, path: &Path) -> bool {
        self.baselines.iter().any(|b| b.path == path && !b.own)
    }

    /// Whether this is an earlier save by the user, read before the last one, which came after
    /// `asked`.
    fn is_past_save(&self, path: &Path, text: &str, asked: Instant) -> bool {
        self.own
            .get(path)
            .is_some_and(|own| own.at > asked && own.earlier.contains(&text_hash(text)))
            && !self.is_agents(path)
    }

    /// A job that held back the watcher's news since `began` has ended. News of what the app did
    /// shortly before that or meanwhile comes only now.
    pub fn waited_since(&mut self, began: Instant) {
        let now = Instant::now();
        for own in self.own.values_mut().filter(|own| own.until > began) {
            own.until = now + OWN;
        }
    }

    /// The app itself moved a file or folder. What it holds is as well known as before.
    pub fn moved(&mut self, from: &Path, to: &Path) {
        self.own(from);
        self.own(to);
        for changes in [&mut self.session, &mut self.queue] {
            let moved = |c: &Change| moved_path(&c.path, from, to);
            // One change per path: that of the file that is there now.
            let new: Vec<_> = changes.iter().filter_map(moved).collect();
            changes.retain(|c| !new.contains(&c.path));
            for c in changes {
                if let Some(path) = moved_path(&c.path, from, to) {
                    c.path = path;
                }
            }
        }
        self.baselines.retain(|b| !b.path.starts_with(to));
        for b in &mut self.baselines {
            if let Some(path) = moved_path(&b.path, from, to) {
                b.path = path;
            }
        }
    }

    /// Drops all that is known about a file or folder that is no longer there.
    pub fn forget(&mut self, path: &Path) {
        self.session.retain(|c| !c.path.starts_with(path));
        self.queue.retain(|c| !c.path.starts_with(path));
        self.baselines.retain(|b| !b.path.starts_with(path));
    }

    /// What the app did to this or to a folder above it, if that may be the news.
    fn is_own(&self, path: &Path, now: Instant) -> Option<&Own> {
        // By key: a job may have written thousands of files.
        let above = path.ancestors().filter_map(|p| self.own.get(p));
        // The latest counts: a folder may be deleted right after a file in it was written.
        above.filter(|own| now < own.until).max_by_key(|own| own.at)
    }
}

/// Where `path` is after `from` became `to`. `None` if it was not in there.
pub fn moved_path(path: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(from).ok()?;
    // Joining an empty path would add a separator.
    Some(match rest.as_os_str().is_empty() {
        true => to.to_owned(),
        false => to.join(rest),
    })
}

/// Of a text with `\n` line endings.
pub fn text_hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The first line, from 0, in which the texts differ.
pub fn first_changed_line(before: &str, after: &str) -> usize {
    if before == after {
        return 0;
    }
    // With their line ends: a last line that only gets one differs too.
    let same = before
        .split_inclusive('\n')
        .zip(after.split_inclusive('\n'));
    same.take_while(|(a, b)| a == b).count()
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Added,
    Changed,
    /// Lines are missing just above.
    Removed,
}

/// The lines of `after`, from 0, that differ from `before`.
pub(crate) fn marks(before: &str, after: &str) -> Vec<(Range<usize>, Kind)> {
    let mut found: Vec<(Range<usize>, Kind)> = Vec::new();
    for hunk in FileDiff::from_texts("", before, after).hunks {
        // The lines of `after` before this one, and since the last unchanged one.
        let mut at = hunk.new_start as usize - usize::from(hunk.new_count > 0);
        let (mut added, mut removed) = (0, 0);
        let mut end = |at: usize, added: usize, removed: usize| match (added, removed) {
            (0, 0) => {}
            (0, _) => found.push((at..at + 1, Kind::Removed)),
            (n, 0) => found.push((at - n..at, Kind::Added)),
            (n, _) => found.push((at - n..at, Kind::Changed)),
        };
        for line in &hunk.lines {
            match line.kind {
                LineKind::Added => {
                    (at, added) = (at + 1, added + 1);
                }
                LineKind::Removed => removed += 1,
                LineKind::Context => {
                    end(at, added, removed);
                    (added, removed) = (0, 0);
                    at += 1;
                }
            }
        }
        end(at, added, removed);
    }
    found
}

/// One path of a batch, with what is known about it on the UI thread.
struct Look {
    path: PathBuf,
    asked: Instant,
    /// The text of the open document before it is read again.
    open: Option<(String, Eol)>,
    /// Whether `Follow` has a baseline.
    known: bool,
    /// Whether the file was there before; `None` if the folder's files are not listed yet.
    existed: Option<bool>,
    /// False for what is only to be learned: no agent runs, or the app did it itself.
    record: bool,
    /// If the app did it, but news of it had to wait: a file written after this is another's work.
    own_until: Option<SystemTime>,
    /// The hash of what the app just wrote there. That text is no news.
    wrote: Option<u64>,
}

struct Seen {
    look: Look,
    git: Option<(String, Eol)>,
    after: (String, Eol),
    gone: bool,
    at: Option<SystemTime>,
}

#[derive(Clone, Copy)]
enum For {
    Stage,
    Marks,
    Review,
}

enum Job {
    Read(Repo, Vec<Look>),
    Diff(For, String, Change),
}

/// What became of a batch.
#[derive(Default)]
struct Batch {
    seen: Vec<Seen>,
    /// Not read: ignored, no text, too large, or too many at once.
    unread: Vec<PathBuf>,
    /// Some of those were too many.
    cut: bool,
    /// Some of those are files that may be followed another time.
    missed: bool,
}

enum Done {
    Read(Batch),
    Stage(PreparedDiff, Change),
    Marks(Vec<(Range<usize>, Kind)>, Change),
    Review(PreparedDiff, Change),
}

/// The change on screen.
struct Stage {
    path: PathBuf,
    until: Instant,
    line: usize,
    /// Counts up, so that each change gets elements of its own.
    number: u64,
}

/// The threads behind follow mode and what is on screen. A new folder starts with a new one.
#[derive(Default)]
pub struct Following {
    worker: Option<(Sender<Job>, Receiver<Done>)>,
    scanner: Option<(Sender<Vec<u32>>, Receiver<bool>)>,
    /// The shells the scanner looks below.
    shells: Vec<u32>,
    terminal_agent: bool,
    was_running: bool,
    was_active: bool,
    /// The keyboard is in the file tree.
    in_tree: bool,
    /// Turned off by hand, until an agent works or it is turned on.
    off: bool,
    /// Why nothing comes up now: the keyboard is in the editor or in the file tree, or the tab in
    /// front is unsaved, or a change of Source Control covers it.
    paused: (bool, bool, bool, bool),
    /// When an agent was last seen at work.
    last_agent: Option<Instant>,
    /// Texts that documents had before they were read again, until the watcher tells of the change.
    held: HashMap<PathBuf, (String, Eol)>,
    /// The tab follow mode opened, which the next change may take.
    preview: Option<PathBuf>,
    stage: Option<Stage>,
    shown: u64,
    diff: DiffState,
    /// The marks and the change they are for. They hold only for exactly its `after`.
    // shortcut: the marks go when the user types in the file; shift them with the edits if missed.
    marks: Vec<(Range<usize>, Kind)>,
    marked: Option<Change>,
    selected: Option<PathBuf>,
    /// The change the user is asked about. Only exactly this one gets undone.
    asked: Option<Change>,
    /// Why the last revert was not done.
    refused: Option<String>,
    review: DiffState,
    reviewed: Option<Change>,
}

impl Following {
    /// For another folder. The diffs stay, empty: a new `DiffState` starts its `rev` over, and Rune
    /// would draw rows of the old one again.
    pub fn restarted(self) -> Following {
        let (mut diff, mut review) = (self.diff, self.review);
        diff.set_files(Vec::new());
        review.set_files(Vec::new());
        Following {
            diff,
            review,
            ..Following::default()
        }
    }

    fn send(&mut self, job: Job, wake: Wake) {
        let (jobs, _) = self.worker.get_or_insert_with(|| {
            let (tx, jobs) = channel();
            let (done, rx) = channel();
            std::thread::spawn(move || {
                while let Ok(job) = jobs.recv() {
                    if done.send(work(job)).is_err() {
                        return;
                    }
                    wake();
                }
            });
            (tx, rx)
        });
        jobs.send(job).ok();
    }

    /// Has the scanner look below these shells once a second, on its own thread.
    fn scan(&mut self, shells: Vec<u32>, wake: Wake) {
        if shells == self.shells {
            return;
        }
        if shells.is_empty() {
            self.terminal_agent = false;
        }
        let (to, _) = self.scanner.get_or_insert_with(|| {
            let (tx, shells) = channel();
            let (found, rx) = channel();
            std::thread::spawn(move || scan(shells, found, wake));
            (tx, rx)
        });
        to.send(shells.clone()).ok();
        self.shells = shells;
    }

    /// Why the last revert was not done.
    #[cfg(test)]
    pub fn refused(&self) -> Option<&str> {
        self.refused.as_deref()
    }

    pub fn hold(&mut self, path: &Path, text: &str, eol: Eol) {
        if text.len() <= MAX_TEXT && !self.held.contains_key(path) {
            self.held.insert(path.to_owned(), (text.to_owned(), eol));
        }
    }

    /// The user works with this document, so no change takes its tab.
    pub fn keep(&mut self, path: &Path) {
        self.preview.take_if(|p| p == path);
    }

    /// Whether follow mode opened this tab and the user has not worked in it.
    pub fn is_preview(&self, path: &Path) -> bool {
        self.preview.as_deref() == Some(path)
    }

    /// Whether long lines wrap, in what shows now too.
    pub fn set_wrap(&mut self, wrap: bool) {
        self.diff.set_wrap(wrap);
        self.review.set_wrap(wrap);
    }

    /// The user goes somewhere else, so the diff does not come along.
    pub fn leave(&mut self) {
        self.stage = None;
    }

    #[cfg(test)]
    pub fn cover(&mut self, path: &Path) {
        self.stage = Some(Stage {
            path: path.to_owned(),
            until: Instant::now() + SETTLE,
            line: 0,
            number: 1,
        });
    }

    /// Whether a change of an agent is over the text of this file.
    pub fn covers(&self, path: &Path) -> bool {
        self.stage_for(path).is_some()
    }

    fn stage_for(&self, path: &Path) -> Option<&Stage> {
        self.stage.as_ref().filter(|s| s.path == path)
    }
}

/// Ends when its owner drops the other side. Sleeps while there is no shell.
fn scan(shells: Receiver<Vec<u32>>, found: Sender<bool>, wake: Wake) {
    // shortcut: a fixed list, as the config has no place for one; read it from there when it has.
    let names: Vec<_> = DEFAULT_AGENTS.iter().map(|n| n.to_string()).collect();
    let mut pids = Vec::new();
    let mut last = false;
    loop {
        let next = if pids.is_empty() {
            shells.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            shells.recv_timeout(SCAN)
        };
        match next {
            Ok(new) => pids = new,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = pids.iter().any(|pid| agent_under(*pid, &names));
        if now != last {
            last = now;
            if found.send(now).is_err() {
                return;
            }
            wake();
        }
    }
}

fn work(job: Job) -> Done {
    match job {
        Job::Read(repo, looks) => Done::Read(read(&repo, looks)),
        Job::Diff(For::Marks, _, c) => Done::Marks(marks(&c.before, &c.after), c),
        Job::Diff(what, id, c) => {
            let [before, after] = visible_texts(&c.before, &c.after);
            let diff = PreparedDiff::new(vec![FileDiff::from_texts(id, &before, &after)]);
            match what {
                For::Stage => Done::Stage(diff, c),
                _ => Done::Review(diff, c),
            }
        }
    }
}

/// What the files hold now, oldest change first. Leaves out what git ignores and what the editor
/// does not open.
fn read(repo: &Repo, mut looks: Vec<Look>) -> Batch {
    let root = &repo.root;
    for look in &mut looks {
        let written = || look.path.symlink_metadata().and_then(|m| m.modified()).ok();
        look.record |= look.own_until.is_some_and(|own| written() > Some(own));
    }
    // The user's own, which a job may write by the thousand, must not use up the limit.
    looks.sort_by_key(|l| !l.record);
    let mut batch = Batch::default();
    let Ok(ws) = Workspace::new(root) else {
        batch.unread = looks.into_iter().map(|l| l.path).collect();
        return batch;
    };
    let shown = not_ignored(root, &looks);
    let mut ask_git = true;
    for look in looks {
        let meta = look.path.symlink_metadata();
        // Where it leads is not looked at: that may be another computer.
        if meta.as_ref().is_ok_and(fs::Metadata::is_symlink) {
            batch.unread.push(look.path);
            continue;
        }
        let gone = meta.is_err();
        let was_there =
            look.existed == Some(true) || look.open.is_some() || look.known || look.wrote.is_some();
        // The second also refuses a way that leads out of the folder.
        let follow = if gone {
            was_there
        } else {
            shown.contains(&look.path)
        } && ws.resolve_new(&look.path.to_string_lossy()).is_ok();
        let file = meta.ok().filter(|m| m.is_file());
        if !follow || !gone && file.as_ref().is_none_or(|m| m.len() > MAX_TEXT as u64) {
            batch.missed |= follow && file.is_some();
            batch.unread.push(look.path);
            continue;
        }
        if batch.seen.len() == MAX_SESSION {
            batch.cut |= look.record;
            batch.missed = true;
            batch.unread.push(look.path);
            continue;
        }
        let (after, at) = if gone {
            ((String::new(), Eol::Lf), None)
        } else if let Ok(Opened::Doc(doc)) = Doc::open(&look.path) {
            ((doc.saved, doc.eol), doc.disk_mtime)
        } else {
            batch.missed = true;
            batch.unread.push(look.path);
            continue;
        };
        // Before it counts for the limit.
        if !gone && look.wrote == Some(text_hash(&after.0)) {
            continue;
        }
        let mut git = None;
        // The last commit is older than what the app wrote: going back to it would lose that.
        let unknown = !look.known && look.open.is_none() && look.wrote.is_none();
        if look.record && unknown && ask_git {
            let after = (!gone).then_some(after.1);
            match git_head(repo, &look.path, after) {
                Ok(text) => git = text,
                Err(RecvTimeoutError::Timeout) => ask_git = false,
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
        batch.seen.push(Seen {
            look,
            git,
            after,
            gone,
            at,
        });
    }
    batch.seen.sort_by_key(|s| s.at);
    batch
}

/// Those of the paths that the explorer would show. Lists only the folders on the way to them.
fn not_ignored(root: &Path, looks: &[Look]) -> HashSet<PathBuf> {
    let wanted: HashSet<PathBuf> = looks
        .iter()
        .flat_map(|l| l.path.ancestors().take_while(|p| *p != root))
        .map(Path::to_owned)
        .collect();
    explorer::walker_in(root, move |e| wanted.contains(e.path()))
        .build()
        .flatten()
        .map(|e| e.into_path())
        .collect()
}

/// The file in the last commit, if there is one and it is text. `after`: the ending it has now.
fn git_head(
    repo: &Repo,
    path: &Path,
    after: Option<Eol>,
) -> Result<Option<(String, Eol)>, RecvTimeoutError> {
    let Ok(rel) = path.strip_prefix(&repo.root) else {
        return Ok(None);
    };
    // `./` is from the current folder, which may be deep in the repository.
    let blob = format!("HEAD:./{}", explorer::id_of(rel));
    let Some(text) = git(repo, &["cat-file", "blob", &blob])? else {
        return Ok(None);
    };
    // Large files kept elsewhere: this only says where.
    if text.starts_with("version https://git-lfs.github.com/spec/") {
        return Ok(None);
    }
    let (text, mut eol) = normalise(&text);
    // The commit may hold LF for a file that has CRLF on disk. An agent rarely turns LF into CRLF,
    // so CRLF now means CRLF before.
    // shortcut: a file that has CRLF by .gitattributes only, and that the agent turned into LF, goes
    // back with LF; ask `git check-attr eol` if that matters.
    if eol == Eol::Lf {
        let ask = ["config", "--type=bool", "--get", "core.autocrlf"];
        // Without an answer in time the text is still worth having.
        let auto = || git(repo, &ask).ok().flatten();
        if after == Some(Eol::CrLf) || auto().is_some_and(|a| a.trim() == "true") {
            eol = Eol::CrLf;
        }
    }
    Ok(Some((text, eol)))
}

/// What git prints, if it succeeds and that is text. An error is a git that hangs.
fn git(repo: &Repo, args: &[&str]) -> Result<Option<String>, RecvTimeoutError> {
    match git::run(repo, args, b"", git::BLOB) {
        Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
        Err(GitError::Timeout) => Err(RecvTimeoutError::Timeout),
        Err(_) => Ok(None),
    }
}

impl Ide {
    pub fn follow_active(&self) -> bool {
        let agent = self.following.last_agent;
        let recent = agent.is_some_and(|at| at.elapsed() < LINGER);
        let running = self.agent.running || recent;
        self.follow.active(running, self.following.terminal_agent)
    }

    /// Sends a batch of changes to be looked at. Call it before the open documents are read again.
    pub fn follow_batch(&mut self, batch: &Changes) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let active = self.follow_active();
        let mut paths = batch.paths.clone();
        if batch.all {
            paths.extend(self.docs.iter().map(|d| d.path.clone()));
            paths.extend(self.follow.baselines.iter().map(|b| b.path.clone()));
        }
        let now = Instant::now();
        // Only here: the news waits for a job, and so do these.
        self.follow.own.retain(|_, own| now < own.until);
        let looks: Vec<_> = paths
            .into_iter()
            .filter_map(|path| {
                let id = explorer::id_of(path.strip_prefix(&root).ok()?);
                // An agent has written there since what the app wrote: if that is back, it is news.
                let agents = self.follow.is_agents(&path);
                let own =
                    (self.follow.is_own(&path, now)).filter(|own| own.hash.is_none() || !agents);
                let known = self.follow.knows(&path);
                if !active && own.is_none() && !known {
                    return None;
                }
                let wrote = own.and_then(|own| own.hash);
                // After a job it is long ago, and an agent may have been there since.
                let waited = |own: &&Own| own.hash.is_none() && own.until > own.at + OWN;
                let own_until = own.filter(waited).filter(|_| active).map(|own| own.clock);
                let doc = self.docs.iter().find(|d| d.path == path);
                let held = self.following.held.get(&path);
                let open = held
                    .cloned()
                    .or_else(|| doc.map(|d| (d.saved.clone(), d.eol)));
                Some(Look {
                    asked: now,
                    // That may be from before the app wrote.
                    open: open.filter(|_| wrote.is_none()),
                    known,
                    existed: self.file_list.has(&id),
                    record: active && (own.is_none() || wrote.is_some()),
                    own_until,
                    wrote,
                    path,
                })
            })
            .collect();
        if !looks.is_empty() {
            let wake = self.wake_handle();
            let repo = Repo {
                root,
                scrub_env: self.key_envs(),
            };
            self.following.send(Job::Read(repo, looks), wake);
        }
    }

    /// The documents were read again: what was held for this batch has been used.
    pub fn follow_batch_done(&mut self, batch: &Changes) {
        let root = self.folder.clone().unwrap_or_default();
        let waits = |p: &PathBuf| !batch.all && !batch.paths.contains(p) && p.starts_with(&root);
        self.following.held.retain(|p, _| waits(p));
    }

    /// Takes in results, and moves what is on screen along. `in_editor`: the keyboard is in the
    /// middle of the window, which then stays as it is. True if the state changed.
    pub fn follow_step(&mut self, now: Instant, in_editor: bool) -> bool {
        let wake = self.wake_handle();
        let shells = self.terminals.iter().filter_map(|t| t.pid()).collect();
        self.following.scan(shells, wake.clone());
        let mut hit = false;
        while let Some(found) =
            (self.following.scanner.as_ref()).and_then(|(_, rx)| rx.try_recv().ok())
        {
            self.following.terminal_agent = found && !self.following.shells.is_empty();
            hit = true;
        }
        let running = self.agent.running || self.following.terminal_agent;
        if running || self.following.was_running {
            self.following.last_agent = Some(now);
        }
        self.following.was_running = running;
        let active = self.follow_active();
        if active != self.following.was_active {
            self.following.was_active = active;
            hit = true;
            // Tells new files from old ones.
            if active
                && self.file_list.stale
                && let Some(root) = self.folder.clone()
            {
                self.file_list.build(root, wake.clone());
            }
        }

        if active {
            self.following.off = false;
        }
        let off = self.follow.forced == Some(false) || self.following.off;
        let covered = self.scm.shown.is_some();
        let in_editor = in_editor && self.active.is_some() && !covered;
        let in_tree = self.following.in_tree && self.active.is_some();
        let unsaved = self.active_doc().is_some_and(Doc::dirty);
        let pause = (in_editor, in_tree, unsaved, covered);
        let paused = in_editor || in_tree || unsaved || covered;
        if pause != self.following.paused {
            if !paused {
                self.follow.keep_newest();
            }
            self.following.paused = pause;
            hit = true;
        }
        if off {
            self.follow.queue.clear();
        }
        // Not for the tree: a diff that opened the first tab would go as it comes up.
        if off || in_editor || unsaved || covered {
            hit |= self.following.stage.take().is_some();
        }
        let shown = self.active_doc().map(|d| d.path.clone());
        if in_editor && shown == self.following.preview {
            // The user works in it, so it is a tab like others now.
            self.following.preview = None;
        }
        let over = |s: &Stage| s.until <= now || Some(&s.path) != shown.as_ref();
        if self.following.stage.as_ref().is_some_and(over) {
            self.following.stage = None;
            hit = true;
        }
        while let Some(done) =
            (self.following.worker.as_ref()).and_then(|(_, rx)| rx.try_recv().ok())
        {
            hit = true;
            match done {
                Done::Read(batch) => self.record(batch),
                Done::Stage(..) if off => {}
                Done::Stage(diff, change) if self.follow_may_show() => {
                    self.show_change(diff, &change, now)
                }
                Done::Stage(_, change) => self.follow.requeue(change),
                Done::Marks(marks, change) => {
                    if self.following.marked.as_ref() == Some(&change) {
                        self.following.marks = marks;
                    }
                }
                Done::Review(diff, change) => {
                    if self.following.reviewed.as_ref() == Some(&change) {
                        self.following.review.adopt_prepared(diff);
                        self.following.review.set_wrap(self.cfg.editor.word_wrap);
                    }
                }
            }
        }
        if off {
            self.follow.queue.clear();
        } else if self.follow_may_show()
            && let Some(change) = self.follow.next(now)
        {
            self.follow_diff(For::Stage, change);
        }

        let wanted = self.active_doc().and_then(|d| self.follow.change(&d.path));
        if wanted != self.following.marked.as_ref() {
            let wanted = wanted.cloned();
            self.following.marked = wanted.clone();
            self.following.marks.clear();
            if let Some(change) = wanted {
                self.follow_diff(For::Marks, change);
            }
        }
        let open = matches!(self.overlay, Overlay::Changes);
        let selected = self.following.selected.as_deref().filter(|_| open);
        let wanted = selected.and_then(|p| self.follow.change(p));
        if wanted != self.following.reviewed.as_ref() {
            let wanted = wanted.cloned();
            self.following.reviewed = wanted.clone();
            self.following.review.set_files(Vec::new());
            hit = true;
            if let Some(change) = wanted {
                self.follow_diff(For::Review, change);
            }
        }
        hit
    }

    /// Not under a dialog or menu, which may be about the tab in front, nor while paused.
    fn follow_may_show(&self) -> bool {
        self.following.paused == (false, false, false, false)
            && matches!(self.overlay, Overlay::None)
            && self.menu.is_none()
    }

    /// When `follow_step` has something to do though nothing happened.
    fn follow_deadline(&self, now: Instant) -> Option<Instant> {
        let stage = self.following.stage.as_ref().map(|s| s.until);
        let next = self.follow.next_at().filter(|_| self.follow_may_show());
        let linger = self.following.last_agent.map(|at| at + LINGER);
        let linger = linger.filter(|at| *at > now && self.following.was_active);
        [stage, next, linger].into_iter().flatten().min()
    }

    fn follow_diff(&mut self, what: For, change: Change) {
        let (id, wake) = (self.tab_id(&change.path), self.wake_handle());
        self.following.send(Job::Diff(what, id, change), wake);
    }

    fn record(&mut self, batch: Batch) {
        for path in batch.unread {
            // It changed and nobody saw to what, so what is known of it is out of date.
            self.follow.baselines.retain(|b| b.path != path);
        }
        self.follow.cut |= batch.cut;
        // Else a file passed over would count as new the next time it changes.
        if batch.missed
            && let Some(root) = self.folder.clone()
        {
            self.file_list.build(root, self.wake_handle());
        }
        for Seen {
            look,
            git,
            after,
            gone,
            ..
        } in batch.seen
        {
            // The news of the last one is still to come.
            if !gone && (self.follow).is_past_save(&look.path, &after.0, look.asked) {
                continue;
            }
            if !look.record {
                if gone {
                    self.follow.forget(&look.path);
                } else if !self.follow.is_old_news(&look.path, &after) {
                    // Else, as after a move, it is still an agent's text if it was one.
                    self.follow.learn(&look.path, &after.0, after.1, true);
                }
                continue;
            }
            if gone && look.wrote.is_some() && !self.follow.knows(&look.path) {
                self.follow.gone_unknown(&look.path);
                continue;
            }
            let emptied = self.follow.emptied(&look.path);
            let empty = after.0.is_empty();
            let git = || git.clone();
            let open = look.open.as_ref().map(|(text, eol)| (text.as_str(), *eol));
            if self.follow.on_disk_change(&look.path, open, &git, after) {
                let existed = look.existed != Some(false) || look.known || look.wrote.is_some();
                self.follow.note(&look.path, existed, gone);
            } else if gone && emptied {
                // Its text did not change, but what is written there next has the same `before`.
                self.follow.note(&look.path, true, true);
            } else if gone {
                // Else what comes back would count as a change of an empty file.
                self.follow.baselines.retain(|b| b.path != look.path);
            } else if empty {
                // As before it was deleted, so that is no change, but the file is there again.
                self.follow.note(&look.path, false, false);
            }
        }
    }

    /// Brings the file to the front under its diff. The keyboard stays where it is.
    fn show_change(&mut self, diff: PreparedDiff, change: &Change, now: Instant) {
        let group = self.groups.focused;
        let front = self.active_doc().map(|d| d.path.clone());
        let i = match self.docs.iter().position(|d| d.path == change.path) {
            // The text in it is the user's.
            Some(i) if self.docs[i].dirty() => return,
            // Nor does the focus go to the other group for it. The list has it.
            Some(i) if self.docs[i].group != group => return,
            Some(i) => i,
            None => {
                let Ok(Opened::Doc(doc)) = Doc::open(&change.path) else {
                    return;
                };
                let doc = Doc { group, ..doc };
                let preview = self.following.preview.replace(change.path.clone());
                // One in the other group stays there, as a tab like others.
                let old =
                    |d: &Doc| Some(&d.path) == preview.as_ref() && !d.dirty() && d.group == group;
                if let Some(i) = self.docs.iter().position(old) {
                    self.docs[i] = doc;
                    i
                } else {
                    self.docs.push(doc);
                    self.docs.len() - 1
                }
            }
        };
        // A choice made for the tab that was in front.
        if front.as_ref() != Some(&change.path) {
            self.agent.include_selection = None;
        }
        self.unfocus_docs();
        self.bring_to_front(i);
        self.following.shown += 1;
        self.following.diff.adopt_prepared(diff);
        self.following.diff.set_wrap(self.cfg.editor.word_wrap);
        self.following.stage = Some(Stage {
            path: change.path.clone(),
            until: now + SETTLE,
            line: first_changed_line(&change.before, &change.after),
            number: self.following.shown,
        });
        self.effects.push(Effect::ShowFollowed);
    }

    /// Turns follow mode on or off by hand, or back to by itself if that comes to the same.
    pub fn toggle_follow(&mut self) {
        let on = !self.follow_active();
        self.follow.forced = None;
        if self.follow_active() != on {
            self.follow.forced = Some(on);
        }
        self.following.off = !on;
        if !on {
            self.follow.queue.clear();
            self.following.leave();
        }
    }

    pub fn show_changes(&mut self) {
        let shown = |p: &PathBuf| self.follow.change(p).is_some();
        if !self.following.selected.as_ref().is_some_and(shown) {
            self.following.selected = self.follow.session().last().map(|c| c.path.clone());
        }
        self.following.asked = None;
        self.following.refused = None;
        self.overlay = Overlay::Changes;
    }

    /// Asks, over the list, before `target`, a file in the session, gets its earlier text back.
    pub fn ask_revert_change(&mut self) {
        let Some(path) = self.target.take() else {
            return;
        };
        self.show_changes();
        let change = self.follow.change(&path).cloned();
        let change = change.ok_or(format!("{} is not in the list.", name(&path)));
        match change.and_then(|c| self.revertible(&c).map(|_| c)) {
            Ok(change) => self.following.asked = Some(change),
            Err(e) => self.following.refused = Some(e),
        }
    }

    pub fn cancel_revert(&mut self) {
        self.following.asked = None;
    }

    /// The file as it is, or why the change cannot be undone.
    fn revertible(&self, change: &Change) -> Result<Option<Doc>, String> {
        let path = change.path.as_path();
        let file = name(path);
        if change.origin == Origin::Unknown {
            return Err(format!("Can't revert {file}: {UNKNOWN}."));
        }
        let root = self.folder.as_deref().ok_or("No folder is open.")?;
        // A link on the way there would make it another file.
        let place = Workspace::new(root)
            .map_err(|e| e.to_string())
            .and_then(|ws| ws.resolve_new(&path.to_string_lossy()));
        if !place.is_ok_and(|p| p == path) {
            return Err(format!("Can't revert {file}: it leads out of its place."));
        }
        if self.docs.iter().any(|d| d.path == path && d.dirty()) {
            return Err(format!("Can't revert {file}: it has unsaved changes."));
        }
        let again = format!("Can't revert {file}: it changed again since. Look at it first.");
        // Not only the disk: what the watcher told since has not been looked at either.
        if self.follow.change(path) != Some(change) {
            return Err(again);
        }
        match Doc::open(path) {
            Ok(Opened::Doc(doc))
                if !change.gone && (&doc.saved, doc.eol) == (&change.after, change.after_eol) =>
            {
                Ok(Some(doc))
            }
            Err(e) if change.gone && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(again),
        }
    }

    pub fn revert_change(&mut self) {
        let Some(change) = self.following.asked.take() else {
            return;
        };
        // The job could write over this right after its last look at the file, or this over it.
        if self.writing() {
            return self.following.refused = Some(BUSY.to_owned());
        }
        let now = match self.revertible(&change) {
            Ok(now) => now,
            Err(e) => return self.following.refused = Some(e),
        };
        let path = change.path;
        if change.origin == Origin::New {
            return self.effects.push(Effect::Trash(path));
        }
        let Some(before) = self.follow.revert_text(&path) else {
            return;
        };
        let written = match now {
            Some(_) => fs::write(&path, before),
            None => put_back(&path, &before),
        };
        match written {
            Ok(()) => {
                self.follow.forget(&path);
                self.follow.learn(&path, &change.before, change.eol, true);
                self.following.leave();
                self.reload_clean_docs();
            }
            Err(e) => {
                self.following.refused = Some(format!("Could not revert {}: {e}", name(&path)));
            }
        }
    }

    /// How many files changed, for the status bar.
    pub fn followed_files(&self) -> usize {
        self.follow.session().len()
    }

    /// Why follow mode brings nothing up, while it is on or still has something to bring up.
    fn follow_pause(&self) -> Option<String> {
        let why = match self.following.paused {
            _ if !self.follow_active() && self.follow.queue.is_empty() => return None,
            (true, ..) => "the editor has the keyboard".to_owned(),
            (_, true, ..) => "the file tree has the keyboard".to_owned(),
            (.., true) => "a change is open".to_owned(),
            (.., true, _) => format!("{} is unsaved", name(&self.active_doc()?.path)),
            _ => return None,
        };
        Some(format!("Follow: paused while {why}"))
    }

    /// The file with unsaved text that an agent changed below it.
    pub fn follow_conflict(&self) -> Option<String> {
        let changed = |d: &&Doc| {
            let on_disk = self.follow.baselines.iter().find(|b| b.path == d.path);
            d.dirty() && on_disk.is_some_and(|b| b.text != d.saved)
        };
        let doc = self.docs.iter().find(changed)?;
        Some(format!("{} changed on disk", name(&doc.path)))
    }
}

/// Writes a file that was deleted, but never over one that came back.
fn put_back(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    std::io::Write::write_all(&mut fs::File::create_new(path)?, text.as_bytes())
}

/// Runs in the window's `poll`, after what other threads sent was taken in.
pub fn poll(s: &mut Ide, tx: &mut Tx) -> bool {
    let now = Instant::now();
    let stage = |s: &Ide| s.following.stage.as_ref().map(|x| x.number);
    let before = stage(s);
    s.following.in_tree = tx.focus_within("explorer/tree");
    let hit = s.follow_step(now, tx.focus_within(s.editor_key("editor/pane")));
    if stage(s) != before {
        // Else Rune shows at once what no input caused.
        tx.animated();
    }
    match s.follow_deadline(now) {
        Some(at) => tx.wake_after_key(WAKE, at.saturating_duration_since(now)),
        None => tx.cancel_wake(WAKE),
    }
    hit
}

/// One point larger than in the editor, as Rune's diffs are at the default size.
pub fn diff_font(s: &Ide, k: &Kit) -> rune::TextStyle {
    editor::font(s.cfg.editor.font_size + 1.0, k)
}

/// The diff over the editor of `path`, while it shows. Rune fades it in, and out again as it goes.
pub fn diff_view(s: &Ide, path: &Path, k: &Kit) -> Option<El> {
    let stage = s.following.stage_for(path)?;
    let diff = new_diff(
        |s: &Ide| &s.following.diff,
        |s: &mut Ide| &mut s.following.diff,
    )
    .key("follow/diff")
    .code_font(diff_font(s, k))
    .scroll_bar(true)
    .build(s, k);
    let cover = col()
        .key(format!("follow/stage/{}", stage.number))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(k.c.bg_base)
        .transition(Transition::opacity())
        .child(diff);
    Some(cover)
}

/// The bars for `marks`, which are about exactly this text.
pub(crate) fn bars(marks: &[(Range<usize>, Kind)], text: &str, k: &Kit) -> Vec<GutterLineFill> {
    let last = text.matches('\n').count();
    let bar = |(lines, kind): &(Range<usize>, Kind)| {
        let color = match kind {
            Kind::Added => k.role_color(TextRole::Added),
            Kind::Changed => k.c.info.icon,
            Kind::Removed => k.role_color(TextRole::Removed),
        };
        GutterLineFill::new(lines.start.min(last), (lines.end - 1).min(last)).left_bar(3.0, color)
    };
    marks.iter().map(bar).collect()
}

/// The lines of the document that agents changed. None if its text is another by now.
pub(crate) fn marks_of<'a>(s: &'a Ide, doc: &Doc) -> &'a [(Range<usize>, Kind)] {
    let marked = s.following.marked.as_ref();
    match marked.is_some_and(|c| c.path == doc.path && c.after == doc.text.text) {
        true => &s.following.marks,
        false => &[],
    }
}

/// An invisible mark on the first line that changed, to scroll to.
pub fn first_line(s: &Ide, doc: &Doc, k: &Kit) -> Option<TextHighlight> {
    s.following.stage_for(&doc.path).map(|stage| {
        let mut lines = doc.text.text.split_inclusive('\n');
        let start = lines.by_ref().take(stage.line).map(str::len).sum();
        let len = lines.next().map_or(0, str::len);
        k.find_highlight(start..start + len, false).key(FIRST_LINE)
    })
}

/// Follow mode's part of the status bar.
pub fn status(s: &Ide, k: &Kit) -> Vec<El> {
    let mut items = Vec::new();
    if let Some(conflict) = s.follow_conflict() {
        items.push(crate::status::item("conflict", conflict, k));
    }
    let n = s.followed_files();
    if n > 0 {
        let more = if s.follow.cut { "+" } else { "" };
        let files = if n == 1 { "file" } else { "files" };
        let label = format!("{n}{more} {files} changed");
        items.push(
            Button::new(label)
                .variant(ButtonVariant::Ghost)
                .control_size(ControlSize::Small)
                .on_press(|s: &mut Ide, tx: &mut Tx| {
                    run_command(s, "openide.follow.showChanges", tx)
                })
                .build(k)
                .key("status/changes")
                // A click leaves the keyboard where it is, so closing the list gives it back there.
                .keyboard_focus_only()
                .preserve_focus_on_press(true),
        );
    }
    items.extend(
        s.follow_pause()
            .map(|t| crate::status::item("paused", t, k)),
    );
    items.push(
        Switch::new(s.follow_active())
            .label("Follow")
            .control_size(ControlSize::Small)
            .key("status/follow")
            .on_toggle_tx(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.follow.toggle", tx))
            .build(k)
            .keyboard_focus_only()
            .preserve_focus_on_press(true),
    );
    items
}

/// The list of changes, in a dialog.
pub fn view(s: &Ide, k: &Kit, layer: &mut Vec<El>) {
    if !matches!(s.overlay, Overlay::Changes) {
        return;
    }
    let selected = s.following.selected.as_ref();
    let rows = s.follow.session().iter().rev().map(|c| {
        let (id, path, target) = (s.tab_id(&c.path), c.path.clone(), c.path.clone());
        let unknown = c.origin == Origin::Unknown;
        let what = match (c.gone, c.origin) {
            (true, Origin::Unknown) => "Deleted. Can't be reverted: its earlier text is not known.",
            (_, Origin::Unknown) => {
                "New or unknown. Can't be reverted: its earlier text is not known."
            }
            (true, _) => "Deleted",
            (_, Origin::New) => "New",
            _ => "Changed",
        };
        let revert = Button::new("Revert")
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .disabled(unknown)
            .on_press(move |s: &mut Ide, tx: &mut Tx| {
                s.target = Some(target.clone());
                run_command(s, "openide.follow.revert", tx)
            })
            .build(k)
            .key(format!("follow/revert/{id}"));
        ListRow::new(&id)
            .key(format!("follow/change/{id}"))
            .description(what)
            .control_size(ControlSize::Small)
            .selected(selected == Some(&c.path))
            .trailing_accessory(revert)
            .on_press(move |s: &mut Ide| s.following.selected = Some(path.clone()))
            .build(k)
    });
    let list = col()
        .key("follow/list")
        .w(300.0)
        .h_full()
        .gap(2.0)
        .scroll(rune::ScrollSpec::default())
        .children(rows);
    let body = if s.follow.session().is_empty() {
        let none = text("There are no changes.");
        row().child(none.font(k.ty.ui).color(k.c.text_muted))
    } else {
        let diff = new_diff(
            |s: &Ide| &s.following.review,
            |s: &mut Ide| &mut s.following.review,
        )
        .key("follow/review")
        .code_font(diff_font(s, k))
        .scroll_bar(true)
        .build(s, k);
        let diff = col().grow(1.0).min_w(0.0).h_full().child(diff);
        row().gap(16.0).child(list).child(diff)
    };
    let note = |key: &str, t: String| {
        let t = text(t).key(format!("follow/{key}")).font(k.ty.ui).wrap();
        t.color(k.c.text_base)
    };
    let cut = "More files changed than fit in this list.".to_owned();
    let notes = [
        s.follow.cut.then(|| note("cut", cut)),
        s.following.refused.clone().map(|t| note("refused", t)),
    ];
    let notes = notes.into_iter().flatten();
    let clear = Button::new("Clear List")
        .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.follow.clearChanges", tx));
    Dialog::new("follow/changes", "Changes")
        .width(960.0)
        .height(600.0)
        .body_padded(true)
        .body_scrollable(false)
        .open(true)
        .on_close_tx(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.follow.closeChanges", tx))
        .child(
            col()
                .w_full()
                .h_full()
                .gap(12.0)
                .children(notes)
                .child(body.w_full().grow(1.0).min_h(0.0)),
        )
        .footer(clear.build(k).key("follow/clear"))
        .build(k, layer);
    if let Some(change) = &s.following.asked {
        question(change, k, layer);
    }
}

/// Over the list, which stays open. Rune gives the keyboard back to where it was.
fn question(change: &Change, k: &Kit, layer: &mut Vec<El>) {
    let file = name(&change.path);
    let message = match change.origin {
        Origin::New => format!("{file} was not there before. Move it to the recycle bin?"),
        Origin::Git => format!(
            "Put {file} back to the last commit? Edits made after that commit are lost, also those from before the agent."
        ),
        _ => format!("Put {file} back to what it held before the agent changed it?"),
    };
    let button = |label, variant, id: &'static str| {
        Button::new(label)
            .variant(variant)
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
    };
    let revert = button(
        "Revert",
        ButtonVariant::Contrast,
        "openide.follow.confirmRevert",
    );
    let cancel = button(
        "Cancel",
        ButtonVariant::Neutral,
        "openide.follow.cancelRevert",
    );
    Dialog::new("follow/question", message)
        .fit()
        .open(true)
        .on_close_tx(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.follow.cancelRevert", tx))
        .footer(
            row()
                .gap(8.0)
                .child(revert.key("follow/confirm-revert"))
                .child(cancel.key("follow/cancel-revert")),
        )
        .build(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use openide_agent::config::Provider;
    use std::process::{Command, Stdio};

    fn none() -> Option<(String, Eol)> {
        None
    }

    fn at(p: &str) -> PathBuf {
        PathBuf::from(p)
    }

    impl Follow {
        /// Takes a file out of the list only: it still waits to be shown.
        /// As if the app had done this long ago.
        pub(crate) fn own_since(&mut self, path: &Path, ago: Duration) {
            self.own(path);
            let own = self.own.get_mut(path).unwrap();
            own.at -= ago;
            own.until -= ago;
            own.clock -= ago;
        }

        /// Until when news of this file is the app's own work.
        pub(crate) fn owned_until(&self, path: &Path) -> Option<Instant> {
            self.own.get(path).map(|own| own.until)
        }

        pub(crate) fn unlist(&mut self, path: &Path) {
            self.session.retain(|c| c.path != path);
        }

        fn disk(&mut self, path: &str, open: Option<&str>, after: &str) -> bool {
            let open = open.map(|t| (t, Eol::Lf));
            self.on_disk_change(&at(path), open, &none, (after.to_owned(), Eol::Lf))
        }
    }

    #[test]
    fn active_rules() {
        let mut f = Follow::default();
        assert!(!f.active(false, false));
        assert!(f.active(true, false) && f.active(false, true));
        f.forced = Some(false);
        assert!(!f.active(true, true));
        f.forced = Some(true);
        assert!(f.active(false, false));
    }

    #[test]
    fn before_prefers_open_text_then_baseline_then_git() {
        let git = || Some(("git".to_owned(), Eol::Lf));
        let new = || ("new".to_owned(), Eol::Lf);
        let before = |f: &Follow| (f.session()[0].before.clone(), f.session()[0].origin);
        let mut f = Follow::default();
        f.learn(&at("a"), "seen", Eol::Lf, true);
        assert!(f.on_disk_change(&at("a"), Some(("open", Eol::Lf)), &git, new()));
        assert_eq!(before(&f), ("open".into(), Origin::Known));
        let mut f = Follow::default();
        f.learn(&at("a"), "seen", Eol::Lf, true);
        assert!(f.on_disk_change(&at("a"), None, &git, new()));
        assert_eq!(before(&f), ("seen".into(), Origin::Known));
        let mut f = Follow::default();
        assert!(f.on_disk_change(&at("a"), None, &git, new()));
        assert_eq!(before(&f), ("git".into(), Origin::Git));
        let mut f = Follow::default();
        assert!(f.on_disk_change(&at("a"), None, &none, new()));
        assert_eq!(before(&f), (String::new(), Origin::New));
    }

    #[test]
    fn no_change_is_ignored() {
        let mut f = Follow::default();
        assert!(!f.disk("a", Some("x"), "x"));
        assert!(f.session().is_empty() && f.next(Instant::now()).is_none());
    }

    #[test]
    fn second_change_diffs_against_first_after() {
        let mut f = Follow::default();
        assert!(f.disk("a", Some("A"), "B"));
        assert!(f.disk("a", None, "C"));
        let shown = f.next(Instant::now()).unwrap();
        assert_eq!((&*shown.before, &*shown.after), ("B", "C"));
        assert_eq!(f.session().len(), 1);
        assert_eq!(
            (&*f.session()[0].before, &*f.session()[0].after),
            ("A", "C")
        );
        assert_eq!(f.revert_text(&at("a")).as_deref(), Some("A"));
        // The same news twice, as when the text was read before the second event came.
        assert!(!f.disk("a", Some("B"), "C"));
        // Back to the start: nothing is left to review.
        assert!(f.disk("a", None, "A"));
        assert!(f.session().is_empty());
    }

    #[test]
    fn next_is_rate_limited() {
        let mut f = Follow::default();
        f.disk("a", None, "1");
        f.disk("b", None, "2");
        let t = Instant::now();
        assert_eq!(f.next(t).unwrap().path, at("a"));
        assert!(f.next(t + Duration::from_millis(100)).is_none());
        assert_eq!(f.next(t + MIN_SHOW).unwrap().path, at("b"));
    }

    #[test]
    fn burst_collapses() {
        let mut f = Follow::default();
        for i in 0..8 {
            f.disk(&format!("f{i}"), None, "x");
        }
        let t = Instant::now();
        assert_eq!(f.next(t).unwrap().path, at("f7"));
        assert!(f.next(t + MIN_SHOW).is_none());
        assert_eq!(f.session().len(), 8);
    }

    #[test]
    fn first_changed_line_cases() {
        for (before, after, line) in [
            ("a\nb\nc", "a\nb\nc", 0),
            ("a\nb\nc", "a\nX\nc", 1),
            ("", "a\nb", 0),
            ("a\nb\n", "a\nb\nc\n", 2),
            ("a\nb\n", "a\n", 1),
            // The last line gets a line end, and maybe more after it.
            ("a\nb", "a\nb\n", 1),
            ("a\nb", "a\nb\nc", 1),
        ] {
            assert_eq!(
                first_changed_line(before, after),
                line,
                "{before:?} {after:?}"
            );
        }
    }

    #[test]
    fn the_users_own_save_is_no_change_and_is_never_reverted() {
        let mut f = Follow::default();
        f.disk("a", Some("A"), "agent");
        f.learn(&at("a"), "mine", Eol::Lf, true);
        assert!(!f.disk("a", Some("agent"), "mine"));
        // The agent goes on from there: going back must not lose what the user wrote.
        assert!(f.disk("a", None, "agent 2"));
        assert_eq!(f.revert_text(&at("a")).as_deref(), Some("mine"));
    }

    #[test]
    fn the_last_thing_the_app_did_to_a_file_counts() {
        let mut f = Follow::default();
        f.own_text(&at("dir/a"), Some(1));
        let now = Instant::now();
        let is_own = |f: &Follow, p, now| f.is_own(&at(p), now).map(|own| own.hash);
        assert_eq!(is_own(&f, "dir/a", now), Some(Some(1)));
        assert_eq!(is_own(&f, "dir/b", now), None);
        std::thread::sleep(Duration::from_millis(2));
        f.own(&at("dir"));
        assert_eq!(is_own(&f, "dir/a", now), Some(None));
        assert_eq!(is_own(&f, "dir/a", Instant::now() + OWN), None);
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let mut f = Follow::default();
        for i in 0..MAX_SESSION + 10 {
            f.disk(&format!("f{i}"), None, "x");
        }
        assert_eq!(f.session().len(), MAX_SESSION);
        assert_eq!(f.session()[0].path, at("f10"));
        assert!(f.baselines.len() <= MAX_BASELINES);
        let big = "x".repeat(MAX_TEXT);
        for i in 0..MAX_BYTES / MAX_TEXT + 5 {
            f.disk(&format!("g{i}"), None, &big);
        }
        let held: usize = f.session.iter().map(Change::bytes).sum();
        let base: usize = f.baselines.iter().map(|b| b.text.len()).sum();
        assert!(held <= MAX_BYTES && base <= MAX_BYTES);
        f.learn(&at("g0"), &"x".repeat(MAX_TEXT + 1), Eol::Lf, true);
        assert!(!f.knows(&at("g0")));
    }

    #[test]
    fn marks_name_the_changed_lines() {
        let got = marks("a\nb\nc\nd\ne\n", "a\nX\nc\nd\nnew\ne\n");
        assert_eq!(got, [(1..2, Kind::Changed), (4..5, Kind::Added)]);
        assert_eq!(marks("a\nb\nc\n", "a\nc\n"), [(1..2, Kind::Removed)]);
        assert_eq!(marks("a\nb", "a"), [(0..1, Kind::Changed)]);
        assert!(marks("a", "a").is_empty());
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        ide: Ide,
    }

    impl Fixture {
        /// A folder with these files, and follow mode on.
        fn new(files: &[&str]) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let work = dir.path().join("work");
            fs::create_dir(&work).unwrap();
            for f in files {
                fs::write(work.join(f), "one\ntwo\n").unwrap();
            }
            Fixture::open(dir, &work)
        }

        fn open(dir: tempfile::TempDir, work: &Path) -> Fixture {
            let mut ide = Ide::new(dir.path().join("cfg/config.json"));
            ide.open_folder(work.to_owned());
            ide.follow.forced = Some(true);
            let root = ide.folder.clone().unwrap();
            let mut f = Fixture {
                _dir: dir,
                root,
                ide,
            };
            f.until(false, |s| s.file_list.has("").is_some());
            f
        }

        fn write(&self, file: &str, text: &str) {
            fs::write(self.root.join(file), text).unwrap();
        }

        fn run(&mut self, id: &str) {
            assert!(crate::commands::Commands::run(&mut self.ide, id));
        }

        fn until(&mut self, in_editor: bool, done: impl Fn(&Ide) -> bool) {
            testing::until(&mut self.ide, in_editor, done);
        }

        fn sync(&mut self, in_editor: bool) {
            testing::sync(&mut self.ide, in_editor);
        }

        fn listed(&self) -> Vec<String> {
            let ids = self.ide.follow.session().iter();
            ids.map(|c| self.ide.tab_id(&c.path)).collect()
        }

        fn tabs(&self) -> Vec<String> {
            self.ide.docs.iter().map(|d| name(&d.path)).collect()
        }

        fn revert(&mut self, file: &str) {
            self.ide.notice = None;
            self.ide.target = Some(self.root.join(file));
            self.run("openide.follow.revert");
        }

        fn confirm(&mut self) {
            assert!(self.ide.following.asked.is_some());
            self.run("openide.follow.confirmRevert");
            assert!(matches!(self.ide.overlay, Overlay::Changes));
        }

        fn confirm_move(&mut self) {
            assert!(self.ide.moving.is_some(), "{:?}", self.ide.notice);
            self.ide.overlay = Overlay::None;
            self.run("openide.move.confirm");
        }

        fn refused(&mut self, why: &str) {
            assert!(matches!(self.ide.overlay, Overlay::Changes));
            assert!(self.ide.following.asked.is_none());
            let said = self.ide.following.refused.take().unwrap();
            assert!(said.contains(why), "{said}");
        }

        /// One batch with exactly these files, and no watcher that adds to it.
        fn batch(&mut self, files: &[String]) {
            self.ide.watch = None;
            let batch = Changes {
                paths: files.iter().map(|f| self.root.join(f)).collect(),
                ..Changes::default()
            };
            self.ide.follow_batch(&batch);
            let answers = &self.ide.following.worker.as_ref().unwrap().1;
            // Marks and diffs may come first; these tests do not need them.
            let read = answers.iter().find_map(|done| match done {
                Done::Read(read) => Some(read),
                _ => None,
            });
            let read = read.unwrap();
            self.ide.record(read);
        }
    }

    fn showing(file: &'static str) -> impl Fn(&Ide) -> bool {
        move |s| {
            s.following
                .stage
                .as_ref()
                .is_some_and(|x| name(&x.path) == file)
        }
    }

    #[test]
    fn an_edit_comes_up_as_a_diff_and_settles_into_marks() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_file(&f.root.join("b.txt"));
        f.ide.docs[0].text.focused = true; // as if it had been left behind
        f.write("a.txt", "one\nTWO\n");
        f.until(false, showing("a.txt"));
        assert_eq!(f.tabs(), ["b.txt", "a.txt"]);
        assert_eq!(f.ide.active, Some(1));
        assert!(f.ide.docs.iter().all(|d| !d.text.focused));
        // Nothing here moves the keyboard.
        assert_eq!(f.ide.effects, [Effect::ShowFollowed]);
        let stage = f.ide.following.stage.as_ref().unwrap();
        // The folder is no repository: nothing is known of the text before, so all is new.
        let (until, line) = (stage.until, stage.line);
        assert_eq!(line, 0);
        f.ide.follow_step(until - Duration::from_millis(1), false);
        assert!(f.ide.following.stage.is_some());
        assert!(f.ide.follow_step(until, false));
        assert!(f.ide.following.stage.is_none());

        f.write("a.txt", "one\nTWO\nthree\n");
        f.until(false, showing("a.txt"));
        assert_eq!(f.ide.following.stage.as_ref().unwrap().line, 2);
        // The same file again while its diff shows.
        let (first, rev) = (f.ide.following.shown, f.ide.following.diff.rev());
        f.write("a.txt", "one\nTWO\nthree\nfour\n");
        f.until(false, |s| s.following.shown > first);
        assert!(f.ide.following.diff.rev() > rev, "Rune would keep old rows");
        assert_eq!(f.ide.following.stage.as_ref().unwrap().line, 3);
        f.until(false, |s| !s.following.marks.is_empty());
        assert_eq!(f.tabs(), ["b.txt", "a.txt"]);
        assert_eq!(f.listed(), ["a.txt"]);
    }

    #[test]
    fn off_it_is_a_plain_reload() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.follow.forced = None;
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("a.txt", "new\n");
        f.until(false, |s| s.docs[0].text.text == "new\n");
        assert!(f.ide.following.worker.is_none() && f.listed().is_empty());
    }

    #[test]
    fn an_open_file_diffs_against_its_text_even_if_read_again_first() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("a.txt", "one\n2\n");
        // What the built-in agent does when a tool ended, before the watcher's news.
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.docs[0].text.text, "one\n2\n");
        f.until(false, showing("a.txt"));
        let change = &f.ide.follow.session()[0];
        assert_eq!(
            (&*change.before, change.origin),
            ("one\ntwo\n", Origin::Known)
        );
        assert!(f.ide.following.held.is_empty());
        assert_eq!(f.ide.following.preview, None);
    }

    #[test]
    fn the_tab_with_the_keyboard_is_not_covered() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("b.txt", "b\n");
        f.write("a.txt", "one\nnew\n");
        f.until(true, |s| s.follow.session().len() == 2);
        f.until(true, |s| !s.following.marks.is_empty());
        assert!(f.ide.following.stage.is_none());
        assert_eq!(
            (f.tabs(), f.ide.active),
            (vec!["a.txt".to_owned()], Some(0))
        );
        assert!(
            f.ide
                .follow_pause()
                .unwrap()
                .contains("the editor has the keyboard")
        );
        // Going elsewhere brings up only the newest of what waited.
        let newest = f.ide.follow.queue.last().unwrap().path.clone();
        f.until(false, |s| s.following.stage.is_some());
        assert_eq!(f.ide.following.stage.as_ref().unwrap().path, newest);
        assert!(f.ide.follow.queue.is_empty() && f.ide.follow_pause().is_none());
        f.sync(false);
        // The user goes back into the editor while a diff is on it.
        f.until(false, showing("sync.txt"));
        f.ide.follow_step(Instant::now(), true);
        assert!(f.ide.following.stage.is_none() && f.ide.following.preview.is_none());
    }

    #[test]
    fn a_save_that_comes_back_after_an_agents_change_is_news() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.ide.docs[0].text.insert("mine ");
        f.run("workbench.action.files.save");
        f.sync(true);
        assert!(f.listed().is_empty());
        f.write("a.txt", "agent\n");
        f.until(true, |s| !s.follow.session().is_empty());
        f.write("a.txt", "mine one\ntwo\n");
        f.sync(true);
        assert!(f.listed().is_empty(), "the list keeps what is no longer so");
        assert_eq!(f.ide.docs[0].text.text, "mine one\ntwo\n");
    }

    #[test]
    fn a_save_seen_only_after_the_next_one_is_the_users() {
        const SAVE: &str = "workbench.action.files.save";
        for agents in [false, true] {
            let mut f = Fixture::new(&["a.txt"]);
            f.ide.watch = None;
            f.ide.open_file(&f.root.join("a.txt"));
            let batch = Changes {
                paths: [f.root.join("a.txt")].into(),
                ..Changes::default()
            };
            f.ide.follow_batch(&batch);
            let answers = &f.ide.following.worker.as_ref().unwrap().1;
            let Ok(Done::Read(mut read)) = answers.recv() else {
                panic!("not read")
            };
            f.ide.docs[0].text.insert("mine ");
            f.run(SAVE);
            // As if the thread had come to the file here.
            read.seen[0].after.0 = match agents {
                false => f.ide.docs[0].saved.clone(),
                true => "agent\n".to_owned(),
            };
            f.ide.docs[0].text.insert("more ");
            f.run(SAVE);
            f.ide.record(read);
            assert_eq!(f.listed().len(), usize::from(agents));
        }
    }

    #[test]
    fn unsaved_text_is_neither_covered_nor_replaced() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.ide.docs[0].text.insert("mine ");
        f.write("a.txt", "agent\n");
        f.sync(false);
        assert_eq!(f.listed(), ["a.txt"]);
        assert_eq!(f.ide.docs[0].text.text, "mine one\ntwo\n");
        assert!(f.ide.docs[0].changed_on_disk() && !showing("a.txt")(&f.ide));
        assert_eq!(f.ide.follow_conflict().unwrap(), "a.txt changed on disk");
        f.revert("a.txt");
        f.refused("unsaved");
        assert_eq!(fs::read_to_string(f.root.join("a.txt")).unwrap(), "agent\n");
    }

    #[test]
    fn the_apps_own_writes_are_not_followed() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.ide.docs[0].text.insert("mine ");
        f.run("workbench.action.files.save");
        f.ide.docs[0].text.insert("more ");
        f.ide.rename("b.txt", "c.txt");
        f.sync(false);
        assert!(f.listed().is_empty(), "{:?}", f.listed());
        assert!(f.ide.follow_conflict().is_none());
        assert!(f.ide.follow.knows(&f.root.join("c.txt")));
    }

    #[test]
    fn one_preview_tab_is_used_again_until_the_user_works_in_it() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        f.write("a.txt", "x\n");
        f.until(false, showing("a.txt"));
        f.write("b.txt", "x\n");
        f.until(false, showing("b.txt"));
        assert_eq!(f.tabs(), ["b.txt"]);
        f.ide.follow_step(Instant::now(), true);
        f.write("c.txt", "x\n");
        f.until(false, showing("c.txt"));
        assert_eq!(f.tabs(), ["b.txt", "c.txt"]);
    }

    #[test]
    fn many_files_at_once_show_one() {
        let mut f = Fixture::new(&[]);
        let files: Vec<_> = (0..50).map(|i| format!("f{i}.txt")).collect();
        for file in &files {
            f.write(file, "x");
        }
        f.batch(&files);
        assert_eq!((f.listed().len(), f.ide.follow.cut), (50, false));
        f.until(false, |s| s.following.stage.is_some());
        assert!(f.ide.follow.queue.is_empty());
        assert_eq!(f.tabs().len(), 1);
    }

    #[test]
    fn what_was_not_read_is_no_longer_known() {
        let mut f = Fixture::new(&[]);
        let files: Vec<_> = (0..MAX_SESSION + 20).map(|i| format!("f{i}.txt")).collect();
        for file in &files {
            f.write(file, "new branch\n");
        }
        for file in &files {
            let path = f.root.join(file);
            f.ide.follow.learn(&path, "old branch\n", Eol::Lf, true);
        }
        f.batch(&files);
        assert!(f.ide.follow.cut);
        assert_eq!(f.listed().len(), MAX_SESSION);
        let old = |b: &Baseline| b.text == "old branch\n";
        assert!(!f.ide.follow.baselines.iter().any(old));
        let listed = f.listed();
        let missed = files.iter().find(|n| !listed.contains(n)).unwrap().clone();
        f.write(&missed, "agent\n");
        f.batch(std::slice::from_ref(&missed));
        let change = f.ide.follow.change(&f.root.join(&missed)).unwrap();
        assert_ne!(change.origin, Origin::Known);
        // The same if it was in the list: no way back over what nobody read.
        let one = &listed[5].clone();
        f.write(one, &"x".repeat(MAX_TEXT + 1));
        f.batch(std::slice::from_ref(one));
        let id = one.clone();
        f.until(false, move |s| s.file_list.has(&id) == Some(true));
        f.write(one, "agent\n");
        f.batch(std::slice::from_ref(one));
        let change = f.ide.follow.change(&f.root.join(one)).unwrap();
        assert_eq!((&*change.before, change.origin), ("", Origin::Unknown));
        f.run("openide.follow.clearChanges");
        assert!(!f.ide.follow.cut);
    }

    #[test]
    fn the_users_own_files_do_not_push_out_an_agents() {
        let mut f = Fixture::new(&[]);
        let mut files: Vec<_> = (0..MAX_SESSION + 50).map(|i| format!("f{i}.txt")).collect();
        for file in &files {
            f.write(file, "mine");
            f.ide.follow.own(&f.root.join(file));
        }
        let agents: Vec<_> = (0..20).map(|i| format!("agent{i}.txt")).collect();
        for file in &agents {
            f.write(file, "x");
        }
        files.extend(agents);
        f.batch(&files);
        assert_eq!((f.listed().len(), f.ide.follow.cut), (20, false));
    }

    #[test]
    fn a_tab_with_unsaved_edits_stays_in_front() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.ide.docs[0].text.insert("mine ");
        f.write("b.txt", "agent\n");
        f.until(false, |s| !s.follow.session().is_empty());
        f.ide.follow_step(Instant::now() + SETTLE, false);
        assert_eq!(
            (f.tabs(), f.ide.active),
            (vec!["a.txt".to_owned()], Some(0))
        );
        assert!(f.ide.following.stage.is_none());
        assert!(f.ide.follow_pause().unwrap().contains("a.txt is unsaved"));
        // The agent ends, but its change still waits.
        let forced = f.ide.follow.forced.take();
        assert!(!f.ide.follow_active());
        assert!(f.ide.follow_pause().unwrap().contains("a.txt is unsaved"));
        f.ide.follow.forced = forced;
        f.run("workbench.action.files.save");
        f.until(false, showing("b.txt"));
    }

    #[test]
    fn what_is_not_text_or_is_ignored_is_left_out() {
        let mut f = Fixture::new(&["a.txt"]);
        // The rules of a `.gitignore` count in a repository.
        fs::create_dir_all(f.root.join(".git")).unwrap();
        fs::create_dir_all(f.root.join("out/deep")).unwrap();
        f.write(".gitignore", "out/\n*.log\n");
        f.write("out/deep/x.txt", "x");
        f.write("x.log", "x");
        f.write(".git/config", "x");
        fs::write(f.root.join("bin"), b"a\0b").unwrap();
        f.write("big.txt", &"x".repeat(MAX_TEXT + 1));
        f.sync(false);
        assert_eq!(f.listed(), [".gitignore"]);
        fs::remove_dir_all(f.root.join("out")).unwrap();
        f.sync(false);
        assert_eq!(f.listed(), [".gitignore"]);
    }

    #[test]
    fn turning_it_off_or_opening_a_folder_ends_the_diff() {
        let mut f = Fixture::new(&["a.txt"]);
        f.write("a.txt", "x\n");
        f.until(false, showing("a.txt"));
        f.ide.follow.disk("waiting", None, "x");
        f.run("openide.follow.toggle");
        assert!(f.ide.following.stage.is_none() && f.ide.follow.queue.is_empty());
        // Off by itself, so no need to force it.
        assert_eq!((f.ide.follow.forced, f.ide.follow_active()), (None, false));
        f.ide.agent.running = true;
        f.ide.follow_step(Instant::now(), false);
        assert!(f.ide.follow_active());
        f.run("openide.follow.toggle");
        assert_eq!(f.ide.follow.forced, Some(false));
        f.ide.follow_step(Instant::now(), false);
        assert!(f.ide.following.stage.is_none() && !f.ide.follow_active());

        f.run("openide.follow.toggle");
        assert_eq!(f.ide.follow.forced, None);
        f.write("a.txt", "y\n");
        f.until(false, showing("a.txt"));
        let other = f._dir.path().join("other");
        fs::create_dir(&other).unwrap();
        f.ide.open_folder(other);
        assert!(f.ide.following.stage.is_none() && f.listed().is_empty());
        f.ide.follow_step(Instant::now(), false);
        assert_eq!(f.tabs(), ["a.txt"]);
    }

    #[test]
    fn it_stays_on_for_a_moment_after_the_agent_ended() {
        let mut f = Fixture::new(&[]);
        f.ide.follow.forced = None;
        f.ide.agent.running = true;
        let now = Instant::now();
        f.ide.follow_step(now, false);
        f.ide.agent.running = false;
        f.ide.follow_step(now, false);
        assert!(f.ide.follow_active());
        assert_eq!(f.ide.follow_deadline(now), Some(now + LINGER));
        f.ide.following.last_agent = now.checked_sub(LINGER);
        f.ide.follow_step(now, false);
        assert!(!f.ide.follow_active());
    }

    #[test]
    fn a_dialog_holds_changes_back() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.overlay = Overlay::Settings;
        f.write("a.txt", "x\n");
        f.until(false, |s| !s.follow.session().is_empty());
        f.ide.follow_step(Instant::now() + SETTLE, false);
        assert!(f.ide.docs.is_empty() && !f.ide.follow.queue.is_empty());
        f.ide.overlay = Overlay::None;
        f.until(false, showing("a.txt"));
    }

    #[test]
    fn revert_puts_the_text_back_and_open_tabs_follow() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("a.txt"), "one\r\ntwo\r\n").unwrap();
        fs::write(work.join("d.txt"), "one\r\ntwo\r\n").unwrap();
        let mut f = Fixture::open(dir, &work);
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("a.txt", "one\nagent\n");
        f.until(false, showing("a.txt"));
        f.revert("a.txt");
        assert_eq!(fs::read(f.root.join("a.txt")).unwrap(), b"one\nagent\n");
        f.confirm();
        assert_eq!(f.ide.notice, None);
        assert_eq!(fs::read(f.root.join("a.txt")).unwrap(), b"one\r\ntwo\r\n");
        let doc = f.ide.active_doc().unwrap();
        assert_eq!(doc.text.text, "one\ntwo\n");
        assert!(!doc.dirty() && !doc.changed_on_disk());
        assert!(f.listed().is_empty() && f.ide.following.stage.is_none());
        f.sync(false);
        assert!(f.listed().is_empty(), "the revert was followed");

        f.ide.open_file(&f.root.join("d.txt"));
        fs::remove_file(f.root.join("d.txt")).unwrap();
        f.until(false, |s| !s.follow.session().is_empty());
        f.revert("d.txt");
        f.confirm();
        assert_eq!(fs::read(f.root.join("d.txt")).unwrap(), b"one\r\ntwo\r\n");
    }

    #[test]
    fn a_revert_is_not_tidied() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("a.txt"), "one  \r\ntwo ").unwrap();
        let mut f = Fixture::open(dir, &work);
        f.ide.cfg.editor.trim_trailing_whitespace = true;
        f.ide.cfg.editor.insert_final_newline = true;
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("a.txt", "agent  \n");
        f.until(false, showing("a.txt"));
        assert_eq!(f.ide.docs[0].text.text, "agent  \n");
        f.revert("a.txt");
        f.confirm();
        assert_eq!(fs::read(f.root.join("a.txt")).unwrap(), b"one  \r\ntwo ");
        assert_eq!(f.ide.docs[0].text.text, "one  \ntwo ");
    }

    #[test]
    fn font_size_and_wrap_reach_the_diffs() {
        let heights = [12.0, 24.0].map(|size| {
            let mut f = Fixture::new(&["a.txt"]);
            f.ide.cfg.editor.font_size = size;
            f.ide.cfg.editor.word_wrap = size == 24.0;
            f.write("a.txt", "agent\n");
            f.until(false, showing("a.txt"));
            assert_eq!(f.ide.following.diff.wrap(), size == 24.0);
            let ide = std::mem::replace(&mut f.ide, Ide::new("none".into()));
            let mut rt = testing::window(ide);
            rt.frame(0.5);
            let line = |rt: &rune::Runtime<Ide>, within: &str| {
                let all = rt.elements();
                let mut lines = all.iter().filter(|e| e.path.contains(within));
                let line = lines.find(|e| e.text.as_deref() == Some("agent"));
                line.expect(within).rect[3]
            };
            let over = line(&rt, "follow%2Fdiff");
            rt.update(|s, _| {
                s.show_changes();
                s.following.selected = Some(s.follow.session()[0].path.clone());
            });
            let start = Instant::now();
            while rt.state.following.review.files().is_empty() {
                assert!(start.elapsed().as_secs() < 30);
                rt.update(|s, _| {
                    s.follow_step(Instant::now(), false);
                });
            }
            assert_eq!(rt.state.following.review.wrap(), size == 24.0);
            rt.frame(0.5);
            assert_eq!(line(&rt, "follow%2Freview"), over);
            over
        });
        assert_eq!(heights, [20.0, 38.0]);
    }

    #[test]
    fn revert_refuses_what_changed_since() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.write("a.txt", "agent\n");
        f.until(false, showing("a.txt"));
        f.write("a.txt", "later\n");
        f.revert("a.txt");
        f.refused("changed again");
        f.write("a.txt", "agent\n");
        f.revert("a.txt");
        // Between the question and the answer.
        f.write("a.txt", "later\n");
        f.confirm();
        f.refused("changed again");
        assert_eq!(fs::read_to_string(f.root.join("a.txt")).unwrap(), "later\n");
        // The same after the watcher told of it.
        f.write("a.txt", "agent\n");
        f.until(false, |s| {
            s.follow
                .session()
                .last()
                .is_some_and(|c| c.after == "agent\n")
        });
        f.revert("a.txt");
        f.write("a.txt", "later\n");
        f.until(false, |s| {
            s.follow
                .session()
                .last()
                .is_some_and(|c| c.after == "later\n")
        });
        f.confirm();
        f.refused("changed again");
        assert_eq!(fs::read_to_string(f.root.join("a.txt")).unwrap(), "later\n");
        // Only the line endings.
        f.revert("a.txt");
        f.write("a.txt", "later\r\n");
        f.confirm();
        f.refused("changed again");
        let crlf = |s: &Ide| s.follow.session()[0].after_eol == Eol::CrLf;
        f.until(false, crlf);
        f.revert("a.txt");
        f.confirm();
        assert_eq!(fs::read(f.root.join("a.txt")).unwrap(), b"one\ntwo\n");
        f.revert("../work/other.txt");
        f.refused("not in the list");
    }

    #[test]
    fn new_deleted_and_unknown_files_revert_each_in_their_way() {
        let mut f = Fixture::new(&["old.txt", "gone.txt"]);
        f.ide.open_file(&f.root.join("gone.txt"));
        f.write("new.txt", "x\n");
        f.write("old.txt", "x\n");
        fs::remove_file(f.root.join("gone.txt")).unwrap();
        f.until(false, |s| s.follow.session().len() == 3);
        // Nobody knows what was in it, so nothing may pretend to bring that back.
        f.revert("old.txt");
        f.refused("not known");

        f.revert("new.txt");
        f.ide.effects.clear();
        f.confirm();
        assert_eq!(f.ide.effects, [Effect::Trash(f.root.join("new.txt"))]);
        // What the effect and the recycle bin do.
        f.ide.follow.own(&f.root.join("new.txt"));
        fs::remove_file(f.root.join("new.txt")).unwrap();
        f.ide.trashed(&f.root.join("new.txt"));

        f.revert("gone.txt");
        f.confirm();
        let back = fs::read_to_string(f.root.join("gone.txt")).unwrap();
        assert_eq!(back, "one\ntwo\n");
        f.sync(false);
        assert_eq!(f.listed(), ["old.txt"]);
    }

    #[test]
    fn emptied_deleted_and_written_again_a_file_keeps_its_first_text() {
        for open in [true, false] {
            let mut f = Fixture::new(&["a.txt"]);
            let path = f.root.join("a.txt");
            f.ide.follow.learn(&path, "one\ntwo\n", Eol::Lf, true);
            if open {
                f.ide.open_file(&path);
            }
            for text in [Some(""), None, Some("new\n")] {
                match text {
                    Some(text) => f.write("a.txt", text),
                    None => fs::remove_file(&path).unwrap(),
                }
                f.batch(&["a.txt".to_owned()]);
                f.ide.reload_clean_docs();
                f.ide.following.held.clear();
                let change = f.ide.follow.change(&path).unwrap();
                let got = (&*change.before, change.origin, change.gone);
                let want = ("one\ntwo\n", Origin::Known, text.is_none());
                assert_eq!(got, want, "{open} {text:?}");
            }
            f.revert("a.txt");
            f.confirm();
            assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n", "{open}");
        }
    }

    #[test]
    fn emptied_deleted_and_made_again_empty_a_file_is_there() {
        for open in [true, false] {
            let mut f = Fixture::new(&["a.txt"]);
            let path = f.root.join("a.txt");
            f.ide.follow.learn(&path, "one\ntwo\n", Eol::Lf, true);
            if open {
                f.ide.open_file(&path);
            }
            for there in [true, false, true] {
                match there {
                    true => f.write("a.txt", ""),
                    false => fs::remove_file(&path).unwrap(),
                }
                f.batch(&["a.txt".to_owned()]);
                f.ide.reload_clean_docs();
                f.ide.following.held.clear();
                let change = f.ide.follow.change(&path).unwrap();
                let got = (&*change.before, change.origin, change.gone);
                assert_eq!(got, ("one\ntwo\n", Origin::Known, !there), "{open}");
            }
            f.revert("a.txt");
            f.confirm();
            assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n", "{open}");
        }
    }

    #[test]
    fn a_change_that_comes_up_takes_the_tick_off_the_selection() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_file(&f.root.join("a.txt"));
        f.ide.toggle_selection();
        assert!(f.ide.agent.include_selection.is_some());
        f.write("b.txt", "x\n");
        f.until(false, showing("b.txt"));
        assert_eq!(f.ide.agent.include_selection, None);
        // One for the tab in front leaves it.
        f.ide.toggle_selection();
        let first = f.ide.following.shown;
        f.write("b.txt", "y\n");
        f.until(false, |s| s.following.shown > first);
        assert!(f.ide.agent.include_selection.is_some());
    }

    #[test]
    fn a_file_the_user_emptied_does_not_come_back_with_an_older_text() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = f.root.join("a.txt");
        f.ide.follow.learn(&path, "one\n", Eol::Lf, true);
        let step = |f: &mut Fixture, text: Option<&str>| {
            match text {
                Some(text) => f.write("a.txt", text),
                None => fs::remove_file(&path).unwrap(),
            }
            f.batch(&["a.txt".to_owned()]);
        };
        step(&mut f, Some(""));
        // The user saves it empty too: from here on that is the text to go back to.
        f.ide.follow.learn(&path, "", Eol::Lf, true);
        step(&mut f, None);
        step(&mut f, Some("new\n"));
        assert_ne!(f.ide.follow.change(&path).unwrap().before, "one\n");
    }

    #[test]
    fn nothing_comes_up_while_the_keyboard_is_in_the_file_tree() {
        use crate::testing::{click, window};
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        f.ide.open_for_user(&f.root.join("a.txt"));
        let c = f.root.join("c.txt");
        let mut rt = window(std::mem::replace(&mut f.ide, Ide::new("none".into())));
        // Polls as the window does.
        let run = |rt: &mut rune::Runtime<Ide>, done: &dyn Fn(&Ide) -> bool, limit| {
            let start = Instant::now();
            while !done(&rt.state) && start.elapsed() < limit {
                rt.update(|s, tx| {
                    crate::app::poll(s);
                    poll(s, tx);
                    s.run_effects(tx);
                });
                rt.frame(0.5);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let (long, short) = (Duration::from_secs(10), Duration::from_millis(700));
        run(&mut rt, &|_| false, Duration::from_millis(50));
        fs::write(&c, "agent\n").unwrap();
        run(&mut rt, &|s| s.follow.change(&c).is_some(), long);
        assert_eq!(rt.state.docs.len(), 1);
        click(&mut rt, "b.txt");
        run(&mut rt, &|_| false, short);
        assert_eq!(name(&rt.state.active_doc().unwrap().path), "b.txt");
        assert!(rt.state.follow.change(&c).is_some());
        let why = rt.state.follow_pause().unwrap();
        assert!(why.contains("the file tree has the keyboard"), "{why}");

        rt.update(|_, tx| tx.focus("agent/input", false));
        run(&mut rt, &|s| s.following.covers(&c), long);
        assert_eq!(name(&rt.state.active_doc().unwrap().path), "c.txt");
    }

    #[test]
    fn a_diff_stays_though_it_opened_the_first_tab_beside_the_file_tree() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.following.in_tree = true;
        f.write("a.txt", "one\n2\n");
        f.until(false, showing("a.txt"));
        f.sync(false);
        assert!(showing("a.txt")(&f.ide));
        // The next one waits: there is a tab now, and the user is in the tree.
        f.write("b.txt", "one\n2\n");
        f.sync(false);
        assert!(showing("a.txt")(&f.ide));
        assert_eq!(f.tabs(), ["a.txt"]);
        // Another file in front ends it.
        f.ide.open_file(&f.root.join("b.txt"));
        f.ide.follow_step(Instant::now(), false);
        assert!(f.ide.following.stage.is_none());
    }

    #[test]
    fn what_a_job_held_back_is_told_apart() {
        let now = Instant::now();
        let ago = Duration::from_secs;
        let own = |f: &mut Follow, p| f.is_own(&at(p), Instant::now()).is_some();
        let mut f = Follow::default();
        f.own_since(&at("expired"), ago(14));
        f.own_since(&at("before"), ago(12));
        // Told during the job, as when the recycle bin answers.
        f.own_since(&at("during"), ago(5));
        f.waited_since(now - ago(10));
        assert!(own(&mut f, "before") && own(&mut f, "during") && !own(&mut f, "expired"));
    }

    /// What was moved right before a long paste holds what an agent wrote there meanwhile.
    #[test]
    fn an_agents_change_during_a_job_is_not_the_users_move() {
        for folder in [true, false] {
            for agent in [true, false] {
                let mut f = Fixture::new(&["a.txt"]);
                fs::create_dir(f.root.join("src")).unwrap();
                f.ide.watch = None;
                let path = f.root.join("src/a.txt");
                fs::rename(f.root.join("a.txt"), &path).unwrap();
                f.ide.follow.learn(&path, "one\ntwo\n", Eol::Lf, true);
                let moved = f.root.join(if folder { "src" } else { "src/a.txt" });
                let old = SystemTime::now() - Duration::from_secs(if agent { 6 } else { 60 });
                f.write("src/a.txt", "agent\n");
                let file = fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(old).unwrap();
                drop(file);
                f.ide.follow.own_since(&moved, Duration::from_secs(11));
                f.ide
                    .follow
                    .waited_since(Instant::now() - Duration::from_secs(10));
                f.batch(&["src/a.txt".to_owned()]);
                assert_eq!(!f.listed().is_empty(), agent, "folder: {folder}");
                if agent {
                    f.revert("src/a.txt");
                    f.confirm();
                    assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
                }
            }
        }
    }

    #[test]
    fn an_agents_changes_move_with_the_file() {
        let mut f = Fixture::new(&["a.txt"]);
        fs::create_dir(f.root.join("src")).unwrap();
        let before = "one\ntwo\n";
        let (from, to) = (f.root.join("a.txt"), f.root.join("src/b.txt"));
        f.ide.follow.learn(&from, before, Eol::Lf, true);
        f.write("a.txt", "agent\n");
        f.batch(&["a.txt".to_owned()]);
        assert_eq!(f.ide.follow.queue.len(), 1);
        // One that was deleted there gives way.
        f.ide.follow.learn(&to, "old\n", Eol::Lf, false);
        f.batch(&["src/b.txt".to_owned()]);
        assert_eq!(f.listed(), ["a.txt", "src/b.txt"]);

        f.ide.rename("a.txt", "b.txt");
        f.ide.ask_move("b.txt", "src");
        f.confirm_move();
        assert_eq!(f.listed(), ["src/b.txt"]);
        assert_eq!(f.ide.follow.queue[0].path, to);
        // The watcher's news of it changes nothing.
        f.batch(&["a.txt", "b.txt", "src/b.txt"].map(str::to_owned));
        assert_eq!(f.listed(), ["src/b.txt"]);
        assert_eq!(f.ide.follow.queue.len(), 1);
        // Another change by the agent still goes back to the first text.
        f.write("src/b.txt", "agent 2\n");
        f.ide.follow.own.clear();
        f.batch(&["src/b.txt".to_owned()]);
        let change = f.ide.follow.change(&to).unwrap();
        assert_eq!((&*change.before, &*change.after), (before, "agent 2\n"));
        f.revert("src/b.txt");
        f.confirm();
        assert_eq!(fs::read_to_string(&to).unwrap(), before);
        assert!(!from.exists());
    }

    #[test]
    fn a_tab_that_is_being_saved_as_is_not_taken_over() {
        use crate::save::Then;
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.write("a.txt", "x\n");
        f.until(false, showing("a.txt"));
        let doc = f.root.join("a.txt");
        f.run("workbench.action.files.saveAs");
        // The dialog is open, and the agent goes on.
        f.write("b.txt", "x\n");
        f.until(false, showing("b.txt"));
        assert_eq!(f.tabs(), ["a.txt", "b.txt"]);
        f.ide.effects.clear();
        f.ide.save_as(&doc, &f.root.join("copy.txt"), Then::Stay);
        assert_eq!(f.tabs(), ["copy.txt", "b.txt"]);
        // The keyboard goes to the editor, which must show what was saved.
        assert_eq!(f.ide.active, Some(0));
        assert_eq!(f.ide.effects, [Effect::Focus("editor/code")]);
        assert_eq!(fs::read_to_string(f.root.join("copy.txt")).unwrap(), "x\n");
    }

    #[test]
    fn git_gets_no_key() {
        let mut f = Fixture::new(&["a.txt"]);
        let (tx, jobs) = channel();
        f.ide.following.worker = Some((tx, channel().1));
        // Set by cargo for every test.
        f.ide.cfg.providers = vec![Provider {
            name: "p".into(),
            base_url: "http://localhost".into(),
            key_env: Some("CARGO_PKG_NAME".into()),
            models: Vec::new(),
        }];
        f.ide.follow_batch(&Changes {
            paths: [f.root.join("a.txt")].into(),
            ..Changes::default()
        });
        let Ok(Job::Read(repo, _)) = jobs.try_recv() else {
            panic!("nothing is read")
        };
        let Some((_dir, other)) = testing::repo() else {
            return;
        };
        let repo = Repo {
            root: other.root,
            ..repo
        };
        // The app waits only briefly, which can be too short beside other tests.
        let start = Instant::now();
        let env = loop {
            match git(&repo, &["-c", "alias.e=!env", "e"]) {
                Err(_) if start.elapsed().as_secs() < 30 => {}
                got => break got.unwrap().unwrap(),
            }
        };
        assert!(env.contains("GIT_TERMINAL_PROMPT=") && !env.contains("CARGO_PKG_NAME="));
    }

    #[test]
    fn a_closed_file_diffs_against_the_last_commit() {
        let dir = tempfile::tempdir().unwrap();
        // The folder opened may be deep in the repository.
        let work = dir.path().join("repo/sub");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("a.txt"), "one\ntwo\n").unwrap();
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=none"])
                .args(args)
                .current_dir(&work)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            assert!(done.unwrap().success(), "{args:?}");
        };
        git(&["init"]);
        git(&["add", "."]);
        git(&["commit", "-m", "one"]);
        let mut f = Fixture::open(dir, &work);
        f.write("a.txt", "one\nTWO\n");
        f.until(false, showing("a.txt"));
        let change = &f.ide.follow.session()[0];
        assert_eq!(
            (&*change.before, change.origin),
            ("one\ntwo\n", Origin::Git)
        );
        assert_eq!(f.ide.following.stage.as_ref().unwrap().line, 1);
        f.revert("a.txt");
        assert_eq!(f.ide.following.asked.as_ref().unwrap().origin, Origin::Git);
        f.run("openide.follow.cancelRevert");
        assert!(matches!(f.ide.overlay, Overlay::Changes));

        let repo = Repo {
            root: f.root.clone(),
            scrub_env: Vec::new(),
        };
        // Git keeps LF. What the disk had shows in what is there now, or in the settings.
        let eol = |after| {
            let head = git_head(&repo, &f.root.join("a.txt"), after);
            head.unwrap().unwrap().1
        };
        git(&["config", "core.autocrlf", "false"]);
        assert_eq!(eol(Some(Eol::CrLf)), Eol::CrLf);
        assert_eq!(eol(Some(Eol::Lf)), Eol::Lf);
        git(&["config", "core.autocrlf", "true"]);
        // The agent wrote LF, or deleted the file.
        assert_eq!(eol(Some(Eol::Lf)), Eol::CrLf);
        assert_eq!(eol(None), Eol::CrLf);
        git(&["config", "core.autocrlf", "yes"]);
        assert_eq!(eol(None), Eol::CrLf);
        git(&["config", "core.autocrlf", "input"]);
        assert_eq!(eol(None), Eol::Lf);
        fs::write(
            work.join("big"),
            "version https://git-lfs.github.com/spec/v1\noid x\n",
        )
        .unwrap();
        git(&["add", "big"]);
        git(&["commit", "-m", "two"]);
        let head = git_head(&repo, &f.root.join("big"), None);
        assert_eq!(head.unwrap(), None);
    }

    /// `a.txt` and `b.txt` side by side, the second with the focus.
    fn split() -> Fixture {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        for file in ["a.txt", "b.txt"] {
            f.ide.open_file(&f.root.join(file));
        }
        f.ide.split_editor();
        f.ide.effects.clear();
        f
    }

    #[test]
    fn follow_mode_stays_out_of_the_group_with_the_keyboard() {
        let mut f = split();
        f.write("c.txt", "c\n");
        f.until(true, |s| s.follow.session().len() == 1);
        for _ in 0..100 {
            crate::app::poll(&mut f.ide);
            f.ide.follow_step(Instant::now(), true);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(f.tabs(), ["a.txt", "b.txt"]);
        assert_eq!((f.ide.active, f.ide.groups.focused), (Some(1), 1));
        assert_eq!(
            f.ide.groups.other_front.as_ref(),
            Some(&f.root.join("a.txt"))
        );
        // Once the keyboard is elsewhere it comes up in the group that has the focus.
        f.until(false, showing("c.txt"));
        assert_eq!(f.tabs(), ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(f.ide.docs[2].group, 1);
        assert_eq!((f.ide.active, f.ide.groups.focused), (Some(2), 1));
        // Its tab stays where it is when the user goes to the other group.
        f.ide.focus_group(0);
        f.write("d.txt", "d\n");
        f.until(false, showing("d.txt"));
        assert_eq!(f.tabs(), ["a.txt", "b.txt", "c.txt", "d.txt"]);
        assert_eq!(f.ide.docs[3].group, 0);
    }

    #[test]
    fn a_change_in_the_other_group_is_only_listed() {
        let mut f = split();
        f.write("a.txt", "one\nTWO\n");
        f.until(false, |s| s.follow.session().len() == 1);
        f.sync(false);
        assert_eq!(f.listed(), ["a.txt"]);
        assert_eq!((f.ide.active, f.ide.groups.focused), (Some(1), 1));
        assert_eq!(
            f.ide.groups.other_front.as_ref(),
            Some(&f.root.join("a.txt"))
        );
        // It is read again all the same.
        assert_eq!(f.ide.docs[0].text.text, "one\nTWO\n");
    }

    #[test]
    fn follow_modes_preview_and_the_users_do_not_fight() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        f.ide.preview_file(&f.root.join("a.txt"));
        // An agent's file never takes the user's tab,
        f.write("b.txt", "one\nB\n");
        f.until(false, showing("b.txt"));
        assert_eq!(f.tabs(), ["a.txt", "b.txt"]);
        // nor the user's next file the agent's.
        f.ide.preview_file(&f.root.join("c.txt"));
        assert_eq!(f.tabs(), ["c.txt", "b.txt"]);
        f.write("d.txt", "one\nD\n");
        f.until(false, showing("d.txt"));
        assert_eq!(f.tabs(), ["c.txt", "d.txt"]);
        assert!(f.ide.docs[0].is_preview() && !f.ide.docs[1].is_preview());
        // The user's own tab comes up for a change in it, and stays the user's.
        f.write("c.txt", "one\nC\n");
        f.until(false, showing("c.txt"));
        assert_eq!(f.tabs(), ["c.txt", "d.txt"]);
        assert!(f.ide.docs[0].is_preview());
        assert!(!f.ide.following.is_preview(&f.root.join("c.txt")));
        // One that the user comes to is nobody's preview any more.
        f.ide.preview_for_user(&f.root.join("d.txt"));
        f.ide.preview_for_user(&f.root.join("a.txt"));
        assert_eq!(f.tabs(), ["a.txt", "d.txt"]);
        assert_eq!(f.ide.following.preview, None);
    }
}
