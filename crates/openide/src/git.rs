//! Running git and reading what it prints. The app starts git nowhere else.
//!
//! The folder and its `.git/config` may come from a stranger, so git gets no shell, no key and no
//! terminal, what would run a program from there is off, and `local_only` refuses a repository that
//! would make git contact another computer. What looks at the files also asks `index_only_here`.
//!
//! What is left, as there is no switch for it: `status` runs the filters (`filter.<name>.clean` and
//! `.process`) that the repository's own config names, and those that the `.git/config` of a
//! checked-in submodule names (not those of another repository that is just in the folder). And the
//! `.git` and the index of such a submodule are not checked, so they can name a network path. So call
//! `status` only once the user has opened Source Control.
//!
//! `stage`, `unstage`, `discard`, `commit` and `switch` run filters and hooks too, as the user's own
//! git does: only for a button that the user pressed.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use openide_agent::tools::{self, in_git_repo, prepare};
use openide_agent::workspace::is_temp;

use crate::agent_panel::visible;
use crate::follow::MAX_TEXT;
use crate::output::{clean_start, without_logins};

/// Before the arguments of every call.
const SAFE: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    // Else a folder with the files of a repository in it brings its own settings.
    "-c",
    "safe.bareRepository=explicit",
    "--literal-pathspecs",
];
const ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GCM_INTERACTIVE", "never"),
    // Never asks a server for a file that a partial clone lacks.
    ("GIT_NO_LAZY_FETCH", "1"),
    // Else `status` writes the index, which runs a hook and wakes the watcher.
    ("GIT_OPTIONAL_LOCKS", "0"),
    // `NoRepository` is known by git's words.
    ("LANGUAGE", "en"),
];
const STATUS_ARGS: &[&str] = &[
    "status",
    "--porcelain=v2",
    "-z",
    "--branch",
    "--untracked-files=all",
    "--",
    ".",
];
const STATUS: Limit = Limit {
    time: Duration::from_secs(10),
    bytes: 8 * 1024 * 1024,
};
/// For the names of all files in the repository.
const INDEX: Limit = Limit {
    time: Duration::from_secs(10),
    bytes: 64 * 1024 * 1024,
};
/// For what changes the index or the files.
const CHANGE: Limit = Limit {
    time: Duration::from_secs(30),
    bytes: BLOB.bytes,
};
/// The repository's hooks take their time.
const COMMIT: Limit = Limit {
    time: Duration::from_secs(120),
    bytes: BLOB.bytes,
};
/// It may write every file of the project.
const SWITCH: Limit = Limit {
    time: Duration::from_secs(60),
    bytes: BLOB.bytes,
};
/// How long another git may take to replace the settings.
const AGAIN: Duration = Duration::from_millis(200);
/// For one file, and for short answers.
pub const BLOB: Limit = Limit {
    time: Duration::from_secs(2),
    bytes: MAX_TEXT,
};
const MAX_ENTRIES: usize = 5_000;
const MAX_ERROR: usize = 500;
/// Of what hooks say: many print a line for each check, and the reason comes last.
const MAX_LAST: usize = 2_000;
const TURN: Duration = Duration::from_millis(10);
/// For so many turns the output of a git that has ended may be silent: a program that a hook left
/// running can hold it open. Not a time, which also runs while the computer sleeps.
const QUIET: u32 = 50;
/// Settings files, and folders of objects, that one repository may name.
const MAX_FILES: usize = 20;
const MAX_FILE: u64 = 1024 * 1024;
/// What git opens in the folder of a repository.
const OPENED: &[&str] = &[
    "HEAD",
    "hooks",
    "index",
    "info",
    "info/attributes",
    "info/exclude",
    "info/sparse-checkout",
    "logs",
    "objects",
    "packed-refs",
    "refs",
    "refs/heads",
    "reftable",
    "shallow",
];
/// Settings that name a file which git opens for one of our commands.
const PATHS: &[&[u8]] = &[
    b"core.excludesfile",
    b"core.attributesfile",
    b"core.hookspath",
    b"diff.orderfile",
];
/// May stand before any setting that is a path.
const OPTIONAL: &[u8] = b":(optional)";

#[derive(Clone, Debug, PartialEq)]
pub enum GitError {
    Missing,
    NoRepository,
    Timeout,
    TooLong,
    /// The answer is not UTF-8.
    NotText,
    /// What git said, fit to be shown.
    Failed(String),
    /// The commit is made, but a hook that ran after it had to be stopped.
    HookStopped,
}

pub struct Limit {
    pub time: Duration,
    pub bytes: usize,
}

#[derive(Clone, Debug)]
pub struct Repo {
    /// The open folder, which may be below the repository's root.
    pub root: PathBuf,
    /// The variables that hold the providers' keys.
    pub scrub_env: Vec<String>,
}

fn failed(said: &str) -> GitError {
    let said = visible(&without_logins(said.trim()));
    let to = said.floor_char_boundary(MAX_ERROR);
    let cut = if to < said.len() { "\u{2026}" } else { "" };
    GitError::Failed(format!("{}{cut}", &said[..to]))
}

/// The end of what hooks said.
fn failed_last(said: &str) -> GitError {
    let said = visible(&without_logins(said.trim()));
    let from = said.ceil_char_boundary(said.len().saturating_sub(MAX_LAST));
    let cut = if from > 0 { "\u{2026}" } else { "" };
    GitError::Failed(format!("{cut}{}", &said[from..]))
}

/// What a path is, not what a link leads to, and for a file that was read its size and time.
type Stamp = Option<(fs::FileType, Option<(u64, Option<SystemTime>)>)>;

/// Paths that were looked at, and whether they were read.
type Looked = Vec<(PathBuf, bool, Stamp)>;

/// The folders whose repository names only places on this computer, while these paths stay so.
static LOCAL: Mutex<BTreeMap<PathBuf, Looked>> = Mutex::new(BTreeMap::new());

fn stamp(path: &Path, was_read: bool) -> Stamp {
    let meta = path.symlink_metadata().ok()?;
    let text = (was_read && meta.is_file()).then(|| (meta.len(), meta.modified().ok()));
    Some((meta.file_type(), text))
}

fn unknown() -> GitError {
    failed("This repository's settings cannot be checked.")
}

/// Refuses a repository that has git open a file on another computer: Windows may log in there,
/// and `head` is asked for as soon as a folder opens. Git itself is not started in the folder for
/// this. What is not understood for sure is refused too: where this and git differ on what a name
/// means, a stranger can hide one.
// shortcut: links deeper in `.git`, such as a single branch, and links in the project itself are not
// looked for; walk all of `.git` if unpacked archives with links in them turn out to matter.
fn local_only(repo: &Repo) -> Result<(), GitError> {
    let known = || LOCAL.lock().unwrap_or_else(PoisonError::into_inner);
    let same = |l: &Looked| l.iter().all(|(p, r, was)| stamp(p, *r) == *was);
    if known().get(&repo.root).is_some_and(same) {
        return Ok(());
    }
    let mut check = Check {
        repo,
        looked: Vec::new(),
    };
    check.all()?;
    known().insert(repo.root.clone(), check.looked);
    Ok(())
}

struct Check<'a> {
    repo: &'a Repo,
    looked: Looked,
}

impl Check<'_> {
    /// `None` if there is nothing. A link is refused, and where it leads is not looked at.
    fn look(&mut self, path: &Path, reads: bool) -> Result<Option<fs::Metadata>, GitError> {
        self.looked
            .push((path.to_owned(), reads, stamp(path, reads)));
        match path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => Err(unknown()),
            Ok(meta) => Ok(Some(meta)),
            Err(e) => match e.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(None),
                _ => Err(unknown()),
            },
        }
    }

    fn read(&mut self, path: &Path) -> Result<Option<Vec<u8>>, GitError> {
        let Some(meta) = self.look(path, true)?.filter(fs::Metadata::is_file) else {
            return Ok(None);
        };
        if meta.len() > MAX_FILE {
            return Err(unknown());
        }
        let bytes = fs::read(path).map_err(|_| unknown())?;
        // For git a text can end there.
        match bytes.contains(&0) {
            true => Err(unknown()),
            false => Ok(Some(bytes)),
        }
    }

    /// What `named` means to git if it is relative to `folder`. No link is on the way there.
    fn place(&mut self, folder: &Path, named: &[u8]) -> Result<PathBuf, GitError> {
        let named = str::from_utf8(named).map_err(|_| unknown())?;
        let slashes = named.replace('\\', "/");
        if slashes.starts_with("//") || slashes.starts_with("/??/") {
            return Err(failed("This repository points to a network path."));
        }
        let (mut at, rest) = if cfg!(windows)
            && let [drive, b':', b'/' | b'\\', ..] = named.as_bytes()
            && drive.is_ascii_alphabetic()
        {
            (PathBuf::from(&named[..3]), &named[3..])
        } else if cfg!(not(windows))
            && let Some(rest) = named.strip_prefix('/')
        {
            (PathBuf::from("/"), rest)
        } else {
            (folder.to_owned(), named)
        };
        // `~` and `%(prefix)`, which only settings have, a path from the root of some drive, a
        // drive's own folder, and names that Windows changes.
        let odd = |c: char| c.is_control() || (cfg!(windows) && r#":*?"<>|"#.contains(c));
        let changed = |part: &str| {
            part.starts_with(' ')
                || part.ends_with(' ')
                || part.ends_with('.') && part != "." && part != ".."
        };
        if rest.is_empty()
            || rest.starts_with(['~', '%', '/'])
            || cfg!(windows) && rest.starts_with('\\')
            || rest.contains(odd)
            || rest.split(['/', '\\']).any(changed)
        {
            return Err(unknown());
        }
        for part in Path::new(rest).components() {
            match part {
                Component::Normal(name) => at.push(name),
                Component::ParentDir => {
                    at.pop();
                }
                Component::CurDir => continue,
                _ => return Err(unknown()),
            }
            // The user chose the way to the open folder.
            if !self.repo.root.starts_with(&at) {
                self.look(&at, false)?;
            }
        }
        Ok(at)
    }

    /// The same for a setting, where `~/` is the user's home. Elsewhere it is a folder called `~`.
    fn setting(&mut self, folder: &Path, value: &[u8]) -> Result<PathBuf, GitError> {
        match value.strip_prefix(b"~/") {
            Some(rest) if rest.contains(&b':') => Err(unknown()),
            Some(rest) => self.place(&home().ok_or_else(unknown)?, rest),
            None => self.place(folder, value),
        }
    }

    /// For a place that git reads on from. It must be there, else git may have another name for it.
    fn found(&mut self, place: PathBuf) -> Result<PathBuf, GitError> {
        match self.look(&place, false)? {
            Some(_) => Ok(place),
            None => Err(unknown()),
        }
    }

    /// The folder that the worktree `git_dir` shares with the others, if it is one.
    fn common_dir(&mut self, git_dir: &Path) -> Result<Option<PathBuf>, GitError> {
        let Some(named) = self.read(&git_dir.join("commondir"))? else {
            return Ok(None);
        };
        let place = self.place(git_dir, line(&named))?;
        self.found(place).map(Some)
    }

    /// Git also looks whether a folder itself holds a repository, before it refuses that. Inside a
    /// `.git` it does not refuse all of them.
    fn bare(&mut self, folder: &Path) -> Result<(), GitError> {
        if self.look(&folder.join("HEAD"), false)?.is_some() {
            if folder.iter().any(|part| part.eq_ignore_ascii_case(".git")) {
                return Err(unknown());
            }
            self.common_dir(folder)?;
        }
        Ok(())
    }

    fn all(&mut self) -> Result<(), GitError> {
        let root = &self.repo.root;
        let (mut configs, mut objects) = (Vec::new(), Vec::new());
        let (mut git_dirs, mut tops) = (Vec::new(), vec![root.clone()]);
        for above in root.ancestors() {
            let dot = above.join(".git");
            let link = self.read(&dot)?;
            let git_dir = if let Some(text) = &link {
                let named = text.strip_prefix(b"gitdir: ").ok_or_else(unknown)?;
                let place = self.place(above, line(named))?;
                self.found(place)?
            } else if self.look(&dot, false)?.is_some() {
                dot
            } else {
                self.bare(above)?;
                continue;
            };
            let common = self.common_dir(&git_dir)?.unwrap_or(git_dir.clone());
            for (folder, name) in [&git_dir, &common]
                .into_iter()
                .flat_map(|f| OPENED.iter().map(move |n| (f, n)))
            {
                self.look(&folder.join(name), false)?;
            }
            configs.extend([common.join("config"), git_dir.join("config.worktree")]);
            objects.push(common.join("objects"));
            git_dirs.extend([git_dir.clone(), common.clone()]);
            tops.push(above.to_owned());

            // Git goes no further up if it takes this for a repository. If in doubt, both count.
            let head = self.read(&git_dir.join("HEAD"))?.unwrap_or_default();
            let id = line(&head);
            let valid = head.starts_with(b"ref: refs/")
                || matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit);
            let mut has = |name| {
                let meta = self.look(&common.join(name), false);
                meta.map(|m| m.is_some_and(|m| m.is_dir()))
            };
            if link.is_some() || valid && has("objects")? && has("refs")? {
                break;
            }
            self.bare(above)?;
        }

        let mut relative = Vec::new();
        let mut at = 0;
        while let Some(file) = configs.get(at).cloned() {
            at += 1;
            if at > MAX_FILES {
                return Err(unknown());
            }
            if self.read(&file)?.is_none() {
                continue;
            }
            let folder = file.parent().unwrap_or(&file);
            for (key, value) in settings(self.repo, &std::env::temp_dir(), &file)? {
                if key == b"include.path"
                    || key.starts_with(b"includeif.") && key.ends_with(b".path")
                {
                    let place = self.setting(folder, &value)?;
                    // Git passes over one that is not there.
                    if self.look(&place, false)?.is_some() && !configs.contains(&place) {
                        configs.push(place);
                    }
                } else if key == b"core.worktree" {
                    // From the repository's folder, also in a file that is included.
                    for git_dir in &git_dirs {
                        tops.push(self.place(git_dir, &value)?);
                    }
                } else if key == b"extensions.refstorage" {
                    // It can also name a place.
                    if value != b"files" && value != b"reftable" {
                        return Err(unknown());
                    }
                } else if value.starts_with(OPTIONAL) || PATHS.contains(&&*key) {
                    // Git looks for an optional file as soon as it reads the setting.
                    let path = value.strip_prefix(OPTIONAL).unwrap_or(&value);
                    // The second is how one says "none", also on Windows.
                    if !path.is_empty() && path != b"/dev/null" {
                        relative.push(path.to_vec());
                    }
                }
            }
        }
        // They start where git runs or at the top of the files, depending on the command.
        for path in &relative {
            for top in &tops {
                self.setting(top, path)?;
            }
        }

        let mut at = 0;
        while let Some(folder) = objects.get(at).cloned() {
            at += 1;
            if at > MAX_FILES {
                return Err(unknown());
            }
            for name in ["info", "pack"] {
                self.look(&folder.join(name), false)?;
            }
            let more = self.read(&folder.join("info/alternates"))?;
            for line in more.unwrap_or_default().split(|b| *b == b'\n') {
                if line.is_empty() || line.starts_with(b"#") {
                    continue;
                }
                // A quoted one can spell its slashes in other ways, and is rare.
                if line.starts_with(b"\"") {
                    return Err(unknown());
                }
                let place = self.place(&folder, line)?;
                let place = self.found(place)?;
                if !objects.contains(&place) {
                    objects.push(place);
                }
            }
        }
        Ok(())
    }
}

/// A file's only line, as git reads `.git` and `commondir`.
fn line(text: &[u8]) -> &[u8] {
    let end = text.iter().rposition(|b| !matches!(b, b'\r' | b'\n'));
    &text[..end.map_or(0, |at| at + 1)]
}

/// What `~` means to git. `None` if that depends on its version.
fn home() -> Option<PathBuf> {
    let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    let mut all = vec![var("HOME")];
    if cfg!(windows) {
        let drive = var("HOMEDRIVE").zip(var("HOMEPATH"));
        all.push(drive.map(|(mut drive, path)| {
            drive.push(path);
            drive
        }));
        all.push(var("USERPROFILE"));
    }
    let mut all = all.into_iter().flatten().map(PathBuf::from);
    let first = all.next()?;
    (first.is_absolute() && all.all(|other| same_home(&other, &first))).then_some(first)
}

/// Whether two variables name one folder.
fn same_home(a: &Path, b: &Path) -> bool {
    let plain = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
    a == b || cfg!(windows) && plain(a) == plain(b)
}

/// A key and its value.
type Setting = (Vec<u8>, Vec<u8>);

/// What the settings file `file` says, without those it names. Sections and keys are in small
/// letters. `from`: where git runs. A repository there does not count.
fn settings(repo: &Repo, from: &Path, file: &Path) -> Result<Vec<Setting>, GitError> {
    let elsewhere = Repo {
        root: from.to_owned(),
        scrub_env: repo.scrub_env.clone(),
    };
    let file = file.to_str().ok_or_else(unknown)?;
    let nowhere = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let args = ["config", "--no-includes", "--file", file, "-z", "--list"];
    let args = [&["--git-dir", nowhere], &args[..]].concat();
    let out = start(&elsewhere, &args, b"", BLOB)?.answer()?;
    let each = out.split(|b| *b == 0).filter(|e| !e.is_empty());
    let each = each.map(|e| {
        let end = e.iter().position(|b| *b == b'\n').unwrap_or(e.len());
        (e[..end].to_vec(), e.get(end + 1..).unwrap_or(b"").to_vec())
    });
    Ok(each.collect())
}

/// Variables of the user's shell that make git work elsewhere, with other settings, or say more.
/// `names` are those that are set.
fn unwanted(names: impl Iterator<Item = OsString>) -> impl Iterator<Item = OsString> {
    names.filter(|name| {
        let name = name.to_string_lossy().to_ascii_uppercase();
        let these = [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_CONFIG",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_COMMON_DIR",
            "GIT_NAMESPACE",
            "GIT_REFERENCE_BACKEND",
            "GIT_CURL_VERBOSE",
        ];
        let kinds = ["GIT_CONFIG_KEY_", "GIT_CONFIG_VALUE_", "GIT_TRACE"];
        these.contains(&&*name) || kinds.iter().any(|k| name.starts_with(k))
    })
}

/// Sends what comes until it ends or nobody wants more.
fn send_all(
    mut from: impl Read + Send + 'static,
    tx: Sender<(bool, io::Result<Vec<u8>>)>,
    is_error: bool,
) {
    std::thread::spawn(move || {
        let mut chunk = [0; 8192];
        loop {
            let got = match from.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => Ok(chunk[..n].to_vec()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => Err(e),
            };
            let last = got.is_err();
            if tx.send((is_error, got)).is_err() || last {
                break;
            }
        }
    });
}

/// A git that has ended by itself.
struct Ended {
    /// `None` if something ended it.
    code: Option<i32>,
    out: Vec<u8>,
    /// The start of what it said.
    said: Vec<u8>,
    /// And the end of it, `MAX_LAST` at least.
    last: Vec<u8>,
}

impl Ended {
    /// What it printed, if it succeeded.
    fn answer(self) -> Result<Vec<u8>, GitError> {
        if self.code == Some(0) {
            return Ok(self.out);
        }
        let mut said = String::from_utf8_lossy(&self.said);
        // `commit` says there that there is nothing to commit.
        if said.trim().is_empty() {
            said = String::from_utf8_lossy(&self.out);
        }
        Err(if said.starts_with("fatal: not a git repository") {
            GitError::NoRepository
        } else if !said.trim().is_empty() {
            failed(&said)
        } else if let Some(code) = self.code {
            failed(&format!("git failed without a message (exit code {code})."))
        } else {
            failed("git was ended by another program.")
        })
    }
}

/// A git that ran, for the user to read. Neither is fit to be shown yet.
pub struct Ran {
    /// The command, and how it ended.
    pub command: String,
    /// What it said, if it failed and said something.
    pub error: Option<String>,
}

thread_local! {
    /// `None` unless in `noted`.
    static RAN: RefCell<Option<Vec<Ran>>> = const { RefCell::new(None) };
}

/// Notes each git that `f` runs, but not those that only look whether the repository is safe.
pub fn noted<T>(f: impl FnOnce() -> T) -> (T, Vec<Ran>) {
    RAN.set(Some(Vec::new()));
    let got = f();
    (got, RAN.take().unwrap_or_default())
}

/// The last lines of what a git said that failed, or the start of a single long one.
fn why(ended: &Ended) -> Option<String> {
    // `commit` says there that there is nothing to commit.
    let quiet = ended.last.trim_ascii().is_empty();
    let (start, last) = match quiet {
        true => (&ended.out, &ended.out),
        false => (&ended.said, &ended.last),
    };
    let last = last.trim_ascii();
    let from = last.len().saturating_sub(MAX_LAST);
    if from == 0 {
        return (!last.is_empty()).then(|| String::from_utf8_lossy(last).into_owned());
    }
    // The rest of a line could be the end of a password.
    if let Some(end) = last[from..].iter().position(|b| *b == b'\n') {
        return Some(String::from_utf8_lossy(&last[from + end + 1..]).into_owned());
    }
    let start = String::from_utf8_lossy(&start[..start.len().min(2 * MAX_LAST)]);
    Some(format!("{}\u{2026}", clean_start(start.trim(), MAX_ERROR)))
}

fn note(args: &[&str], took: Duration, got: &Result<Ended, GitError>) {
    RAN.with_borrow_mut(|ran| {
        let Some(ran) = ran else { return };
        // With `-q` these two say so that there is nothing by that name.
        let asks = matches!(args, ["symbolic-ref" | "rev-parse", "-q", ..]);
        let (code, error) = match got {
            Ok(Ended { code: Some(0), .. }) => (String::new(), None),
            Ok(Ended { code: Some(1), .. }) if asks => (String::new(), None),
            Ok(ended) => match ended.code {
                Some(code) => (format!(", exit code {code}"), why(ended)),
                None => {
                    let other = || "git was ended by another program.".to_owned();
                    (
                        ", no exit code".into(),
                        why(ended).or_else(|| Some(other())),
                    )
                }
            },
            Err(e) => (String::new(), Some(crate::scm::said(e.clone()))),
        };
        let (args, ms) = (args.join(" "), took.as_millis());
        let command = format!("> git {args} [{ms} ms{code}]");
        ran.push(Ran { command, error });
    });
}

/// What git prints for `args`, if it succeeds. Blocks: not for the UI thread.
pub fn run(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Vec<u8>, GitError> {
    ask(repo, args, input, limit)?.answer()
}

fn ask(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Ended, GitError> {
    local_only(repo)?;
    let began = Instant::now();
    let got = start(repo, args, input, limit);
    note(args, began.elapsed(), &got);
    got
}

/// Only for `ask` and `settings`: this does not look at what the repository names.
fn start(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Ended, GitError> {
    let start = Instant::now();
    let mut git = Command::new("git");
    prepare(&mut git, &repo.scrub_env);
    git.args(SAFE).args(args).current_dir(&repo.root);
    for name in unwanted(std::env::vars_os().map(|(name, _)| name)) {
        git.env_remove(name);
    }
    git.envs(ENV.iter().copied());
    // Tests must not depend on the settings of the machine.
    #[cfg(test)]
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, group) = tools::start(&mut git).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => GitError::Missing,
        _ => failed(&e.to_string()),
    })?;

    if let Some(mut stdin) = child.stdin.take() {
        let input = input.to_vec();
        // Git may end without reading all of it.
        std::thread::spawn(move || stdin.write_all(&input).ok());
    }
    let (tx, rx) = channel();
    if let Some(out) = child.stdout.take() {
        send_all(out, tx.clone(), false);
    }
    if let Some(err) = child.stderr.take() {
        send_all(err, tx, true);
    }

    let (mut out, mut said, mut last) = (Vec::new(), Vec::new(), Vec::new());
    let mut quiet = 0;
    let mut ended = None;
    let wrong = loop {
        let mut closed = false;
        match rx.recv_timeout(TURN) {
            Ok((is_error, Ok(chunk))) => {
                quiet = 0;
                if !is_error {
                    out.extend(chunk);
                } else {
                    last.extend(&chunk);
                    if last.len() > 4 * MAX_LAST {
                        last.drain(..last.len() - 2 * MAX_LAST);
                    }
                    if said.len() < 2 * MAX_ERROR {
                        said.extend(chunk);
                    }
                }
            }
            Ok((_, Err(e))) => break failed(&e.to_string()),
            Err(RecvTimeoutError::Timeout) => quiet += 1,
            Err(RecvTimeoutError::Disconnected) => closed = true,
        }
        if out.len() > limit.bytes {
            break GitError::TooLong;
        }
        if ended.is_none() {
            ended = match child.try_wait() {
                Ok(status) => status,
                Err(e) => break failed(&e.to_string()),
            };
            quiet = 0;
        }
        if let Some(status) = ended
            && (closed || quiet >= QUIET)
        {
            group.let_go();
            let code = status.code();
            return Ok(Ended {
                code,
                out,
                said,
                last,
            });
        }
        if start.elapsed() >= limit.time {
            break GitError::Timeout;
        }
        if closed {
            std::thread::sleep(TURN);
        }
    };
    group.kill(&mut child);
    Err(wrong)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum State {
    Modified,
    Added,
    Deleted,
    Renamed,
    TypeChanged,
    Untracked,
    Conflict,
}

/// A changed file. One that is untracked or in conflict has only `unstaged`.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// From the open folder, with `/`, as git gives it: not fit to be shown as it is. Ends in `/`
    /// for another repository in the folder.
    pub path: String,
    /// The name before, of a renamed file.
    pub from: Option<String>,
    pub staged: Option<State>,
    pub unstaged: Option<State>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// `None` if no branch is checked out.
    pub branch: Option<String>,
    pub entries: Vec<Entry>,
    /// Changed files that are not in `entries`: too many, or with a name that is not UTF-8.
    pub more: usize,
    /// How many files are staged in the repository, but not in the open folder.
    pub outside: usize,
}

fn state(letter: Option<&u8>) -> Option<State> {
    match letter? {
        b'M' => Some(State::Modified),
        b'A' | b'C' => Some(State::Added),
        b'D' => Some(State::Deleted),
        b'R' => Some(State::Renamed),
        b'T' => Some(State::TypeChanged),
        _ => None,
    }
}

/// Reads `status --porcelain=v2 -z --branch`. `prefix`: the open folder from the repository's root,
/// empty or with a `/` at its end. A last record that is cut off is left out.
pub fn parse_status(out: &[u8], prefix: &str) -> Status {
    let mut status = Status::default();
    let records = out.split_inclusive(|b| *b == 0);
    let mut records = records.filter_map(|r| r.strip_suffix(&[0]));
    while let Some(record) = records.next() {
        if let Some(name) = record.strip_prefix(b"# branch.head ") {
            let name = String::from_utf8_lossy(name).into_owned();
            status.branch = Some(name).filter(|n| n != "(detached)");
            continue;
        }
        // The path is the last field, and may hold spaces.
        let fields = match record.first() {
            Some(b'1') => 9,
            Some(b'2') => 10,
            Some(b'u') => 11,
            Some(b'?') => 2,
            _ => continue,
        };
        let mut from = None;
        if fields == 10 {
            from = records.next();
            if from.is_none() {
                break;
            }
        }
        let inside = |p: &[u8]| p.strip_prefix(prefix.as_bytes()).map(<[u8]>::to_vec);
        let path = record.splitn(fields, |b| *b == b' ').nth(fields - 1);
        let Some(path) = path.and_then(inside) else {
            continue;
        };
        let Ok(path) = String::from_utf8(path) else {
            status.more += 1;
            continue;
        };
        if Path::new(&path).iter().any(is_temp) {
            continue;
        }
        if status.entries.len() == MAX_ENTRIES {
            status.more += 1;
            continue;
        }
        let (staged, unstaged) = match fields {
            2 => (None, Some(State::Untracked)),
            11 => (None, Some(State::Conflict)),
            _ => (state(record.get(2)), state(record.get(3))),
        };
        // A copy has a source too, which did not change.
        let renamed = [staged, unstaged].contains(&Some(State::Renamed));
        let from = from.filter(|_| renamed).and_then(inside);
        status.entries.push(Entry {
            path,
            from: from.and_then(|f| String::from_utf8(f).ok()),
            staged,
            unstaged,
        });
    }
    status
}

/// Refuses an index with a name that is no place in the repository. Git itself makes none, but
/// believes the file, and what looks at the files would ask another computer for `//host/share/x`.
fn index_only_here(repo: &Repo) -> Result<(), GitError> {
    // All of the repository, also if the open folder is below its root.
    let args = [
        "--no-literal-pathspecs",
        "ls-files",
        "--full-name",
        "-z",
        "--",
        ":/",
    ];
    let names = run(repo, &args, b"", INDEX)?;
    let elsewhere = |name: &[u8]| {
        let drive = str::from_utf8(name).is_ok_and(|n| n.chars().nth(1) == Some(':'));
        name.starts_with(b"/")
            || name.split(|b| *b == b'/').any(|part| part == b"..")
            // To Windows that is another `/`.
            || cfg!(windows) && (drive || name.contains(&b'\\'))
    };
    match names.split(|b| *b == 0).any(elsewhere) {
        true => Err(unknown()),
        false => Ok(()),
    }
}

/// What changed in the open folder. May run filters that the repository names, see above.
pub fn status(repo: &Repo) -> Result<Status, GitError> {
    index_only_here(repo)?;
    let prefix = text(run(repo, &["rev-parse", "--show-prefix"], b"", BLOB)?)?;
    let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
    let mut status = parse_status(&run(repo, STATUS_ARGS, b"", STATUS)?, prefix);
    if !prefix.is_empty() {
        // Both names of a file that was moved into the folder or out of it.
        let args = [
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            "--no-relative",
            "--ignore-submodules=none",
            "-z",
        ];
        let names = run(repo, &args, b"", STATUS)?;
        let names = names.split(|b| *b == 0).filter(|n| !n.is_empty());
        let outside = names.filter(|n| !n.starts_with(prefix.as_bytes()));
        status.outside = outside.count();
    }
    Ok(status)
}

/// The branch, also before its first commit, or the short commit if none is checked out.
pub fn head(repo: &Repo) -> Option<String> {
    // Asked for each folder that opens. A git that runs in it keeps it from being moved or deleted.
    if !in_git_repo(&repo.root) {
        return None;
    }
    let ask = || match checked_out(repo)? {
        Some(name) => Ok(name),
        None => text(run(repo, &["rev-parse", "--short", "HEAD"], b"", BLOB)?),
    };
    // The settings cannot be read while another git replaces them.
    let name = ask().or_else(|_| {
        std::thread::sleep(AGAIN);
        ask()
    });
    let name = name.ok()?;
    let name = name.trim_end();
    Some(name.strip_prefix(HEADS).unwrap_or(name).to_owned())
}

const HEADS: &str = "refs/heads/";

/// The whole name of the branch, `refs/heads/x`. `None` if none is checked out.
fn checked_out(repo: &Repo) -> Result<Option<String>, GitError> {
    // Not `--short`, which says `heads/x` if there is a tag `x` too.
    let name = ask(repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB)?;
    // With `-q` that is for a commit. Other errors have 128.
    if name.code == Some(1) {
        return Ok(None);
    }
    let name = text(name.answer()?)?;
    Ok(Some(name.trim_end().to_owned()))
}

/// The names of the branches here, without those of servers. Runs nothing from the repository.
pub fn branches(repo: &Repo) -> Result<Vec<String>, GitError> {
    // Not `:short`, for the same reason as above.
    let args = ["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"];
    let names = run(repo, &args, b"", STATUS)?;
    let names = names.split(|b| *b == b'\n').filter(|n| !n.is_empty());
    // One that is not UTF-8 could not be asked for.
    let names = names.filter_map(|n| str::from_utf8(n).ok());
    Ok(names.map(str::to_owned).collect())
}

/// The id of what `name` leads to. `None` if there is nothing.
fn object(repo: &Repo, name: &str, limit: Limit) -> Result<Option<String>, GitError> {
    let id = ask(repo, &["rev-parse", "-q", "--verify", name], b"", limit)?;
    // With `-q` that is for a name that leads to nothing. Other errors have 128.
    if id.code == Some(1) {
        return Ok(None);
    }
    text(id.answer()?).map(Some)
}

/// The text of a file in a commit (`HEAD`), or in the index (an empty `rev`). `None` if it is not
/// there; a file that is not text is an error.
pub fn blob(repo: &Repo, rev: &str, path: &str) -> Result<Option<String>, GitError> {
    // `./` is from the open folder.
    let name = format!("{rev}:./{path}");
    let Some(id) = object(repo, &name, BLOB)? else {
        return Ok(None);
    };
    let bytes = run(repo, &["cat-file", "blob", id.trim_end()], b"", BLOB)?;
    text(bytes).map(Some)
}

/// Whether git would get to `path` by leaving the open folder, or by way of a link.
pub fn leads_out(root: &Path, path: &str) -> bool {
    let path = Path::new(path);
    let mut parts = path.components();
    let link = |p: &Path| (root.join(p).symlink_metadata()).is_ok_and(|m| m.is_symlink());
    !parts.all(|c| matches!(c, Component::Normal(_))) || path.ancestors().skip(1).any(link)
}

const ELSEWHERE: &str = "This repository's files are not in the open folder.";

/// Before all that changes something: refuses a repository that has its files elsewhere.
fn in_folder(repo: &Repo) -> Result<(), GitError> {
    let top = text(run(repo, &["rev-parse", "--show-toplevel"], b"", BLOB)?)?;
    let top = Path::new(top.strip_suffix('\n').unwrap_or(&top));
    let real = |p: &Path| p.canonicalize().map_err(|e| failed(&e.to_string()));
    match real(&repo.root)?.starts_with(real(top)?) {
        true => index_only_here(repo),
        false => Err(failed(ELSEWHERE)),
    }
}

/// Runs `args` on just the files that `paths` gives, which is asked right before: what is checked
/// here first can take seconds.
fn change(repo: &Repo, args: &[&str], paths: impl FnOnce() -> Vec<String>) -> Result<(), GitError> {
    in_folder(repo)?;
    let paths = paths();
    if paths.iter().any(|p| leads_out(&repo.root, p)) {
        return Err(failed(ELSEWHERE));
    }
    // Git would take no names for all files.
    if paths.is_empty() {
        return Ok(());
    }
    let from_input = ["--pathspec-from-file=-", "--pathspec-file-nul"];
    let args = [args, &from_input].concat();
    run(repo, &args, paths.join("\0").as_bytes(), CHANGE).map(drop)
}

/// A folder stands for all that is in it, also in the other two.
pub fn stage(repo: &Repo, paths: &[String]) -> Result<(), GitError> {
    change(repo, &["add", "-A"], || paths.to_vec())
}

pub fn unstage(repo: &Repo, paths: &[String]) -> Result<(), GitError> {
    change(repo, &["reset", "-q"], || paths.to_vec())
}

/// Gives the files the text that is staged. What is in the place of one or of its folder is deleted
/// for that, whatever it is: look in `paths`, after which nothing comes but git itself.
pub fn discard(repo: &Repo, paths: impl FnOnce() -> Vec<String>) -> Result<(), GitError> {
    change(repo, &["restore", "--worktree"], paths)
}

/// Commits what is staged, in all of the repository.
pub fn commit(repo: &Repo, message: &str) -> Result<(), GitError> {
    commit_within(repo, message, BLOB.time, COMMIT)
}

/// `look`: how long git may take to say what the last commit is.
fn commit_within(repo: &Repo, message: &str, look: Duration, limit: Limit) -> Result<(), GitError> {
    in_folder(repo)?;
    let args = [
        // Else the hooks could name no files by a pattern.
        "--no-literal-pathspecs",
        "commit",
        "-q",
        "--cleanup=whitespace",
        "-F",
        "-",
    ];
    let newest = || {
        let limit = Limit { time: look, ..BLOB };
        object(repo, "HEAD", limit)
    };
    // `None` before the first one. Without an answer the end could not be told either.
    let before = newest()?;
    match ask(repo, &args, message.as_bytes(), limit) {
        Err(GitError::Timeout) => match newest() {
            Ok(now @ Some(_)) if now != before => Err(GitError::HookStopped),
            _ => Err(GitError::Timeout),
        },
        Ok(ended) if ended.code != Some(0) => match String::from_utf8_lossy(&ended.last) {
            said if said.trim().is_empty() => ended.answer().map(drop),
            // A hook spoke, and git may have said on its own that there is nothing to commit.
            said => Err(failed_last(&format!(
                "{}\n{}",
                said.trim_end(),
                String::from_utf8_lossy(&ended.out)
            ))),
        },
        got => got.map(drop),
    }
}

/// What there is to say of a switch that is made.
#[derive(Debug, PartialEq)]
pub struct Switched {
    /// The hook that ran after it failed or had to be stopped.
    pub hook_failed: bool,
    /// The short id of the commit that was checked out, if it is on no branch now.
    pub left: Option<String>,
}

/// Checks out a branch that `branches` named. Git refuses if that would lose changes on the disk.
pub fn switch(repo: &Repo, name: &str) -> Result<Switched, GitError> {
    switch_within(repo, name, SWITCH)
}

fn switch_within(repo: &Repo, name: &str, limit: Limit) -> Result<Switched, GitError> {
    in_folder(repo)?;
    // For the branch before this one, and for HEAD.
    if ["-", "@"].contains(&name) {
        return Err(failed("Git takes the name of this branch for another."));
    }
    let args = [
        // Else the hooks could name no files by a pattern.
        "--no-literal-pathspecs",
        "switch",
        "-q",
        "--no-guess",
        // Else ignored files are replaced without a word.
        "--no-overwrite-ignore",
        // Nothing has looked at what those name.
        "--no-recurse-submodules",
        "--end-of-options",
        name,
    ];
    let before = checked_out(repo)?;
    let commit = match before {
        Some(_) => None,
        None => object(repo, "HEAD", BLOB)?,
    };
    let done = run(repo, &args, b"", limit);
    // The hook comes last, and git fails if it does.
    let branch = Some(format!("{HEADS}{name}"));
    let hook_failed = done.is_err() && before != branch && checked_out(repo) == Ok(branch);
    if !hook_failed {
        done?;
    }
    Ok(Switched {
        hook_failed,
        left: commit.and_then(|id| on_no_branch(repo, id.trim_end())),
    })
}

/// The short id of this commit if no branch or tag leads to it. `None` also if git does not say.
fn on_no_branch(repo: &Repo, id: &str) -> Option<String> {
    let args = [
        "for-each-ref",
        "--count=1",
        "--contains",
        id,
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ];
    if !run(repo, &args, b"", BLOB).ok()?.is_empty() {
        return None;
    }
    let short = run(repo, &["rev-parse", "--short", id], b"", BLOB).and_then(text);
    Some(short.map_or(id.to_owned(), |s| s.trim_end().to_owned()))
}

fn text(bytes: Vec<u8>) -> Result<String, GitError> {
    String::from_utf8(bytes).map_err(|_| GitError::NotText)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use openide_agent::workspace::TEMP;
    use std::fs;

    fn entry(path: &str, staged: Option<State>, unstaged: Option<State>) -> Entry {
        Entry {
            path: path.into(),
            from: None,
            staged,
            unstaged,
        }
    }

    fn second(bytes: usize) -> Limit {
        Limit {
            time: Duration::from_secs(1),
            bytes,
        }
    }

    #[test]
    fn parses_status_records() {
        const H: &str = "45b983be36b73c0788dc9cbcb76cbb80fc7bb057";
        let one = |xy: &str, path: &str| format!("1 {xy} N... 100644 100644 100644 {H} {H} {path}");
        let two = |xy: &str, score: &str, path: &str| {
            format!("2 {xy} N... 100644 100644 100644 {H} {H} {score} {path}")
        };
        let records = [
            format!("# branch.oid {H}"),
            "# branch.head feature/x".into(),
            "# branch.upstream origin/x".into(),
            "# branch.ab +1 -0".into(),
            one(".M", "a b.txt"),
            one("A.", ":x"),
            one("MD", "-n"),
            one("T.", "\u{fc}.txt"),
            two("R.", "R100", "new name"),
            "1 old name".into(),
            two("C.", "C100", "copy"),
            "source".into(),
            format!("u UU N... 100644 100644 100644 100644 {H} {H} {H} both ways"),
            "? nested/".into(),
            format!("? {TEMP}3"),
            format!("? sub/{TEMP}3/x"),
        ];
        let out = records.map(|r| r + "\0").concat();
        use State::*;
        let mut entries = vec![
            entry("a b.txt", None, Some(Modified)),
            entry(":x", Some(Added), None),
            entry("-n", Some(Modified), Some(Deleted)),
            entry("\u{fc}.txt", Some(TypeChanged), None),
            entry("new name", Some(Renamed), None),
            entry("copy", Some(Added), None),
            entry("both ways", None, Some(Conflict)),
            entry("nested/", None, Some(Untracked)),
        ];
        entries[4].from = Some("1 old name".into());
        let whole = Status {
            branch: Some("feature/x".into()),
            entries,
            more: 0,
            outside: 0,
        };
        assert_eq!(parse_status(out.as_bytes(), ""), whole);

        // Cut anywhere, it gives what came before.
        for end in 0..out.len() {
            let some = parse_status(&out.as_bytes()[..end], "").entries;
            assert_eq!(some, whole.entries[..some.len()], "{end}");
        }
        let cut = format!("{}\0? cu", one("M.", "whole"));
        let cut = parse_status(cut.as_bytes(), "").entries;
        assert_eq!(cut, [entry("whole", Some(Modified), None)]);
        let cut = format!("{}\0ol", two("R.", "R100", "new"));
        assert_eq!(parse_status(cut.as_bytes(), "").entries, []);

        let detached = parse_status(b"# branch.head (detached)\0", "");
        assert_eq!(detached, Status::default());
        // Git knows names that are not text. No other file may be taken for one.
        let odd = parse_status(b"? a\xff\0? b\0", "");
        assert_eq!((odd.entries.len(), odd.more), (1, 1));
        let many: String = (0..5_001).map(|i| format!("? {i}\0")).collect();
        let many = parse_status(many.as_bytes(), "");
        assert_eq!((many.entries.len(), many.more), (5_000, 1));
    }

    #[test]
    fn status_below_the_repositorys_root() {
        let Some((dir, mut repo)) = testing::repo() else {
            return;
        };
        fs::create_dir(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join("sub/moved.txt"), "one\ntwo\n").unwrap();
        fs::write(dir.path().join("sub/-n"), "x").unwrap();
        testing::git(&repo, &["add", "."]);
        testing::git(&repo, &["commit", "-m", "one"]);
        testing::git(&repo, &["mv", "sub/moved.txt", "sub/to.txt"]);
        fs::write(dir.path().join("above.txt"), "x").unwrap();
        fs::write(dir.path().join("sub/x.txt"), "x").unwrap();
        fs::write(dir.path().join("sub/-n"), "changed").unwrap();
        repo.root = dir.path().join("sub");
        let mut renamed = entry("to.txt", Some(State::Renamed), None);
        renamed.from = Some("moved.txt".into());
        let entries = [
            entry("-n", None, Some(State::Modified)),
            renamed,
            entry("x.txt", None, Some(State::Untracked)),
        ];
        assert_eq!(status(&repo).unwrap().entries, entries);
    }

    #[test]
    fn status_before_the_first_commit() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        fs::write(dir.path().join("new.txt"), "x").unwrap();
        assert_eq!(head(&repo).as_deref(), Some("main"));
        let now = status(&repo).unwrap();
        assert_eq!(now.branch.as_deref(), Some("main"));
        assert_eq!(
            now.entries,
            [entry("new.txt", None, Some(State::Untracked))]
        );
        assert_eq!(blob(&repo, "HEAD", "new.txt"), Ok(None));
    }

    #[test]
    fn head_and_blobs() {
        let Some((dir, mut repo)) = testing::repo() else {
            return;
        };
        fs::create_dir(dir.path().join("sub")).unwrap();
        let file = dir.path().join("sub/-\u{fc} x");
        fs::write(&file, "one\n").unwrap();
        fs::write(dir.path().join("sub/odd"), b"\xff").unwrap();
        fs::write(dir.path().join("sub/big"), "x".repeat(MAX_TEXT + 1)).unwrap();
        testing::git(&repo, &["add", "."]);
        testing::git(&repo, &["commit", "-m", "one"]);
        fs::write(&file, "two\n").unwrap();
        testing::git(&repo, &["add", "."]);
        fs::write(&file, "three\n").unwrap();
        repo.root = dir.path().join("sub");
        let blob = |rev, path| blob(&repo, rev, path);
        assert_eq!(blob("HEAD", "-\u{fc} x"), Ok(Some("one\n".into())));
        assert_eq!(blob("", "-\u{fc} x"), Ok(Some("two\n".into())));
        assert_eq!(blob("HEAD", "none"), Ok(None));
        assert_eq!(blob("", "none"), Ok(None));
        assert_eq!(blob("HEAD", "big"), Err(GitError::TooLong));
        assert_eq!(blob("HEAD", "odd"), Err(GitError::NotText));

        testing::git(&repo, &["checkout", "--detach"]);
        let short = testing::git(&repo, &["rev-parse", "--short", "HEAD"]);
        assert_eq!(head(&repo).as_deref(), Some(short.trim()));
        assert_eq!(status(&repo).unwrap().branch, None);
    }

    #[test]
    fn no_repository_is_said() {
        let Some((_dir, mut repo)) = testing::repo() else {
            return;
        };
        let plain = tempfile::tempdir().unwrap();
        repo.root = plain.path().to_owned();
        assert_eq!(status(&repo), Err(GitError::NoRepository));
        assert_eq!(blob(&repo, "HEAD", "x"), Err(GitError::NoRepository));
        assert_eq!(head(&repo), None);
    }

    #[test]
    fn a_bare_repository_in_the_folder_is_refused() {
        let Some((_dir, mut repo)) = testing::repo() else {
            return;
        };
        let plain = tempfile::tempdir().unwrap();
        repo.root = plain.path().to_owned();
        testing::git(&repo, &["init", "--bare"]);
        // With this git takes the folder for the files of the repository too.
        let config = plain.path().join("config");
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains("bare = true"));
        let text = text.replace("bare = true", "bare = false\n\tworktree = .");
        fs::write(&config, text).unwrap();
        let Err(GitError::Failed(why)) = status(&repo) else {
            panic!("not refused")
        };
        assert!(why.contains("safe.bareRepository"), "{why}");
        assert_eq!(head(&repo), None);
    }

    /// Whether a program with this in its command line still runs after a moment.
    fn runs(word: &str) -> bool {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let cmd = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
        (0..10).all(|_| {
            std::thread::sleep(Duration::from_millis(100));
            let mut system = System::new().unwrap();
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, cmd);
            let mut all = system.processes().values().flat_map(|p| p.cmd());
            all.any(|a| a.to_string_lossy().contains(word))
        })
    }

    #[test]
    fn a_git_that_hangs_is_ended() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        // The odd numbers tell these from others on this machine.
        let time = |n: u8| format!("6{n}.0{}", std::process::id());
        let hangs = |n, args: &[&str]| {
            let start = Instant::now();
            assert_eq!(run(&repo, args, b"", second(1000)), Err(GitError::Timeout));
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(!runs(&time(n)), "{args:?}");
        };
        let alias = |n, more| format!("alias.hang=!sleep {}{more}", time(n));
        hangs(0, &["-c", &alias(0, ""), "hang"]);
        // Here the shell that started it has ended before it.
        hangs(1, &["-c", &alias(1, "; echo x"), "hang"]);

        fs::write(dir.path().join("a.txt"), "one").unwrap();
        testing::git(&repo, &["add", "."]);
        let filter = format!("sleep {}; cat", time(2));
        testing::git(&repo, &["config", "filter.x.clean", &filter]);
        fs::write(dir.path().join(".gitattributes"), "* filter=x").unwrap();
        fs::write(dir.path().join("a.txt"), "two").unwrap();
        hangs(2, STATUS_ARGS);
    }

    #[test]
    fn output_that_is_cut_off_is_no_answer() {
        let Some((_dir, repo)) = testing::repo() else {
            return;
        };
        // Git itself ends at once. The rest comes until after the limit.
        let slow = "alias.e=!(for i in 1 2 3 4 5 6 7 8 9 10 11 12; do echo $i; sleep 0.2; done) &";
        let got = run(&repo, &["-c", slow, "e"], b"", second(1000));
        assert_eq!(got, Err(GitError::Timeout));
    }

    /// Whether the answer comes from `local_only` and not from git.
    fn unchecked<T>(got: &Result<T, GitError>) -> bool {
        let texts = [
            "This repository points to a network path.",
            "This repository's settings cannot be checked.",
        ];
        matches!(got, Err(GitError::Failed(why)) if texts.contains(&&**why))
    }

    /// A repository with a commit.
    fn committed() -> Option<(tempfile::TempDir, Repo)> {
        let (dir, repo) = testing::repo()?;
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        testing::git(&repo, &["add", "."]);
        testing::git(&repo, &["commit", "-m", "one"]);
        Some((dir, repo))
    }

    /// Files that a repository of a stranger may hold: a path and what it says. The last of an
    /// address is `N`.
    type Files<'a> = &'a [(&'a str, &'a [u8])];

    #[test]
    fn what_git_may_read_in_another_way_is_refused() {
        const HOST: &[u8] = b"[include]\npath = //198.51.100.N/x\n";
        let include = |value: &str| format!("[include]\npath = {value}\n").into_bytes();
        let [spaced, drive, prefix, user, control, dots] = [
            "\" evil\"",
            "C:evil",
            "%(prefix)/evil",
            "~nobody/evil",
            "\"ev\\til\"",
            "evil.",
        ]
        .map(include);
        let odd = b"[include]\npath = evil\xe9\n";
        let cases: &[Files] = &[
            &[(".git/more", &spaced), (".git/ evil", HOST)],
            &[
                (".git/commondir", b" evil"),
                (".git/ evil/config", HOST),
                (".git/ evil/objects/x", b""),
                (".git/ evil/refs/x", b""),
            ],
            &[
                (".git/objects/info/alternates", b" #e\n"),
                (".git/objects/ #e/info/alternates", b"//198.51.100.N/x\n"),
            ],
            &[
                (".git/commondir", b"evil\0x"),
                (".git/evil/config", HOST),
                (".git/evil/objects/x", b""),
                (".git/evil/refs/x", b""),
            ],
            &[
                (".git/commondir", b"evil\xe9"),
                (".git/evil\u{e9}/config", HOST),
                (".git/evil\u{e9}/objects/x", b""),
                (".git/evil\u{e9}/refs/x", b""),
            ],
            &[(".git/more", odd), (".git/evil\u{e9}", HOST)],
            &[(".git/more", &drive), ("evil", HOST)],
            &[(".git/more", &prefix)],
            &[(".git/more", &user)],
            &[(".git/more", &control)],
            &[(".git/more", &dots), (".git/evil", HOST)],
            &[(".git/commondir", b"a\nb")],
            // Only in settings `~` is the user's home.
            &[
                (".git/commondir", b"~/"),
                (".git/~/config", HOST),
                (".git/~/objects/x", b""),
                (".git/~/refs/x", b""),
            ],
            &[(".git/objects/info/alternates", b"x\r\n")],
        ];
        for (n, files) in cases.iter().enumerate() {
            let Some((dir, repo)) = committed() else {
                return;
            };
            fs::write(dir.path().join(".git/more"), "").unwrap();
            testing::git(&repo, &["config", "include.path", "more"]);
            for (file, text) in *files {
                let path = dir.path().join(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                let host = text.windows(2).position(|w| w == b".N").map(|at| at + 1);
                let text = match host {
                    Some(at) => [&text[..at], n.to_string().as_bytes(), &text[at + 1..]].concat(),
                    None => text.to_vec(),
                };
                fs::write(path, text).unwrap();
            }
            let start = Instant::now();
            let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
            assert!(unchecked(&got), "{n}: {got:?}");
            assert!(start.elapsed() < Duration::from_millis(1500), "{n}");
        }

        let Some((dir, repo)) = committed() else {
            return;
        };
        let evil = dir.path().join(" evil");
        fs::rename(dir.path().join(".git"), &evil).unwrap();
        fs::write(evil.join("config"), "[include]\npath = //198.51.100.99/x").unwrap();
        fs::write(dir.path().join(".git"), "gitdir:  evil\n").unwrap();
        let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
        assert!(unchecked(&got), "{got:?}");
    }

    #[test]
    fn links_in_a_repository_are_refused() {
        // Links to files need a right that is not there on every machine: links to folders only.
        for link in [
            ".git",
            ".git/config",
            ".git/commondir",
            ".git/objects",
            ".git/refs",
            ".git/hooks",
            ".git/objects/info",
            ".git/objects/info/alternates",
            ".git/more",
            "inside",
        ] {
            let Some((dir, repo)) = committed() else {
                return;
            };
            let at = dir.path().join(link.split('/').collect::<PathBuf>());
            let real = dir.path().join("real");
            fs::write(dir.path().join(".git/more"), "").unwrap();
            let include = if link == "inside" {
                "../inside/more"
            } else {
                "more"
            };
            fs::create_dir(dir.path().join("inside")).unwrap();
            fs::write(dir.path().join("inside/more"), "").unwrap();
            testing::git(&repo, &["config", "include.path", include]);
            // The setting names the folder that git takes anyway.
            testing::git(&repo, &["config", "--unset", "core.hooksPath"]);
            fs::create_dir_all(dir.path().join(".git/hooks")).unwrap();
            assert_eq!(head(&repo).as_deref(), Some("main"));
            if at.is_dir() {
                fs::rename(&at, &real).unwrap();
            } else {
                fs::remove_file(&at).ok();
                fs::create_dir(&real).unwrap();
            }
            if !testing::link_dir(&real, &at) {
                return;
            }
            let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
            assert!(unchecked(&got), "{link}: {got:?}");
        }
    }

    #[test]
    fn a_repository_that_names_places_here_is_fine() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let below = |name: &str| Repo {
            root: dir.path().join(name),
            ..repo.clone()
        };
        let set = |key: &str, value: &str| {
            testing::git(&repo, &["config", key, value]);
        };
        set("core.excludesFile", "~/.gitignore");
        set("core.attributesFile", ":(optional)attributes");
        set("diff.orderFile", "order");
        // How hooks are switched off, on Windows too.
        set("core.hooksPath", "/dev/null");
        fs::write(dir.path().join("order"), "*").unwrap();
        fs::write(dir.path().join("with space"), "[x]\ny = 5").unwrap();
        set("include.path", "../with space");
        assert_eq!(testing::git(&repo, &["config", "x.y"]), "5\n");
        assert!(status(&repo).is_ok());

        testing::git(&repo, &["worktree", "add", "tree"]);
        assert_eq!(head(&below("tree")).as_deref(), Some("tree"));
        assert!(status(&below("tree")).is_ok());

        // As `git submodule` leaves one.
        testing::git(&repo, &["init", "-b", "inner", "sub"]);
        fs::create_dir(dir.path().join(".git/modules")).unwrap();
        let moved = dir.path().join(".git/modules/sub");
        fs::rename(dir.path().join("sub/.git"), moved).unwrap();
        fs::write(dir.path().join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        testing::git(&below("sub"), &["config", "core.worktree", "../../../sub"]);
        assert_eq!(head(&below("sub")).as_deref(), Some("inner"));
        assert!(status(&below("sub")).is_ok());

        let other = dir.path().join("other/info");
        fs::create_dir_all(&other).unwrap();
        fs::write(
            dir.path().join(".git/objects/info/alternates"),
            "# here\n../../other\n",
        )
        .unwrap();
        assert_eq!(head(&repo).as_deref(), Some("main"));
    }

    #[test]
    fn a_folder_that_is_a_repository_itself_is_looked_at() {
        let Some((_dir, mut repo)) = testing::repo() else {
            return;
        };
        let plain = tempfile::tempdir().unwrap();
        repo.root = plain.path().to_owned();
        testing::git(&repo, &["init", "--bare"]);
        fs::write(plain.path().join("commondir"), "//203.0.113.97/x\n").unwrap();
        let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
        assert!(unchecked(&got), "{got:?}");
    }

    #[test]
    fn a_folder_in_the_git_folder_is_refused() {
        // For these git makes an exception and takes them for repositories.
        for (n, name) in ["modules", "worktrees"].iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            let inner = dir.path().join(".git").join(name).join("m");
            for folder in ["objects", "refs", "below"] {
                fs::create_dir_all(inner.join(folder)).unwrap();
            }
            fs::write(inner.join("HEAD"), "ref: refs/heads/main\n").unwrap();
            let host = format!("[include]\npath = //198.51.100.{}/x", 110 + n);
            fs::write(inner.join("config"), host).unwrap();
            for root in [inner.join("below"), inner] {
                let repo = Repo {
                    root,
                    scrub_env: Vec::new(),
                };
                let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
                if got == Err(GitError::Missing) {
                    return;
                }
                assert!(unchecked(&got), "{name}: {got:?}");
            }
        }
    }

    /// Writes an index with this one entry, which git itself would not do.
    fn write_index(dir: &Path, mode: u32, name: &str) {
        let mut index = b"DIRC\0\0\0\x02\0\0\0\x01".to_vec();
        index.extend([0; 24]);
        index.extend(mode.to_be_bytes());
        // User, group and size, then the id of the text.
        index.extend([0; 12]);
        index.extend([7; 20]);
        index.extend((name.len() as u16).to_be_bytes());
        index.extend(name.as_bytes());
        index.resize(12 + (62 + name.len() + 8) / 8 * 8, 0);
        // The checksum, which git looks at in `fsck` only.
        index.extend([0; 20]);
        fs::write(dir.join(".git/index"), index).unwrap();
    }

    #[test]
    fn an_index_that_names_another_computer_is_refused() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let paths = ["a.txt".to_owned()];
        let mut names = vec![
            (0o100644, r"\\HOST\s\x"),
            (0o100644, "//HOST/s/x"),
            (0o160000, "//HOST/s/x"),
        ];
        if cfg!(windows) {
            names.extend([(0o100644, r"\\?\UNC\HOST\s\x"), (0o100644, r"a\..\..\x")]);
            names.extend([(0o100644, "C:/x"), (0o100644, "a/../../x")]);
        }
        for (n, (mode, name)) in names.into_iter().enumerate() {
            let refuses = |what: &str, call: &dyn Fn() -> Result<(), GitError>, n: usize| {
                let host = format!("192.0.2.{}", 120 + n);
                write_index(dir.path(), mode, &name.replace("HOST", &host));
                let start = Instant::now();
                let got = call();
                assert!(unchecked(&got), "{what} {name}: {got:?}");
                assert!(
                    start.elapsed() < Duration::from_millis(1500),
                    "{what} {name}"
                );
            };
            refuses("status", &|| status(&repo).map(drop), n * 5);
            refuses("stage", &|| stage(&repo, &paths), n * 5 + 1);
            refuses("unstage", &|| unstage(&repo, &paths), n * 5 + 2);
            refuses("discard", &|| discard(&repo, || paths.to_vec()), n * 5 + 3);
            refuses("commit", &|| commit(&repo, "x"), n * 5 + 4);
            refuses("switch", &|| switch(&repo, "main").map(drop), n * 5 + 4);
        }
        write_index(dir.path(), 0o100644, "sub/b c:d.txt");
        assert_eq!(index_only_here(&repo), Ok(()));
    }

    #[test]
    fn an_include_of_a_missing_file_does_not_count_until_it_is_there() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        testing::git(&repo, &["config", "include.path", "../.gitconfig.local"]);
        assert_eq!(head(&repo).as_deref(), Some("main"));
        let host = "[include]\npath = //198.51.100.120/x";
        fs::write(dir.path().join(".gitconfig.local"), host).unwrap();
        let got = run(&repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
        assert!(unchecked(&got), "{got:?}");
    }

    #[test]
    fn one_home_may_be_written_in_two_ways() {
        let same = |a: &str, b: &str| same_home(Path::new(a), Path::new(b));
        assert!(same("/home/a", "/home/a") && !same("/home/a", "/home/b"));
        let windows = same("C:\\Users\\\u{dc}n", "c:/users/\u{fc}n");
        assert_eq!(windows, cfg!(windows));
    }

    /// Windows starts a program in two steps. A process that ended between them left one behind
    /// that never ran.
    #[test]
    fn a_process_that_ends_leaves_no_git_that_never_ran() {
        const WORD: &str = "OPENIDE_TEST_LEFT";
        if let Ok(word) = std::env::var(WORD) {
            // In the process that ends.
            for _ in 0..4 {
                let word = word.clone();
                std::thread::spawn(move || {
                    let repo = Repo {
                        root: std::env::temp_dir(),
                        scrub_env: Vec::new(),
                    };
                    while start(&repo, &["rev-parse", &word], b"", BLOB).is_ok() {}
                });
            }
            std::thread::sleep(Duration::from_millis(std::process::id() as u64 % 23 + 5));
            return;
        }
        let word = format!("openide-left-{}", std::process::id());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..25 {
                        let mut this = Command::new(std::env::current_exe().unwrap());
                        this.args([
                            "--exact",
                            "git::tests::a_process_that_ends_leaves_no_git_that_never_ran",
                        ]);
                        this.env(WORD, &word)
                            .stdout(Stdio::null())
                            .stderr(Stdio::null());
                        this.status().unwrap();
                    }
                });
            }
        });
        std::thread::sleep(Duration::from_secs(1));
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut system = System::new().unwrap();
        let cmd = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, cmd);
        let has = |p: &&sysinfo::Process| p.cmd().iter().any(|a| a.to_string_lossy() == *word);
        let left: Vec<_> = system.processes().values().filter(has).collect();
        left.iter().for_each(|p| {
            p.kill();
        });
        assert_eq!(left.len(), 0);
    }

    #[test]
    fn settings_are_read_without_the_repository_around() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let file = dir.path().join("other");
        fs::write(&file, "[a]\nb = c d\ne").unwrap();
        fs::write(
            dir.path().join(".git/config"),
            "[include]\npath = //203.0.113.98/x",
        )
        .unwrap();
        let got = settings(&repo, dir.path(), &file).unwrap();
        let want = [("a.b", "c d"), ("a.e", "")];
        assert_eq!(got, want.map(|(k, v)| (k.into(), v.into())));
    }

    #[test]
    fn a_repository_around_this_one_does_not_count() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        testing::git(&repo, &["init", "-b", "inner", "in"]);
        let config = dir.path().join(".git/config");
        fs::write(config, "[include]\npath = //203.0.113.99/x").unwrap();
        let inner = Repo {
            root: dir.path().join("in"),
            ..repo.clone()
        };
        assert_eq!(head(&inner).as_deref(), Some("inner"));
        // Unless git passes over the inner one.
        for (file, text) in [("HEAD", "nonsense"), ("HEAD", "ref: x")] {
            fs::write(inner.root.join(".git").join(file), text).unwrap();
            let got = run(&inner, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
            assert!(unchecked(&got), "{text}: {got:?}");
        }
    }

    #[test]
    fn a_repository_that_points_to_the_network_is_refused() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        testing::git(&repo, &["add", "."]);
        testing::git(&repo, &["commit", "-m", "one"]);
        let sub = Repo {
            root: dir.path().join("sub"),
            ..repo.clone()
        };
        fs::create_dir(&sub.root).unwrap();
        // Addresses that are kept free for examples. Windows remembers one that does not answer, so
        // each case has its own.
        let mut last = 10;
        let mut refused = |file: &str, text: &str| {
            last += 1;
            let path = dir.path().join(file);
            let old = fs::read(&path).ok();
            let text = text.replace("HOST", &format!("203.0.113.{last}"));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                [old.as_deref().unwrap_or(b""), text.as_bytes()].concat(),
            )
            .unwrap();
            for repo in [&repo, &sub] {
                let start = Instant::now();
                let got = run(repo, &["symbolic-ref", "-q", "HEAD"], b"", BLOB);
                assert!(unchecked(&got), "{file}: {text}: {got:?}");
                assert!(start.elapsed() < Duration::from_millis(1500), "{text}");
            }
            match old {
                Some(old) => fs::write(&path, old).unwrap(),
                None => fs::remove_file(&path).unwrap(),
            }
        };
        let config = ".git/config";
        refused(config, "[include]\npath = //HOST/x");
        refused(".git/commondir", "//HOST/x\n");
        refused(config, "[core]\nworktree = //HOST/x");
        refused(".git/objects/info/alternates", "# x\n//HOST/x\n");

        refused(config, "[INCLUDE]\nPath = \"\\\\/HOST/x\"");
        refused(config, "[include]\npath = \"\\\\??\\\\UNC\\\\HOST\\\\x\"");
        refused(config, "[includeIf \"gitdir:C:/**\"]\npath = //HOST/x");
        refused(config, "[core]\nexcludesFile = //HOST/x");
        refused(config, "[core]\nattributesFile = //HOST/x");
        // Each command looks whether an optional file is there.
        refused(config, "[core]\nhooksPath = :(optional)//HOST/x");
        // Each command that writes the index or files looks for hooks.
        refused(config, "[core]\nhooksPath = //HOST/x");
        refused(config, "[diff]\norderFile = //HOST/x");
        refused(config, "[extensions]\nrefStorage = files:////HOST/x");
        refused(".git/config.worktree", "[include]\npath = //HOST/x");
        refused(".git/objects/info/alternates", "\"\\057\\057HOST/x\"\n");
        // By way of files in the folder.
        fs::write(
            dir.path().join(".git/more"),
            "[include]\npath = ../deep.cfg",
        )
        .unwrap();
        testing::git(&repo, &["config", "include.path", "more"]);
        refused("deep.cfg", "[include]\npath = //HOST/x");
        let other = "../../other";
        fs::write(dir.path().join(".git/objects/info/alternates"), other).unwrap();
        refused("other/info/alternates", "//HOST/x\n");

        // What is on this computer counts as ever, and no longer than it stays so.
        fs::write(dir.path().join("deep.cfg"), "[x]\ny = 5").unwrap();
        assert_eq!(testing::git(&repo, &["config", "x.y"]), "5\n");
        testing::git(&repo, &["config", "remote.o.url", "//203.0.113.1/x"]);
        assert_eq!(head(&repo).as_deref(), Some("main"));
        refused("deep.cfg", "\n[include]\npath = //HOST/x");

        // `.git` may be a file that names the folder.
        fs::rename(dir.path().join(".git"), dir.path().join("moved")).unwrap();
        refused(".git", "gitdir: //HOST/x\n");
        fs::write(dir.path().join(".git"), "gitdir: moved\n").unwrap();
        fs::write(dir.path().join("moved/more"), "").unwrap();
        fs::write(dir.path().join("moved/objects/info/alternates"), "").unwrap();
        assert_eq!(head(&repo).as_deref(), Some("main"));
        refused("moved/config", "[include]\npath = //HOST/x");
    }

    #[test]
    fn output_input_and_errors() {
        let Some((_dir, repo)) = testing::repo() else {
            return;
        };
        let input = "x".repeat(300_000);
        let echo = |limit| run(&repo, &["-c", "alias.e=!cat", "e"], input.as_bytes(), limit);
        let limit = |bytes| Limit {
            time: Duration::from_secs(20),
            bytes,
        };
        assert!(echo(limit(300_000)).unwrap() == input.as_bytes());
        assert_eq!(echo(limit(299_999)), Err(GitError::TooLong));

        let say = "alias.e=!printf 'a\\033[31m'; printf '%0600d' 0 >&2; exit 3";
        let long = run(&repo, &["-c", say, "e"], b"", limit(1000));
        assert_eq!(long, Err(GitError::Failed("0".repeat(500) + "\u{2026}")));
        let say = "alias.e=!printf 'a\\033[31mb' >&2; exit 3";
        let odd = run(&repo, &["-c", say, "e"], b"", limit(1000));
        assert_eq!(odd, Err(GitError::Failed("a\u{241b}[31mb".into())));
    }

    #[test]
    fn errors_say_what_happened() {
        let Some((_dir, repo)) = testing::repo() else {
            return;
        };
        let e = |script: &str| {
            let alias = format!("alias.e=!{script}");
            run(&repo, &["-c", &alias, "e"], b"", BLOB).unwrap_err()
        };
        let silent = "git failed without a message (exit code 3).";
        assert_eq!(e("exit 3"), GitError::Failed(silent.into()));
        let none = "fatal: not a git repository";
        assert_eq!(
            e(&format!("echo '{none}' >&2; exit 1")),
            GitError::NoRepository
        );
        // Said by a hook or a filter.
        let later = e(&format!("echo 'x\n{none}' | sed 's/x/first/' >&2; exit 1"));
        assert!(matches!(later, GitError::Failed(_)), "{later:?}");
    }

    #[test]
    fn variables_of_the_users_shell_do_not_count() {
        let set = "GIT_TRACE GIT_TRACE2_EVENT git_trace_setup GIT_CONFIG_COUNT GIT_CONFIG_KEY_0 \
            GIT_CONFIG_VALUE_12 GIT_CONFIG_PARAMETERS GIT_DIR GIT_COMMON_DIR GIT_NAMESPACE \
            GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES GIT_CURL_VERBOSE";
        let kept = " PATH HOME GIT_CEILING_DIRECTORIES GIT_CONFIG_GLOBAL GIT_SSH";
        let all = [set, kept].concat();
        let names = |s: &str| s.split_whitespace().map(OsString::from).collect::<Vec<_>>();
        let gone: Vec<_> = unwanted(names(&all).into_iter()).collect();
        assert_eq!(gone, names(set));
    }

    #[test]
    fn what_a_program_leaves_behind_holds_nothing_up() {
        let Some((_dir, repo)) = testing::repo() else {
            return;
        };
        let start = Instant::now();
        let args = ["-c", "alias.e=!echo hi; sleep 8 &", "e"];
        let limit = Limit {
            time: Duration::from_secs(20),
            bytes: 100,
        };
        assert_eq!(run(&repo, &args, b"", limit), Ok(b"hi\n".to_vec()));
        assert!(start.elapsed() < Duration::from_secs(6));
    }

    #[test]
    fn status_runs_nothing_and_writes_nothing() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        let file = dir.path().join("a.txt");
        fs::write(&file, "x").unwrap();
        testing::git(&repo, &["add", "."]);
        testing::hook(dir.path(), "post-index-change", "echo x > .git/ran");
        let ran = dir.path().join(".git/ran");
        // Written again, so that git wants to note its new time.
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&file, "x").unwrap();
        let index = || fs::read(dir.path().join(".git/index")).unwrap();
        let before = index();
        status(&repo).unwrap();
        assert!(!ran.exists() && index() == before);
        // It does run for what writes the index.
        testing::git(&repo, &["add", "."]);
        assert!(ran.exists());
    }

    #[test]
    fn fsmonitor_from_the_folder_does_not_run() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        fs::write(dir.path().join("a.txt"), "x").unwrap();
        testing::git(&repo, &["add", "."]);
        fs::write(dir.path().join(".git/spy.sh"), "echo x > .git/ran\n").unwrap();
        testing::git(&repo, &["config", "core.fsmonitor", "sh .git/spy.sh"]);
        let ran = dir.path().join(".git/ran");
        status(&repo).unwrap();
        assert!(!ran.exists());
        // It would run if the setting counted.
        let on = ["-c", "core.fsmonitor=sh .git/spy.sh", "status"];
        testing::git(&repo, &on);
        assert!(ran.exists());
    }

    #[test]
    fn git_does_not_see_the_keys() {
        let Some((_dir, mut repo)) = testing::repo() else {
            return;
        };
        // Set by cargo for every test.
        let sees = |repo: &Repo| {
            testing::git(repo, &["-c", "alias.e=!env", "e"]).contains("CARGO_PKG_NAME=")
        };
        assert!(sees(&repo));
        repo.scrub_env = vec!["CARGO_PKG_NAME".into()];
        assert!(!sees(&repo));
    }

    fn names(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    /// The staged files, from the repository's root.
    fn staged(repo: &Repo) -> Vec<String> {
        let out = testing::git(repo, &["diff", "--cached", "--name-only", "-z"]);
        out.split_terminator('\0').map(str::to_owned).collect()
    }

    #[test]
    fn odd_names_are_staged_exactly() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        let mut odd = vec!["-n.txt", "a b.txt", "\u{fc}.txt", "[a].txt", "a.txt", "#x"];
        for name in &odd {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        // On Windows that is a stream of a file without a name.
        if !cfg!(windows) && fs::write(dir.path().join(":x"), "x").is_ok() {
            odd.push(":x");
        }
        for name in odd {
            stage(&repo, &names(&[name])).unwrap();
            assert_eq!(staged(&repo), [name]);
            unstage(&repo, &names(&[name])).unwrap();
            assert_eq!(staged(&repo), [""; 0]);
        }
        // Git takes no names for all of them.
        stage(&repo, &[]).unwrap();
        assert_eq!(staged(&repo), [""; 0]);
        testing::git(&repo, &["add", "."]);
        unstage(&repo, &[]).unwrap();
        assert!(!staged(&repo).is_empty());
    }

    #[test]
    fn staging_below_the_repositorys_root() {
        let Some((dir, mut repo)) = testing::repo() else {
            return;
        };
        fs::create_dir(dir.path().join("sub")).unwrap();
        for name in ["x.txt", "sub/x.txt"] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        repo.root = dir.path().join("sub");
        stage(&repo, &names(&["x.txt"])).unwrap();
        assert_eq!(staged(&repo), ["sub/x.txt"]);
        assert_eq!(status(&repo).unwrap().outside, 0);
        // Not even a file of the same repository, if it is above the open folder.
        assert!(stage(&repo, &names(&["../x.txt"])).is_err());
        assert_eq!(staged(&repo), ["sub/x.txt"]);
        // A commit takes those too: here one that is moved into the folder, and another.
        testing::git(&repo, &["commit", "-m", "one"]);
        fs::write(dir.path().join("sub/x.txt"), "2").unwrap();
        testing::git(&repo, &["add", "../x.txt"]);
        testing::git(&repo, &["commit", "-m", "two"]);
        testing::git(&repo, &["mv", "../x.txt", "to.txt"]);
        fs::write(dir.path().join("sub2.txt"), "2").unwrap();
        testing::git(&repo, &["add", "../sub2.txt"]);
        assert_eq!(status(&repo).unwrap().outside, 2);
        repo.root = dir.path().to_owned();
        assert_eq!(status(&repo).unwrap().outside, 0);
    }

    #[test]
    fn a_hook_that_is_stopped_after_the_commit() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        let limit = || Limit {
            time: Duration::from_secs(4),
            bytes: 1000,
        };
        // Also for the first commit.
        for text in ["1", "2"] {
            fs::write(dir.path().join("a.txt"), text).unwrap();
            stage(&repo, &names(&["a.txt"])).unwrap();
            testing::hook(dir.path(), "post-commit", "sleep 30");
            let got = commit_within(&repo, text, BLOB.time, limit());
            assert_eq!(got, Err(GitError::HookStopped));
            let said = testing::git(&repo, &["log", "-1", "--format=%s"]);
            assert_eq!(said.trim_end(), text);
        }
        testing::hook(dir.path(), "pre-commit", "sleep 30");
        fs::write(dir.path().join("a.txt"), "3").unwrap();
        stage(&repo, &names(&["a.txt"])).unwrap();
        let got = commit_within(&repo, "3", BLOB.time, limit());
        assert_eq!(got, Err(GitError::Timeout));
    }

    /// Else a commit that did not happen could be taken for one, by the commit before it.
    #[test]
    fn without_the_last_commit_nothing_is_committed() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        fs::write(dir.path().join("a.txt"), "2").unwrap();
        stage(&repo, &names(&["a.txt"])).unwrap();
        testing::hook(dir.path(), "pre-commit", "echo x > .git/ran");
        let got = commit_within(&repo, "two", Duration::ZERO, COMMIT);
        assert_eq!(got, Err(GitError::Timeout));
        assert!(!dir.path().join(".git/ran").exists());
    }

    #[test]
    fn unstage_before_the_first_commit() {
        let Some((dir, repo)) = testing::repo() else {
            return;
        };
        for name in ["a.txt", "b.txt"] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        testing::git(&repo, &["add", "."]);
        unstage(&repo, &names(&["a.txt"])).unwrap();
        assert_eq!(staged(&repo), ["b.txt"]);
        assert!(dir.path().join("a.txt").exists());
    }

    #[test]
    fn discard_restores_the_index_not_head() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let file = dir.path().join("a.txt");
        fs::write(&file, "2").unwrap();
        stage(&repo, &names(&["a.txt"])).unwrap();
        fs::write(&file, "3").unwrap();
        discard(&repo, || names(&["a.txt"])).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"2");
        assert_eq!(staged(&repo), ["a.txt"]);
    }

    #[test]
    fn branches_are_listed_and_switched_by_their_own_names() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let read = || fs::read_to_string(dir.path().join("a.txt")).unwrap();
        // `git branch` refuses the last three, but a repository can come with them.
        let odd = ["feature/x", "\u{fc}", "-f", "-", "@"];
        for name in odd {
            let name = format!("refs/heads/{name}");
            testing::git(&repo, &["update-ref", &name, "HEAD"]);
        }
        testing::git(&repo, &["checkout", "-b", "other"]);
        fs::write(dir.path().join("a.txt"), "other").unwrap();
        testing::git(&repo, &["commit", "-am", "other"]);
        // With a tag of the same name git calls the branch `heads/main`, and the tag `main`.
        testing::git(&repo, &["tag", "main"]);
        let names = ["-", "-f", "@", "feature/x", "main", "other", "\u{fc}"];
        assert_eq!(branches(&repo).unwrap(), names);
        for name in ["-f", "\u{fc}", "other", "feature/x", "other", "main"] {
            switch(&repo, name).unwrap();
            assert_eq!(head(&repo).as_deref(), Some(name));
            assert_eq!(
                read(),
                if name == "other" { "other" } else { "x" },
                "{name}"
            );
        }
        // These would bring another branch, and what is no branch no detached commit.
        for name in ["-", "@", "HEAD~0", "none", "--detach"] {
            assert!(matches!(switch(&repo, name), Err(GitError::Failed(_))));
            assert_eq!(head(&repo).as_deref(), Some("main"), "{name}");
        }
    }

    #[test]
    fn a_switch_does_not_replace_an_ignored_file() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let file = dir.path().join(".env");
        testing::git(&repo, &["checkout", "-b", "other"]);
        fs::write(&file, "theirs").unwrap();
        testing::git(&repo, &["add", "."]);
        testing::git(&repo, &["commit", "-m", "two"]);
        testing::git(&repo, &["checkout", "main"]);
        fs::write(dir.path().join(".git/info/exclude"), ".env\n").unwrap();
        fs::write(&file, "mine").unwrap();
        let Err(GitError::Failed(why)) = switch(&repo, "other") else {
            panic!("not refused")
        };
        assert!(why.contains(".env"), "{why}");
        assert_eq!(fs::read(&file).unwrap(), b"mine");
        assert_eq!(head(&repo).as_deref(), Some("main"));
    }

    /// As after a switch that was stopped, when the user goes back to the branch before.
    #[test]
    fn a_switch_to_the_same_branch_can_fail_too() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        fs::write(dir.path().join(".git/index.lock"), "").unwrap();
        let got = switch(&repo, "main");
        let Err(GitError::Failed(why)) = got else {
            panic!("{got:?}")
        };
        assert!(why.contains("index.lock"), "{why}");
    }

    #[test]
    fn a_cut_error_says_so() {
        let GitError::Failed(whole) = failed(&"x".repeat(MAX_ERROR)) else {
            panic!()
        };
        assert_eq!(whole, "x".repeat(MAX_ERROR));
        // The limit is in the middle of a character.
        let long = "x".to_owned() + &"\u{fc}".repeat(MAX_ERROR);
        let cut = format!("x{}\u{2026}", "\u{fc}".repeat(MAX_ERROR / 2 - 1));
        assert_eq!(failed(&long), GitError::Failed(cut));
    }

    #[test]
    fn a_switch_that_is_stopped_is_told_from_its_hook() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        testing::git(&repo, &["checkout", "-b", "other"]);
        fs::write(dir.path().join("a.txt"), "2").unwrap();
        testing::git(&repo, &["commit", "-am", "two"]);
        let limit = || Limit {
            time: Duration::from_secs(4),
            bytes: 1000,
        };
        for (to, script) in [("main", "sleep 30"), ("other", "exit 1")] {
            testing::hook(dir.path(), "post-checkout", script);
            let got = switch_within(&repo, to, limit()).unwrap();
            assert!(got.hook_failed && got.left.is_none());
            assert_eq!(head(&repo).as_deref(), Some(to));
        }
        fs::write(dir.path().join(".git/info/attributes"), "a.txt filter=x\n").unwrap();
        testing::git(&repo, &["config", "filter.x.smudge", "sleep 30"]);
        testing::git(&repo, &["config", "filter.x.clean", "cat"]);
        let got = switch_within(&repo, "main", limit());
        assert_eq!(got, Err(GitError::Timeout));
        assert_eq!(head(&repo).as_deref(), Some("other"));
    }

    #[test]
    fn the_branch_is_asked_for_again_while_the_settings_are_replaced() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        let config = dir.path().join(".git/config");
        let good = fs::read(&config).unwrap();
        fs::write(&config, "[").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(AGAIN / 2);
                fs::write(&config, good).unwrap();
            });
            assert_eq!(head(&repo).as_deref(), Some("main"));
        });
        fs::write(&config, "[").unwrap();
        assert_eq!(head(&repo), None);
    }

    #[test]
    fn a_message_may_start_with_a_hash() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        fs::write(dir.path().join("a.txt"), "2").unwrap();
        stage(&repo, &names(&["a.txt"])).unwrap();
        commit(&repo, "#1 fix\n\n# more\n").unwrap();
        let said = testing::git(&repo, &["log", "-1", "--format=%B"]);
        assert_eq!(said.trim_end(), "#1 fix\n\n# more");
    }

    #[test]
    fn a_hook_may_name_files_by_a_pattern() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        fs::write(dir.path().join("a.txt"), "2").unwrap();
        stage(&repo, &names(&["a.txt"])).unwrap();
        fs::write(dir.path().join("new.txt"), "x").unwrap();
        testing::hook(dir.path(), "pre-commit", "git add -- '*.txt'");
        commit(&repo, "two").unwrap();
        let files = testing::git(&repo, &["ls-tree", "--name-only", "HEAD"]);
        assert_eq!(files, "a.txt\nnew.txt\n");
    }

    #[test]
    fn why_nothing_changed_can_be_read() {
        let Some((dir, repo)) = committed() else {
            return;
        };
        // Git says this where answers go.
        let Err(GitError::Failed(why)) = commit(&repo, "two") else {
            panic!("there was nothing to commit")
        };
        assert!(why.contains("nothing to commit"), "{why}");
        testing::hook(dir.path(), "pre-commit", "echo looked at it >&2");
        let Err(GitError::Failed(why)) = commit(&repo, "two") else {
            panic!("there was nothing to commit")
        };
        assert!(
            why.contains("looked at it") && why.contains("nothing to commit"),
            "{why}"
        );
        // As a git that was ended leaves it. It may be another's, so it stays.
        let lock = dir.path().join(".git/index.lock");
        fs::write(&lock, "").unwrap();
        fs::write(dir.path().join("a.txt"), "2").unwrap();
        let Err(GitError::Failed(why)) = stage(&repo, &names(&["a.txt"])) else {
            panic!("the index is locked")
        };
        assert!(why.contains("index.lock': File exists"), "{why}");
        assert!(lock.exists());
    }

    #[test]
    fn files_that_are_elsewhere_are_not_touched() {
        let Some((dir, mut repo)) = testing::repo() else {
            return;
        };
        let file = |name: &str| dir.path().join(name).join("a.txt");
        for name in ["work", "other"] {
            fs::create_dir(dir.path().join(name)).unwrap();
            fs::write(file(name), "1").unwrap();
        }
        repo.root = dir.path().join("work");
        testing::git(&repo, &["init", "-b", "main"]);
        for (key, value) in [("user.name", "t"), ("user.email", "t@t")] {
            testing::git(&repo, &["config", key, value]);
        }
        let paths = names(&["a.txt"]);
        stage(&repo, &paths).unwrap();
        commit(&repo, "one").unwrap();
        testing::git(&repo, &["config", "core.worktree", "../../other"]);
        for name in ["work", "other"] {
            fs::write(file(name), "2").unwrap();
        }
        let index = || fs::read(dir.path().join("work/.git/index")).unwrap();
        let before = index();
        let refused = Err(failed(
            "This repository's files are not in the open folder.",
        ));
        assert_eq!(stage(&repo, &paths), refused);
        assert_eq!(unstage(&repo, &paths), refused);
        // First: what takes time must not come between the look at the files and git.
        assert_eq!(discard(&repo, || panic!("looked too early")), refused);
        assert_eq!(commit(&repo, "two"), refused);
        assert_eq!(switch(&repo, "main").map(drop), refused);
        assert!(index() == before);
        for name in ["work", "other"] {
            assert_eq!(fs::read(file(name)).unwrap(), b"2");
        }

        // Nor by way of a link.
        testing::git(&repo, &["config", "--unset", "core.worktree"]);
        fs::create_dir(repo.root.join("sub")).unwrap();
        fs::write(repo.root.join("sub/a.txt"), "1").unwrap();
        let paths = names(&["sub/a.txt"]);
        stage(&repo, &paths).unwrap();
        fs::remove_dir_all(repo.root.join("sub")).unwrap();
        if testing::link_dir(&dir.path().join("other"), &repo.root.join("sub")) {
            assert_eq!(discard(&repo, || paths), refused);
            assert_eq!(fs::read(file("other")).unwrap(), b"2");
        }
    }

    #[test]
    fn what_is_noted_of_a_git() {
        let ended = |code, out: &str, said: &str| {
            let (out, said) = (out.as_bytes().to_vec(), said.as_bytes().to_vec());
            let last = said.clone();
            Ok(Ended {
                code,
                out,
                said,
                last,
            })
        };
        let noted = |args: &[&str], got: Result<Ended, GitError>| {
            let ((), mut ran) = noted(|| note(args, Duration::ZERO, &got));
            let Ran { command, error } = ran.remove(0);
            (command, error)
        };
        // An answer, not a failure.
        for args in [
            ["symbolic-ref", "-q", "HEAD"],
            ["rev-parse", "-q", "--verify"],
        ] {
            let (command, error) = noted(&args, ended(Some(1), "", ""));
            assert!(command.ends_with(" [0 ms]") && error.is_none(), "{command}");
            let (command, _) = noted(&args, ended(Some(128), "", "bad"));
            assert!(command.ends_with("exit code 128]"));
        }
        // One that says nothing has failed all the same.
        let (command, _) = noted(&["commit"], ended(Some(1), "", ""));
        assert!(command.ends_with(" [0 ms, exit code 1]"));
        let (command, error) = noted(&["status"], ended(None, "", ""));
        assert!(command.ends_with(" [0 ms, no exit code]"));
        assert_eq!(error.unwrap(), "git was ended by another program.");
        // One long line: its start.
        for end in ["", "\n"] {
            let long = format!("fatal: https://me:pw@h {}{end}", "x".repeat(5_000));
            for (out, said) in [("", &*long), (&*long, "")] {
                let (_, error) = noted(&["commit"], ended(Some(1), out, said));
                let error = error.unwrap();
                assert!(error.starts_with("fatal: https://h x"), "{error}");
                assert!(error.ends_with('\u{2026}') && error.len() < 1_000);
            }
        }
        // Of many lines the last ones, whole.
        let many = format!("{}why", "a line\n".repeat(1_000));
        let (_, error) = noted(&["commit"], ended(Some(1), "", &many));
        let error = error.unwrap();
        assert!(error.starts_with("a line\n") && error.ends_with("why"));
    }

    #[test]
    fn an_error_holds_no_login() {
        let said = "see https://me:se/cret@host/x";
        for e in [failed(said), failed_last(said)] {
            assert_eq!(e, GitError::Failed("see https://host/x".into()));
        }
        // Cut inside it.
        let said = format!("{} https://me:secret@host/x", "x".repeat(MAX_ERROR - 14));
        let GitError::Failed(shown) = failed(&said) else {
            panic!()
        };
        assert!(!shown.contains("me:"), "{shown}");
    }
}
