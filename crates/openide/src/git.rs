//! Running git and reading what it prints. The app starts git nowhere else.
//!
//! The folder and its `.git/config` may come from a stranger, so git gets no shell, no key and no
//! terminal, what would run a program from there is off, and `local_only` refuses a repository that
//! would make git contact another computer. Two things are left, as there is no switch for them.
//! `status` runs the filters (`filter.<name>.clean` and `.process`) that the repository's own config
//! names, and those that the `.git/config` of a checked-in submodule names (not those of another
//! repository that is just in the folder). And a submodule's `.git` may point to a network path. So
//! call `status` only once the user has opened Source Control.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use openide_agent::tools::{Group, in_git_repo, prepare};
use openide_agent::workspace::is_temp;

use crate::agent_panel::visible;
use crate::follow::MAX_TEXT;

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
/// For one file, and for short answers.
pub const BLOB: Limit = Limit {
    time: Duration::from_secs(2),
    bytes: MAX_TEXT,
};
const MAX_ENTRIES: usize = 5_000;
const MAX_ERROR: usize = 500;
const TURN: Duration = Duration::from_millis(10);
/// For so many turns the output of a git that has ended may be silent: a program that a hook left
/// running can hold it open. Not a time, which also runs while the computer sleeps.
const QUIET: u32 = 50;
/// Settings files, and folders of objects, that one repository may name.
const MAX_FILES: usize = 20;
const MAX_FILE: u64 = 1024 * 1024;

#[derive(Debug, PartialEq)]
pub enum GitError {
    Missing,
    NoRepository,
    Timeout,
    TooLong,
    /// The answer is not UTF-8.
    NotText,
    /// What git said, fit to be shown.
    Failed(String),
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
    let said = visible(said.trim());
    GitError::Failed(said[..said.floor_char_boundary(MAX_ERROR)].to_owned())
}

type Stamp = Option<(u64, Option<SystemTime>)>;
/// Files that were looked at, or looked for.
type Looked = Vec<(PathBuf, Stamp)>;

/// The folders whose repository names only places on this computer, while these files stay.
static LOCAL: Mutex<BTreeMap<PathBuf, Looked>> = Mutex::new(BTreeMap::new());

fn stamp(path: &Path) -> Stamp {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// The place that a file in `folder` names. An error if it is on another computer: opening it can
/// make Windows log in there.
fn place(folder: &Path, named: &str) -> Result<PathBuf, GitError> {
    let named = named.trim();
    let named = named.strip_prefix(":(optional)").unwrap_or(named).trim();
    let host = named.strip_prefix("file://");
    let named = named.split_once("://").map_or(named, |(_, rest)| rest);
    let slashes = named.replace('\\', "/");
    if slashes.starts_with("//")
        || slashes.starts_with("/??/")
        || host.is_some_and(|h| !h.is_empty() && !h.starts_with(['/', '\\']))
    {
        return Err(failed("This repository points to a network path."));
    }
    if let Some(rest) = named.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return Ok(home.join(rest));
    }
    Ok(folder.join(named))
}

fn read(path: &Path, looked: &mut Looked) -> Result<Option<String>, GitError> {
    looked.push((path.to_owned(), stamp(path)));
    let Ok(meta) = fs::metadata(path) else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Ok(None);
    }
    if meta.len() > MAX_FILE {
        return Err(failed("A file in this repository's .git is too large."));
    }
    let bytes = fs::read(path).map_err(|e| failed(&e.to_string()))?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The folder that the worktree `git_dir` shares with the others, if it is one.
fn common_dir(git_dir: &Path, looked: &mut Looked) -> Result<Option<PathBuf>, GitError> {
    let named = read(&git_dir.join("commondir"), looked)?;
    named.map(|n| place(git_dir, &n)).transpose()
}

/// Refuses a repository that has git open a file on another computer: `status` or less would do
/// it, and `head` is asked for as soon as a folder opens. Git itself is not started in the folder
/// for this.
// shortcut: links in `.git` that lead to the network are not looked for; only one who may make
// links on this computer can put them there.
fn local_only(repo: &Repo) -> Result<(), GitError> {
    let known = || LOCAL.lock().unwrap_or_else(PoisonError::into_inner);
    if (known().get(&repo.root)).is_some_and(|l| l.iter().all(|(p, was)| stamp(p) == *was)) {
        return Ok(());
    }
    let mut looked = Vec::new();
    let (mut configs, mut objects) = (Vec::new(), Vec::new());
    for above in repo.root.ancestors() {
        // Git looks whether the folder itself holds a repository, too.
        common_dir(above, &mut looked)?;
        let dot = above.join(".git");
        let git_dir = match read(&dot, &mut looked)? {
            Some(text) => place(above, text.strip_prefix("gitdir:").unwrap_or(&text))?,
            None if dot.is_dir() => dot,
            None => continue,
        };
        let common = common_dir(&git_dir, &mut looked)?.unwrap_or_else(|| git_dir.clone());
        configs.extend([common.join("config"), git_dir.join("config.worktree")]);
        objects.push(common.join("objects"));
    }

    let mut at = 0;
    while let Some(file) = configs.get(at).cloned() {
        at += 1;
        if at > MAX_FILES {
            return Err(failed("This repository has too many settings files."));
        }
        if read(&file, &mut looked)?.is_none() {
            continue;
        }
        for (key, value) in settings(repo, &file)? {
            let include =
                key == "include.path" || key.starts_with("includeif.") && key.ends_with(".path");
            let opened = [
                "core.worktree",
                "core.excludesfile",
                "core.attributesfile",
                "diff.orderfile",
                "extensions.refstorage",
            ];
            // Git looks for an optional file as soon as it reads the setting.
            if include || opened.contains(&&*key) || value.starts_with(":(optional)") {
                let place = place(file.parent().unwrap_or(&file), &value)?;
                if include && !configs.contains(&place) {
                    configs.push(place);
                }
            }
        }
    }
    let mut at = 0;
    while let Some(folder) = objects.get(at).cloned() {
        at += 1;
        if at > MAX_FILES {
            return Err(failed("This repository borrows from too many others."));
        }
        let more = read(&folder.join("info/alternates"), &mut looked)?.unwrap_or_default();
        for line in more.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // A quoted one can spell its slashes in other ways, and is rare.
            let place = place(&folder, if line.starts_with('"') { "//" } else { line })?;
            if !objects.contains(&place) {
                objects.push(place);
            }
        }
    }
    known().insert(repo.root.clone(), looked);
    Ok(())
}

/// What this one settings file says, without those it names. Sections and keys are in small letters.
fn settings(repo: &Repo, file: &Path) -> Result<Vec<(String, String)>, GitError> {
    let elsewhere = Repo {
        root: std::env::temp_dir(),
        scrub_env: repo.scrub_env.clone(),
    };
    let file = file.to_string_lossy();
    let args = ["config", "--no-includes", "--file", &file, "-z", "--list"];
    let out = start(&elsewhere, &args, b"", BLOB)?.answer()?;
    let out = String::from_utf8_lossy(&out);
    let each = out.split_terminator('\0');
    let each = each.map(|e| e.split_once('\n').unwrap_or((e, "")));
    Ok(each.map(|(k, v)| (k.into(), v.into())).collect())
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
    said: Vec<u8>,
}

impl Ended {
    /// What it printed, if it succeeded.
    fn answer(self) -> Result<Vec<u8>, GitError> {
        if self.code == Some(0) {
            return Ok(self.out);
        }
        let said = String::from_utf8_lossy(&self.said);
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

/// What git prints for `args`, if it succeeds. Blocks: not for the UI thread.
pub fn run(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Vec<u8>, GitError> {
    ask(repo, args, input, limit)?.answer()
}

fn ask(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Ended, GitError> {
    local_only(repo)?;
    start(repo, args, input, limit)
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
    let mut child = git.spawn().map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => GitError::Missing,
        _ => failed(&e.to_string()),
    })?;
    let group = Group::of(&child);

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

    let (mut out, mut said) = (Vec::new(), Vec::new());
    let mut quiet = 0;
    let mut ended = None;
    let wrong = loop {
        let mut closed = false;
        match rx.recv_timeout(TURN) {
            Ok((is_error, Ok(chunk))) => {
                quiet = 0;
                if !is_error {
                    out.extend(chunk);
                } else if said.len() < 2 * MAX_ERROR {
                    said.extend(chunk);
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
            return Ok(Ended { code, out, said });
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

/// What changed in the open folder. May run filters that the repository names, see above.
pub fn status(repo: &Repo) -> Result<Status, GitError> {
    let prefix = text(run(repo, &["rev-parse", "--show-prefix"], b"", BLOB)?)?;
    let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
    Ok(parse_status(&run(repo, STATUS_ARGS, b"", STATUS)?, prefix))
}

/// The branch, also before its first commit, or the short commit if none is checked out.
pub fn head(repo: &Repo) -> Option<String> {
    // Asked for each folder that opens. A git that runs in it keeps it from being moved or deleted.
    if !in_git_repo(&repo.root) {
        return None;
    }
    let say = |args: &[&str]| text(run(repo, args, b"", BLOB).ok()?).ok();
    // Not `--short`, which says `heads/x` if there is a tag `x` too.
    let name =
        say(&["symbolic-ref", "-q", "HEAD"]).or_else(|| say(&["rev-parse", "--short", "HEAD"]))?;
    let name = name.trim_end();
    Some(name.strip_prefix("refs/heads/").unwrap_or(name).to_owned())
}

/// The text of a file in a commit (`HEAD`), or in the index (an empty `rev`). `None` if it is not
/// there; a file that is not text is an error.
pub fn blob(repo: &Repo, rev: &str, path: &str) -> Result<Option<String>, GitError> {
    // `./` is from the open folder.
    let name = format!("{rev}:./{path}");
    let id = ask(repo, &["rev-parse", "-q", "--verify", &name], b"", BLOB)?;
    // With `-q` that is for a name that leads to nothing. Other errors have 128.
    if id.code == Some(1) {
        return Ok(None);
    }
    let id = text(id.answer()?)?;
    let bytes = run(repo, &["cat-file", "blob", id.trim_end()], b"", BLOB)?;
    text(bytes).map(Some)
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
                let why = "This repository points to a network path.";
                assert_eq!(got, Err(GitError::Failed(why.into())), "{file}: {text}");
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
        refused(config, "[diff]\norderFile = //HOST/x");
        refused(config, "[extensions]\nrefStorage = files:////HOST/x");
        refused(".git/config.worktree", "[include]\npath = //HOST/x");
        refused(".git/objects/info/alternates", "\"\\057\\057HOST/x\"\n");
        // Without a `.git` git may still take the folder itself for one.
        refused("commondir", "//HOST/x\n");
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
        assert_eq!(long, Err(GitError::Failed("0".repeat(500))));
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
        let script = dir.path().join(".git/hooks/post-index-change");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, "#!/bin/sh\necho x > .git/ran\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        }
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
}
