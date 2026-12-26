//! Running git and reading what it prints. The app starts git nowhere else.
//!
//! The folder and its `.git/config` may come from a stranger, so git gets no shell, no key and no
//! terminal, and what would run a program from there is off. One thing is left: `status` runs the
//! filters (`filter.<name>.clean`) that the repository's own config names, as there is no switch
//! for them. So call `status` only once the user has opened Source Control.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use openide_agent::tools::{kill_tree, prepare};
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
/// How long the output of a git that has ended may be silent: a program that a hook left running
/// can hold it open.
const QUIET: Duration = Duration::from_millis(500);

#[derive(Debug, PartialEq)]
pub enum GitError {
    Missing,
    NoRepository,
    Timeout,
    TooLong,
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

/// Sends what comes until it ends or nobody wants more.
fn send_all(mut from: impl Read + Send + 'static, tx: Sender<(bool, Vec<u8>)>, is_error: bool) {
    std::thread::spawn(move || {
        let mut chunk = [0; 8192];
        while let Ok(n @ 1..) = from.read(&mut chunk) {
            if tx.send((is_error, chunk[..n].to_vec())).is_err() {
                break;
            }
        }
    });
}

/// What git prints for `args`, if it succeeds. Blocks: not for the UI thread.
pub fn run(repo: &Repo, args: &[&str], input: &[u8], limit: Limit) -> Result<Vec<u8>, GitError> {
    let start = Instant::now();
    let mut git = Command::new("git");
    prepare(&mut git, &repo.scrub_env);
    git.args(SAFE).args(args).current_dir(&repo.root);
    git.envs(ENV.iter().copied());
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        git.env_remove(name);
    }
    // Tests must not depend on the settings of the machine.
    #[cfg(test)]
    git.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    git.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = git.spawn().map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => GitError::Missing,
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

    let (mut out, mut said) = (Vec::new(), Vec::new());
    let mut heard = Instant::now();
    let mut ended = None;
    let status = loop {
        let got = rx.recv_timeout(Duration::from_millis(10));
        let closed = matches!(got, Err(RecvTimeoutError::Disconnected));
        if let Ok((is_error, chunk)) = got {
            heard = Instant::now();
            if !is_error {
                out.extend(chunk);
            } else if said.len() < 2 * MAX_ERROR {
                said.extend(chunk);
            }
        }
        if out.len() > limit.bytes {
            kill_tree(&mut child);
            return Err(GitError::TooLong);
        }
        let late = start.elapsed() >= limit.time;
        if let Some(status) = ended {
            if closed || late || heard.elapsed() >= QUIET {
                break status;
            }
            continue;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                ended = Some(status);
                heard = Instant::now();
            }
            Ok(None) if !late => {
                if closed {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(None) => {
                kill_tree(&mut child);
                return Err(GitError::Timeout);
            }
            Err(e) => {
                kill_tree(&mut child);
                return Err(failed(&e.to_string()));
            }
        }
    };
    if status.success() {
        return Ok(out);
    }
    let said = String::from_utf8_lossy(&said);
    let none = |l: &str| l.starts_with("fatal: not a git repository");
    Err(match said.lines().any(none) {
        true => GitError::NoRepository,
        false => failed(&said),
    })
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
    let args = [
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--untracked-files=all",
        "--",
        ".",
    ];
    Ok(parse_status(&run(repo, &args, b"", STATUS)?, prefix))
}

/// The branch, also before its first commit, or the short commit if none is checked out.
pub fn head(repo: &Repo) -> Option<String> {
    let ask = |args: &[&str]| text(run(repo, args, b"", BLOB).ok()?).ok();
    // Not `--short`, which says `heads/x` if there is a tag `x` too.
    let name =
        ask(&["symbolic-ref", "-q", "HEAD"]).or_else(|| ask(&["rev-parse", "--short", "HEAD"]))?;
    let name = name.trim_end();
    Some(name.strip_prefix("refs/heads/").unwrap_or(name).to_owned())
}

/// The text of a file in a commit (`HEAD`), or in the index (an empty `rev`). `None` if it is not
/// there; a file that is not text is an error.
pub fn blob(repo: &Repo, rev: &str, path: &str) -> Result<Option<String>, GitError> {
    // `./` is from the open folder. With `-q` git says nothing if there is no such file.
    let name = format!("{rev}:./{path}");
    let id = match run(repo, &["rev-parse", "-q", "--verify", &name], b"", BLOB) {
        Err(GitError::Failed(said)) if said.is_empty() => return Ok(None),
        id => text(id?)?,
    };
    let bytes = run(repo, &["cat-file", "blob", id.trim_end()], b"", BLOB)?;
    text(bytes).map(Some)
}

fn text(bytes: Vec<u8>) -> Result<String, GitError> {
    String::from_utf8(bytes).map_err(|_| failed("not UTF-8 text"))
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
        assert!(matches!(blob("HEAD", "odd"), Err(GitError::Failed(_))));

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

    #[test]
    fn a_git_that_hangs_is_ended() {
        let Some((_dir, repo)) = testing::repo() else {
            return;
        };
        let start = Instant::now();
        // The odd number tells it from others on this machine.
        let time = format!("60.0{}", std::process::id());
        let args = ["-c", &format!("alias.hang=!sleep {time}"), "hang"];
        assert_eq!(run(&repo, &args, b"", second(1000)), Err(GitError::Timeout));
        assert!(start.elapsed() < Duration::from_secs(5));

        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut system = System::new().unwrap();
        let cmd = ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always);
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, cmd);
        let mut all = system.processes().values();
        let left = all.find(|p| {
            let mut args = p.cmd().iter();
            args.any(|a| a.to_string_lossy().contains(&time))
        });
        assert!(left.is_none(), "{left:?}");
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
