//! The pipes to a language server: frames, the program, and the threads that read and write.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use openide_agent::tools::{self, Group, prepare};
use regex::{Captures, Regex};
use serde_json::Value;

use crate::agent_panel::visible;
use crate::app::Wake;
use crate::output::without_logins;

/// Of one message, in bytes.
// shortcut: 64 MB of small values (`[0,0,..]`) take about 1.1 GB once parsed; read into types, or
// lower this, if a server ever does that.
const MAX_FRAME: usize = 64 * 1024 * 1024;
const MAX_HEADER: usize = 8 * 1024;
/// Messages read and not yet taken, and their bytes. Then the reader waits, and so the server.
const MAX_UNREAD: usize = 256;
const MAX_UNREAD_BYTES: usize = 64 * 1024 * 1024;
/// Of the end of what the server says on stderr.
const MAX_STDERR: usize = 8 * 1024;
/// Of a text from a server that is shown, in bytes.
const MAX_ERROR: usize = 200;
/// Of such a text that is looked at.
const MAX_SEEN: usize = 64 * 1024;
/// More than the home folder takes, however it is spelled.
const MAX_HOME: usize = 1024;
const RUSTUP_LIMIT: Duration = Duration::from_secs(10);
const TURN: Duration = Duration::from_millis(20);
/// How often a quiet server is looked at, whether it still runs.
const LOOK: Duration = Duration::from_millis(500);

/// Cuts what a server writes into messages.
#[derive(Default)]
pub struct Frames {
    buffer: Vec<u8>,
    /// Of the body that comes next, once its header is read.
    length: Option<usize>,
}

impl Frames {
    /// After an error there is no telling where the next message starts.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Value>, String> {
        self.buffer.extend_from_slice(bytes);
        let mut messages = Vec::new();
        let mut at = 0;
        loop {
            let rest = &self.buffer[at..];
            if let Some(length) = self.length {
                let Some(body) = rest.get(..length) else {
                    break;
                };
                let message = serde_json::from_slice(body);
                messages.push(message.map_err(|e| format!("It sent a broken message: {e}"))?);
                self.length = None;
                at += length;
            } else {
                let end = rest
                    .windows(4)
                    .take(MAX_HEADER)
                    .position(|w| w == b"\r\n\r\n");
                let Some(end) = end else {
                    if rest.len() > MAX_HEADER {
                        return Err("It sent a header that is too long.".into());
                    }
                    break;
                };
                self.length = Some(length_in(&rest[..end])?);
                at += end + 4;
            }
        }
        self.buffer.drain(..at);
        Ok(messages)
    }
}

fn length_in(header: &[u8]) -> Result<usize, String> {
    let header = String::from_utf8_lossy(header);
    let length = header.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        let is_it = name.trim().eq_ignore_ascii_case("content-length");
        is_it.then(|| value.trim().parse::<usize>().ok())?
    });
    match length {
        Some(n) if n <= MAX_FRAME => Ok(n),
        Some(_) => Err("It sent a message that is too long.".into()),
        None => Err("It sent a message without a length.".into()),
    }
}

pub enum Incoming {
    Message(Value, Unread),
    /// The last one: why there are no more. Fit to be shown.
    Closed(String),
}

/// How many bytes are read and not yet taken.
#[derive(Default)]
struct Count {
    bytes: Mutex<usize>,
    less: Condvar,
}

/// The share of one message in the count, until it is dropped. A `Conn` that is dropped drops its
/// messages too, so that the reader does not wait for ever.
pub struct Unread(Arc<Count>, usize);

impl Unread {
    fn new(count: &Arc<Count>, bytes: usize) -> Unread {
        *lock(&count.bytes) += bytes;
        Unread(count.clone(), bytes)
    }
}

impl Drop for Unread {
    fn drop(&mut self) {
        *lock(&self.0.bytes) -= self.1;
        self.0.less.notify_all();
    }
}

pub struct Launch {
    /// An absolute path.
    pub program: PathBuf,
    pub args: Vec<String>,
    pub root: PathBuf,
    /// Variables that hold API keys.
    pub scrub_env: Vec<String>,
}

enum Process {
    Starting,
    Running(Child, Group),
    /// Ended by us, or there never was one. What is about to start must not.
    Over,
}

/// The two pipes to a server, and its program if `start` made it. Dropping it ends the program and
/// all that it started.
pub struct Conn {
    pub incoming: Receiver<Incoming>,
    outgoing: Sender<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    process: Arc<Mutex<Process>>,
}

/// What the threads have of a `Conn`.
struct Ends {
    to_app: ToApp,
    from_app: Receiver<Vec<u8>>,
    waiting: Arc<AtomicUsize>,
    process: Arc<Mutex<Process>>,
}

#[derive(Clone)]
struct ToApp(SyncSender<Incoming>, Wake);

impl ToApp {
    /// False if nobody listens any more. Wakes for each message: with the channel full, a wake
    /// after several would never come.
    fn send(&self, incoming: Incoming) -> bool {
        let sent = self.0.send(incoming).is_ok();
        (self.1)();
        sent
    }
}

impl Conn {
    /// Returns at once: a thread starts the program. If that fails, `Closed` says so.
    pub fn start(l: Launch, wake: Wake) -> Conn {
        let (conn, ends) = Conn::new(Process::Starting, wake);
        thread::spawn(move || {
            let to_app = ends.to_app.clone();
            let why = run(&l, ends);
            to_app.send(Incoming::Closed(why));
        });
        conn
    }

    #[cfg(test)]
    pub fn over(
        read: impl Read + Send + 'static,
        write: impl Write + Send + 'static,
        wake: Wake,
    ) -> Conn {
        let (conn, ends) = Conn::new(Process::Over, wake);
        let to_app = ends.to_app.clone();
        thread::spawn(move || write_all(write, ends));
        thread::spawn(move || {
            let why = read_all(read, &to_app).unwrap_or_else(|| ENDED.into());
            to_app.send(Incoming::Closed(why));
        });
        conn
    }

    fn new(process: Process, wake: Wake) -> (Conn, Ends) {
        let (to_app, incoming) = sync_channel(MAX_UNREAD);
        let (outgoing, from_app) = channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let process = Arc::new(Mutex::new(process));
        let ends = Ends {
            to_app: ToApp(to_app, wake),
            from_app,
            waiting: waiting.clone(),
            process: process.clone(),
        };
        let conn = Conn {
            incoming,
            outgoing,
            waiting,
            process,
        };
        (conn, ends)
    }

    /// Never waits. What is sent before the program runs goes to it once it does.
    pub fn send(&self, message: &Value) {
        let body = message.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
        self.waiting.fetch_add(frame.len(), Ordering::Relaxed);
        // Fails only once the pipe is closed, and then `Closed` comes.
        let _ = self.outgoing.send(frame);
    }

    /// Bytes that are not written yet.
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Waits until the program has ended by itself, or for `limit`.
    pub fn wait(&self, limit: Duration) {
        let start = Instant::now();
        while start.elapsed() < limit
            && let Process::Running(child, _) = &mut *lock(&self.process)
            && let Ok(None) = child.try_wait()
        {
            thread::sleep(TURN);
        }
    }
}

impl Drop for Conn {
    /// Blocks for as long as ending a process takes.
    fn drop(&mut self) {
        end(&mut lock(&self.process));
    }
}

/// Also for a program that has ended by itself: what it started may still run. With the lock held,
/// so that whoever comes next finds nothing left.
fn end(process: &mut Process) {
    if let Process::Running(mut child, group) = std::mem::replace(process, Process::Over) {
        group.kill(&mut child);
    }
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

const ENDED: &str = "It ended.";

/// Starts the program and reads from it until it ends. Gives the reason.
fn run(l: &Launch, ends: Ends) -> String {
    let failed =
        |e: std::io::Error| format!("It could not be started: {}", filter_stderr(&e.to_string()));
    let over = || matches!(*lock(&ends.process), Process::Over);
    // A relative one could be a program that lies in the folder.
    if !l.program.is_absolute() {
        return "It could not be started: its path is not absolute.".into();
    }
    if let Some(rustup) = rustup_beside(&l.program)
        && !rustup_has_it(&rustup, l, over)
    {
        return "rustup has no rust-analyzer for this folder. To add it, run: rustup component add rust-analyzer".into();
    }
    if over() {
        return ENDED.into();
    }
    let mut server = command(&l.program, l);
    server
        .args(&l.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, group) = match tools::start(&mut server) {
        Ok(started) => started,
        Err(e) => return failed(e),
    };
    let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    let mut process = lock(&ends.process);
    if matches!(*process, Process::Over) {
        // Dropped in the meantime.
        drop(process);
        group.kill(&mut child);
        return ENDED.into();
    }
    *process = Process::Running(child, group);
    drop(process);
    let (Some(stdin), Some(stdout), Some(stderr)) = pipes else {
        return ENDED.into();
    };

    let said = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done) = channel::<()>();
    let tail = said.clone();
    thread::spawn(move || {
        let _done_tx = done_tx;
        keep_tail(stderr, &tail);
    });
    let to_app = ends.to_app.clone();
    thread::spawn(move || write_all(stdin, ends));
    if let Some(why) = read_all(stdout, &to_app) {
        return why;
    }
    // Bounded: what the server started may keep the pipe open.
    let _ = done.recv_timeout(Duration::from_millis(500));
    let said = reason(&lock(&said));
    if said.is_empty() { ENDED.into() } else { said }
}

/// What of the end of stderr may be shown.
fn reason(tail: &[u8]) -> String {
    let cut = tail.len() >= MAX_STDERR;
    // The first word could be the end of a password.
    let from = match tail.iter().position(u8::is_ascii_whitespace) {
        _ if !cut => 0,
        at => at.unwrap_or(tail.len()),
    };
    filter_stderr(&String::from_utf8_lossy(&tail[from..]))
}

/// `program` in the folder, with the environment every server gets.
fn command(program: &Path, l: &Launch) -> Command {
    let mut command = Command::new(program);
    prepare(&mut command, &l.scrub_env);
    command
        .current_dir(&l.root)
        // Else a `.cmd` wrapper runs a `node.exe` that lies in the (untrusted) folder.
        .env("NoDefaultCurrentDirectoryInExePath", "1")
        .env("RUSTUP_AUTO_INSTALL", "0");
    command
}

/// The rustup for which `program` is only a stand-in.
fn rustup_beside(program: &Path) -> Option<PathBuf> {
    let is_it = program.file_stem()?.eq_ignore_ascii_case("rust-analyzer");
    is_it.then(|| program_in(program.parent()?, "rustup"))?
}

/// Whether the toolchain of the folder has a rust-analyzer. The stand-in might install a toolchain
/// that the folder names.
fn rustup_has_it(rustup: &Path, l: &Launch, over: impl Fn() -> bool) -> bool {
    let mut which = command(rustup, l);
    which
        .args(["which", "rust-analyzer"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok((mut child, group)) = tools::start(&mut which) else {
        return false;
    };
    let start = Instant::now();
    while start.elapsed() < RUSTUP_LIMIT && !over() {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => thread::sleep(TURN),
            Err(_) => break,
        }
    }
    group.kill(&mut child);
    false
}

/// Gives the reason if the server broke the rules, `None` if the pipe is closed.
fn read_all(mut read: impl Read, to_app: &ToApp) -> Option<String> {
    let mut frames = Frames::default();
    let mut chunk = vec![0; 64 * 1024];
    let unread = Arc::new(Count::default());
    // Read since the last message.
    let mut bytes = 0;
    loop {
        let n = match read.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        bytes += n;
        match frames.feed(&chunk[..n]) {
            Ok(messages) => {
                for message in messages {
                    // The first of a chunk stands for all of it.
                    let share = Unread::new(&unread, std::mem::take(&mut bytes));
                    if !to_app.send(Incoming::Message(message, share)) {
                        return None;
                    }
                }
                let mut held = lock(&unread.bytes);
                // With the message that comes next, but one alone always may.
                let next = frames.length.unwrap_or(0);
                while *held > 0 && *held + next > MAX_UNREAD_BYTES {
                    let less = unread.less.wait(held);
                    held = less.unwrap_or_else(PoisonError::into_inner);
                }
            }
            Err(why) => return Some(why),
        }
    }
}

/// Ends once the `Conn` is dropped, which closes the server's input. Sees to it, too, that the
/// pipes of a program that has ended close: what it started may hold them open.
// shortcut: not while a write is stuck, as beside a dead server whose child holds its stdin: then
// only the limits in `Client::pump` end it; look from a thread of its own if that ever happens.
fn write_all(mut write: impl Write, ends: Ends) {
    loop {
        let frame = match ends.from_app.recv_timeout(LOOK) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => {
                let process = &mut *lock(&ends.process);
                if let Process::Running(child, _) = process
                    && let Ok(Some(_)) = child.try_wait()
                {
                    end(process);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if write
            .write_all(&frame)
            .and_then(|()| write.flush())
            .is_err()
        {
            // If it has ended, the reader has the better reason, and its `Closed` comes first.
            thread::sleep(Duration::from_secs(1));
            let why = "It does not read any more.".to_owned();
            ends.to_app.send(Incoming::Closed(why));
            return;
        }
        ends.waiting.fetch_sub(frame.len(), Ordering::Relaxed);
    }
}

fn keep_tail(mut read: impl Read, tail: &Mutex<Vec<u8>>) {
    let mut chunk = [0; 4096];
    while let Ok(n @ 1..) = read.read(&mut chunk) {
        let mut tail = lock(tail);
        tail.extend_from_slice(&chunk[..n]);
        let extra = tail.len().saturating_sub(MAX_STDERR);
        tail.drain(..extra);
    }
}

/// Looks only in the absolute folders of `path`, so never in the working directory.
pub fn find_program(name: &str, path: &OsStr) -> Option<PathBuf> {
    // Joined to a folder, a path would lead out of it.
    if Path::new(name).file_name() != Some(name.as_ref()) {
        return None;
    }
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| program_in(&dir, name))
}

fn program_in(dir: &Path, name: &str) -> Option<PathBuf> {
    let ends = [".exe", ".cmd", ".bat"];
    // One that is named in full is taken as it is.
    let full = (name.get(name.len().saturating_sub(4)..))
        .is_some_and(|end| ends.iter().any(|e| end.eq_ignore_ascii_case(e)));
    let ends: &[&str] = if cfg!(windows) && !full { &ends } else { &[""] };
    let mut files = ends.iter().map(|end| dir.join(format!("{name}{end}")));
    files.find(|file| file.is_file())
}

/// What of a server's stderr may be shown: the last line that is not empty, without colours and
/// control characters, the home folder as `~`, at most 200 bytes.
pub fn filter_stderr(text: &str) -> String {
    let escapes = r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b\n]*(?:\x07|\x1b\\)?|.)?";
    let escapes = Regex::new(escapes).expect("a valid pattern");
    let text = escapes.replace_all(text, "");
    let lines = text.split(['\n', '\r']).rev().map(|line| {
        let line = line.replace('\t', " ").replace(char::is_control, "");
        line.trim().to_owned()
    });
    let line = lines.into_iter().find(|line| !line.is_empty());
    short(&without_logins(&line.unwrap_or_default()))
}

/// The folder with either kind of separator, also doubled as in a text in quotes, as a URI spells
/// it, also with the separators encoded, and with a drive as MSYS writes it (`/c/Users`).
fn home_pattern(home: &Path) -> Option<Regex> {
    let home = home.to_str()?.trim_end_matches(['/', '\\']);
    let parts = home.split(['/', '\\']).map(|part| {
        if let Some(drive) = part.strip_suffix(':') {
            return format!("(?:{drive}(?::|%3a)|(?:/|%2f){drive})");
        }
        // Servers differ in which characters they encode.
        let either = |c: char| {
            let c = c.to_string();
            let uri: String = c.bytes().map(|b| format!("%{b:02X}")).collect();
            format!("(?:{}|{uri})", regex::escape(&c))
        };
        part.chars().map(either).collect()
    });
    let parts: Vec<_> = parts.collect();
    let case = if cfg!(windows) { "(?i)" } else { "" };
    let pattern = format!("{case}{}", parts.join(r"(?:[/\\]|%2[Ff]|%5[Cc])+"));
    (parts.len() > 1).then(|| Regex::new(&pattern).ok())?
}

/// The text with `~` for the home folder, but not in the name of another folder beside it.
fn hide(home: &Regex, text: &str) -> String {
    let shown = |found: &Captures| {
        let found = found.get_match();
        match name_ends(&text[found.end()..]) {
            true => "~".to_owned(),
            false => found.as_str().to_owned(),
        }
    };
    home.replace_all(text, shown).into_owned()
}

/// Whether the name of a folder is over where `rest` begins, also in a URI.
// shortcut: a letter of any script goes on with the name, so a home folder with Chinese or the like
// right behind it is not hidden; look at the script if servers write so.
fn name_ends(rest: &str) -> bool {
    let in_name = |c: char| c.is_alphanumeric() || "-_~$+@".contains(c);
    let mut chars = rest.chars();
    match chars.next() {
        // A full stop, or a part of the name.
        Some('.') => !chars.next().is_some_and(in_name),
        Some('%') => {
            let byte = rest.get(1..3).and_then(|b| u8::from_str_radix(b, 16).ok());
            // What is no ASCII is a part of a letter.
            byte.is_none_or(|b| b.is_ascii() && !in_name(b.into()))
        }
        next => !next.is_some_and(in_name),
    }
}

/// A text from a server as one line that is fit to be shown, at most 200 bytes.
pub fn short(text: &str) -> String {
    fit(text, MAX_ERROR, MAX_SEEN).replace('\n', " ")
}

/// The first `max` bytes at most.
fn cut(text: &str, max: usize) -> String {
    text[..text.floor_char_boundary(max)].to_owned()
}

/// The first `seen` bytes of a text without the home folder.
pub fn without_home(text: &str, seen: usize) -> String {
    static HOME: LazyLock<Option<Regex>> =
        LazyLock::new(|| std::env::home_dir().and_then(|home| home_pattern(&home)));
    // It may be as long as a message.
    let mut seen = cut(text, seen);
    let whole = seen.len() == text.len();
    if let Some(home) = &*HOME {
        seen = hide(home, &seen);
    }
    if !whole {
        // The home folder may have been cut in two.
        seen = cut(&seen, seen.len().saturating_sub(MAX_HOME));
    }
    seen
}

/// A text from a server, fit to be shown: without the home folder and empty lines, at most `max`
/// bytes. Looks only at the first `seen` bytes, of which more than `MAX_HOME` must be left to show.
pub fn fit(text: &str, max: usize, seen: usize) -> String {
    let seen = without_home(text, seen);
    let lines = seen.lines().map(|line| {
        let words: Vec<_> = line.split_whitespace().collect();
        words.join(" ")
    });
    let lines: Vec<_> = lines.filter(|line| !line.is_empty()).collect();
    cut(&visible(&cut(&lines.join("\n"), max)), max)
}

/// `fit` for Markdown and code: spaces and empty lines stay. Looks only at the first `max` bytes.
pub fn fit_layout(text: &str, max: usize) -> String {
    let text = without_home(text, max).replace("\r\n", "\n");
    cut(&visible(&text.replace('\r', "\n")), max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn frame(header: &str, body: &str) -> Vec<u8> {
        format!("{header}\r\n\r\n{body}").into_bytes()
    }

    #[test]
    fn frames_split_and_join() {
        let one = frame("Content-Length: 7", r#"{"a":1}"#);
        let mut frames = Frames::default();
        for (i, b) in one.iter().enumerate() {
            let got = frames.feed(&[*b]).unwrap();
            assert_eq!(got.len(), usize::from(i + 1 == one.len()));
        }
        let other = "content-LENGTH:2\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8";
        let two = [one, frame(other, "[]"), b"Content-".to_vec()].concat();
        assert_eq!(frames.feed(&two).unwrap(), [json!({"a": 1}), json!([])]);
        let rest = frames.feed(b"Length: 1\r\n\r\n3").unwrap();
        assert_eq!(rest, [json!(3)]);
    }

    #[test]
    fn bad_frames_are_errors() {
        for bad in [
            frame("Content-Type: x", "{}"),
            frame("Content-Length: x", "{}"),
            frame("Content-Length: -1", "{}"),
            frame("Content-Length: 99999999999", "{}"),
            frame(&format!("Content-Length: {}", MAX_FRAME + 1), "{}"),
            vec![b'x'; 9 * 1024],
            frame(
                &format!("Content-Length: 2\r\nx: {}", "x".repeat(9 * 1024)),
                "{}",
            ),
            frame("Content-Length: 3", "{a}"),
            frame("Content-Length: 1", "\u{1}"),
        ] {
            let start = String::from_utf8_lossy(&bad[..bad.len().min(40)]).into_owned();
            assert!(Frames::default().feed(&bad).is_err(), "{start}");
        }
    }

    #[test]
    fn a_length_counts_bytes() {
        let two = [
            frame("Content-Length: 4", "\"é\""),
            frame("Content-Length: 1", "1"),
        ];
        let got = Frames::default().feed(&two.concat()).unwrap();
        assert_eq!(got, [json!("é"), json!(1)]);
    }

    #[test]
    #[cfg(windows)]
    fn find_program_ignores_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        // The working directory of a test is the crate's: a folder below it can be named from there.
        let here = tempfile::tempdir_in(".").unwrap();
        for d in [dir.path(), here.path()] {
            fs::write(d.join("x.cmd"), "").unwrap();
        }
        let relative = Path::new(".").join(here.path().file_name().unwrap());
        assert!(relative.join("x.cmd").is_file());
        let path = std::env::join_paths([Path::new("."), &relative, dir.path()]).unwrap();
        assert_eq!(find_program("x", &path), Some(dir.path().join("x.cmd")));
        fs::write(dir.path().join("x.exe"), "").unwrap();
        assert_eq!(find_program("x", &path), Some(dir.path().join("x.exe")));
        // Named in full, and not looked for as x.cmd.exe.
        for name in ["x.cmd", "x.exe"] {
            fs::write(dir.path().join(format!("{name}.exe")), "").unwrap();
            assert_eq!(find_program(name, &path), Some(dir.path().join(name)));
        }
        assert_eq!(find_program("y", &path), None);
        assert_eq!(find_program(r"..\x", &path), None);
        assert_eq!(
            find_program("x", std::env::join_paths([relative]).unwrap().as_ref()),
            None
        );
    }

    #[test]
    fn filter_stderr_cases() {
        assert_eq!(filter_stderr("\x1b[31mbad\x1b[0m\n\n"), "bad");
        assert_eq!(
            filter_stderr("first\r\nbad\u{7}\tone\u{202e}\r\n\x1b[0m\n"),
            "bad one<U+202E>"
        );
        assert_eq!(filter_stderr("\x1b]0;title\x07bad"), "bad");
        assert_eq!(filter_stderr(" \n\n"), "");
        assert_eq!(filter_stderr(&"x".repeat(300)).len(), 200);
        let home = std::env::home_dir().unwrap();
        let home = home.to_str().unwrap();
        for shown in [
            home.to_owned(),
            home.replace('\\', "/"),
            home.replace('\\', r"\\"),
        ] {
            let text = filter_stderr(&format!("no file {shown}/a.rs"));
            assert_eq!(text, "no file ~/a.rs");
        }
        // Replaced before the text is cut.
        let text = filter_stderr(&format!("{}{home}", "x".repeat(195)));
        assert_eq!(text, format!("{}~", "x".repeat(195)));
    }

    #[test]
    fn a_shown_text_does_not_name_the_home_folder() {
        assert_eq!(short(" one\r\n\ttwo  three\n"), "one two three");
        assert_eq!(fit(" one\r\n \n\ttwo  three\n", 99, 99), "one\ntwo three");
        let home = std::env::home_dir().unwrap();
        let home = home.to_str().unwrap();
        let slashes = home.replace('\\', "/");
        let mut forms = vec![home.to_owned(), slashes.clone()];
        if let Some((drive, rest)) = slashes.split_once(':') {
            let (small, big) = (drive.to_lowercase(), drive.to_uppercase());
            for drive in [&small, &big] {
                forms.push(format!("{drive}:{rest}"));
                forms.push(format!("{drive}:{}", rest.replace('/', "\\")));
                forms.push(format!("/{drive}{rest}"));
                forms.push(format!("{drive}%3A{rest}"));
                forms.push(format!("{drive}%3a{rest}"));
            }
        }
        for form in forms {
            let text = short(&format!("cannot read {form}/x"));
            assert_eq!(text, "cannot read ~/x", "{form}");
            let text = short(&format!("file:///{form}/x"));
            assert_eq!(
                text.trim_start_matches(['f', 'i', 'l', 'e', ':', '/']),
                "~/x"
            );
            // Replaced before the text is cut.
            assert!(short(&format!("{}{form}", "x".repeat(195))).ends_with("x~"));
        }
        // As a URI spells it.
        let pattern = home_pattern(Path::new("/home/Jörg X")).unwrap();
        for form in [
            "/home/Jörg X",
            "/home/J%C3%B6rg%20X",
            "/home/J%C3%B6rg X",
            "/hom%65/Jörg%20X",
            "%2Fhome%2FJ%C3%B6rg%20X",
            "%2fhome%5CJ%C3%B6rg%20X",
        ] {
            assert_eq!(hide(&pattern, form), "~");
        }
    }

    #[test]
    fn a_cut_leaves_no_part_of_the_home_folder() {
        let home = std::env::home_dir().unwrap();
        let home = home.to_str().unwrap();
        let name = home.rsplit(['/', '\\']).next().unwrap();
        // White space, and other names of the folder, get shorter after the text was cut.
        for (space, end) in [(MAX_STDERR - home.len() + 2, "~\\x"), (MAX_SEEN - 5, "")] {
            let text = short(&format!("{}{home}\\x", " ".repeat(space)));
            assert_eq!(text, end, "{space}");
        }
        for many in [MAX_STDERR, MAX_SEEN] {
            for start in 0..=home.len() {
                let text = format!(
                    "{}{}",
                    " ".repeat(start),
                    format!("{home} ").repeat(many / 4)
                );
                let text = short(&text).replace(name, "THE NAME");
                assert!(
                    !text.contains("THE NAME") && !text.contains("sers"),
                    "{text}"
                );
            }
        }
        // A long text is not all looked at.
        assert_eq!(short(&format!("a{}b", " ".repeat(MAX_SEEN * 2))), "a");
    }

    #[test]
    fn another_home_folder_is_not_taken_for_ours() {
        let pattern = home_pattern(Path::new(r"C:\Users\a")).unwrap();
        for (text, shown) in [
            (r"C:\Users\alice\x", None),
            (r"C:\Users\a.b\x", None),
            (r"C:\Users\a-1", None),
            (r"C:\Users\aé", None),
            ("/c/Users/alice/x", None),
            ("file:///c%3A/Users/alice", None),
            ("file:///c%3A/Users/a%C3%A9", None),
            ("file:///c%3A/Users/a%6Cice", None),
            (r"C:\Users\a\x", Some(r"~\x")),
            (r"C:\Users\a", Some("~")),
            (r"C:\Users\a.", Some("~.")),
            (r#""C:\\Users\\a""#, Some("\"~\"")),
            ("at C:/Users/a in", Some("at ~ in")),
            ("/c/Users/a/x", Some("~/x")),
            ("file:///c%3A/Users/a%2Fx", Some("file:///~%2Fx")),
            (r"c%3A%5CUsers%5Ca%5Cx", Some("~%5Cx")),
            ("%2Fc%3a%2fUsers%2Fa%2Fx", Some("%2F~%2Fx")),
            ("%2Fc%2FUsers%2Fa", Some("~")),
            ("c%3A%5CUsers%5Calice", None),
            (r"C:\Users\alice C:\Users\a", Some(r"C:\Users\alice ~")),
        ] {
            assert_eq!(hide(&pattern, text), shown.unwrap_or(text));
        }
    }

    #[test]
    fn only_the_end_of_stderr_is_kept() {
        let text = format!("{}end", "x".repeat(100_000));
        let tail = Mutex::new(Vec::new());
        keep_tail(text.as_bytes(), &tail);
        let tail = tail.into_inner().unwrap();
        assert!(tail.len() == MAX_STDERR && tail.ends_with(b"end"));
    }

    #[test]
    fn each_message_wakes_the_app() {
        let (woke, wakes) = channel();
        let two = frame("Content-Length: 1", "1").repeat(2);
        let wake = Arc::new(move || woke.send(()).unwrap_or_default());
        let conn = Conn::over(std::io::Cursor::new(two), std::io::sink(), wake);
        for last in [false, false, true] {
            wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            let got = conn.incoming.try_recv().unwrap();
            assert_eq!(matches!(got, Incoming::Closed(_)), last);
        }
    }

    /// Some large messages, how much of them is read, and a word once nobody will read more.
    struct Large(std::io::Cursor<Vec<u8>>, Arc<AtomicUsize>, Sender<()>);

    impl Read for Large {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(into)?;
            self.1.fetch_add(n, Ordering::Relaxed);
            Ok(n)
        }
    }

    impl Drop for Large {
        fn drop(&mut self) {
            let _ = self.2.send(());
        }
    }

    #[test]
    fn the_reader_waits_while_much_is_unread() {
        const MB: usize = 1024 * 1024;
        let body = format!("\"{}\"", "x".repeat(40 * MB));
        let three = frame(&format!("Content-Length: {}", body.len()), &body).repeat(3);
        let all = three.len();
        for pumped in [true, false] {
            let read = Arc::new(AtomicUsize::new(0));
            let (gone, ended) = channel();
            let large = Large(std::io::Cursor::new(three.clone()), read.clone(), gone);
            let conn = Conn::over(large, std::io::sink(), Arc::new(|| ()));
            let limit = Duration::from_secs(60);
            let start = Instant::now();
            while read.load(Ordering::Relaxed) < 40 * MB {
                assert!(start.elapsed() < limit);
                thread::sleep(TURN);
            }
            thread::sleep(Duration::from_millis(500));
            // The second would be too much beside the first.
            assert!(read.load(Ordering::Relaxed) < 41 * MB);
            if pumped {
                for _ in 0..3 {
                    let got = conn.incoming.recv_timeout(limit);
                    assert!(matches!(got, Ok(Incoming::Message(..))));
                }
                assert_eq!(read.load(Ordering::Relaxed), all);
            } else {
                drop(conn);
            }
            ended.recv_timeout(limit).expect("the reader is stuck");
        }
    }

    fn closed(program: PathBuf, root: &Path) -> String {
        let launch = Launch {
            program,
            args: Vec::new(),
            root: root.to_owned(),
            scrub_env: Vec::new(),
        };
        let conn = Conn::start(launch, Arc::new(|| ()));
        match conn.incoming.recv_timeout(Duration::from_secs(20)) {
            Ok(Incoming::Closed(why)) => why,
            _ => panic!("not closed"),
        }
    }

    #[test]
    fn a_program_that_does_not_run_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let why = closed(dir.path().join("none.exe"), dir.path());
        assert!(why.starts_with("It could not be started: "), "{why}");
        assert!(closed("none.exe".into(), dir.path()).contains("not absolute"));
        if cfg!(windows) {
            let program = dir.path().join("a.cmd");
            fs::write(
                &program,
                "@echo first>&2\r\n@echo no toolchain>&2\r\n@exit /b 1\r\n",
            )
            .unwrap();
            assert_eq!(closed(program, dir.path()), "no toolchain");
        }
    }

    #[test]
    #[cfg(windows)]
    fn a_rustup_proxy_without_the_server_is_not_started() {
        for (code, runs) in [(1, false), (0, true)] {
            let (bin, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let rustup = format!("@>asked echo %* %RUSTUP_AUTO_INSTALL%\r\n@exit /b {code}\r\n");
            fs::write(bin.path().join("rustup.cmd"), rustup).unwrap();
            let server = bin.path().join("rust-analyzer.cmd");
            fs::write(&server, "@echo x>started\r\n").unwrap();
            let why = closed(server, root.path());
            assert_eq!(why.contains("rustup component add"), !runs, "{why}");
            assert_eq!(root.path().join("started").exists(), runs);
            let asked = fs::read_to_string(root.path().join("asked")).unwrap();
            assert_eq!(asked.trim(), "which rust-analyzer 0");
        }
    }

    #[test]
    fn the_reason_holds_no_login() {
        let said = "x\nno way to https://me:se/cret@host/x";
        assert_eq!(filter_stderr(said), "no way to https://host/x");
        // Cut inside it, at the end and at the start.
        let said = format!("{} https://me:secret@host/x", "x".repeat(MAX_ERROR - 14));
        assert!(!filter_stderr(&said).contains("me:"));
        let tail = Mutex::new(Vec::new());
        let long = format!(
            "{}https://me:secret@host/x {}",
            "x".repeat(99),
            "y".repeat(MAX_STDERR - 12)
        );
        keep_tail(long.as_bytes(), &tail);
        let shown = reason(&lock(&tail));
        assert!(shown.starts_with('y'), "{shown}");
        assert_eq!(reason(b"short https://a:b@h"), "short https://h");
    }
}
