//! The six things the agent can do. Every file path goes through `Workspace`.

use crate::agent::CANCELLED;
use crate::workspace::{Workspace, is_temp};
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError, TryLockError, mpsc};
use std::time::{Duration, Instant};

pub const MAX_READ_BYTES: u64 = 5 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 30_000;
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
pub const MAX_SEARCH_HITS: usize = 200;
pub(crate) const MAX_RETURN_BYTES: usize = 100_000;
const MAX_HIT_LINE_BYTES: usize = 300;
const STALE: &str = "File changed since the edit was proposed";

/// The OpenAI `tools` array.
pub fn specs() -> Value {
    fn tool(name: &str, description: &str, params: &[&str]) -> Value {
        let properties: serde_json::Map<String, Value> = params
            .iter()
            .map(|p| (p.to_string(), json!({ "type": "string" })))
            .collect();
        json!({ "type": "function", "function": {
            "name": name,
            "description": description,
            "parameters": { "type": "object", "properties": properties, "required": params },
        }})
    }
    json!([
        tool(
            "read_file",
            "Read a text file. Paths are relative to the project root.",
            &["path"]
        ),
        tool(
            "list_dir",
            "List a directory; directories end with '/'. Use '.' for the root.",
            &["path"]
        ),
        tool(
            "search",
            "Find a literal, case-sensitive string in the project's files, skipping gitignored ones.",
            &["query"]
        ),
        tool(
            "edit_file",
            "Replace old_string, which must occur exactly once, with new_string.",
            &["path", "old_string", "new_string"]
        ),
        tool(
            "write_file",
            "Create a file or replace its whole content.",
            &["path", "content"]
        ),
        tool(
            "run_command",
            if cfg!(windows) {
                "Run a one-line cmd.exe command in the project root; join steps with &&. Start project scripts with .\\ (.\\build.bat)."
            } else {
                "Run a sh command in the project root."
            },
            &["command"],
        ),
    ])
}

/// The bytes of a regular, non-binary file no larger than `MAX_READ_BYTES`, unless it is
/// `Workspace::is_link_to_kept`.
fn load(ws: &Workspace, file: &Path, shown: &str) -> Result<Vec<u8>, String> {
    let err = |e: std::io::Error| format!("{shown}: {e}");
    // Checked before opening: opening a pipe or device can block forever.
    if !fs::metadata(file).map_err(err)?.is_file() {
        return Err(format!("{shown}: not a file"));
    }
    let mut bytes = Vec::new();
    let open = fs::File::open(file).map_err(err)?;
    if ws.is_link_to_kept(&open, file) {
        return Err(format!(
            "{shown}: another name of the editor's own settings, which only the user may open"
        ));
    }
    open.take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(err)?;
    if bytes.len() as u64 > MAX_READ_BYTES {
        return Err(format!(
            "{shown}: file is larger than {MAX_READ_BYTES} bytes"
        ));
    }
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("{shown}: binary file"));
    }
    Ok(bytes)
}

/// For editing: lossy decoding here would corrupt the file when it is written back.
fn load_utf8(ws: &Workspace, file: &Path, shown: &str) -> Result<String, String> {
    String::from_utf8(load(ws, file, shown)?).map_err(|_| format!("{shown}: not UTF-8 text"))
}

fn cut(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// Refuses what the app itself puts beside the files it writes, and what is in there.
fn in_project(ws: &Workspace, full: PathBuf, shown: &str) -> Result<PathBuf, String> {
    let inside = full.strip_prefix(ws.root()).unwrap_or(&full);
    match inside.iter().any(is_temp) {
        true => Err(format!("{shown}: not a project file")),
        false => Ok(full),
    }
}

pub fn read_file(ws: &Workspace, path: &str) -> Result<String, String> {
    read(ws, path).map(|(text, _)| text)
}

/// What `read_file` gives, and the real path of the file if that is all of it as it is.
pub(crate) fn read(ws: &Workspace, path: &str) -> Result<(String, Option<PathBuf>), String> {
    let full = in_project(ws, ws.resolve(path)?, path)?;
    let bytes = load(ws, &full, path)?;
    let (text, whole) = match String::from_utf8(bytes) {
        Ok(text) => (text, true),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), false),
    };
    if text.len() <= MAX_RETURN_BYTES {
        return Ok((text, whole.then_some(full)));
    }
    let head = cut(&text, MAX_RETURN_BYTES);
    let part = format!("{head}\n[file cut: {} of {} bytes]", head.len(), text.len());
    Ok((part, None))
}

pub fn list_dir(ws: &Workspace, path: &str) -> Result<String, String> {
    let err = |e: std::io::Error| format!("{path}: {e}");
    let mut names = Vec::new();
    let folder = in_project(ws, ws.resolve(path)?, path)?;
    for entry in fs::read_dir(folder).map_err(err)? {
        let entry = entry.map_err(err)?;
        if is_temp(&entry.file_name()) {
            continue;
        }
        let slash = if entry.file_type().map_err(err)?.is_dir() {
            "/"
        } else {
            ""
        };
        names.push(format!("{}{slash}", entry.file_name().to_string_lossy()));
    }
    names.sort();
    let all = names.join("\n");
    if all.len() <= MAX_OUTPUT_BYTES {
        return Ok(all);
    }
    Ok(format!("{}\n[output cut]", cut(&all, MAX_OUTPUT_BYTES)))
}

fn is_git(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Whether git looks after this folder. If so, git's own rules hold, up to the repository's root. If
/// not, a `.gitignore` still says what not to show, but only from the opened folder down: a walk then
/// needs `require_git(false)` and `parents(false)`, see `walk`.
pub fn in_git_repo(folder: &Path) -> bool {
    // Not `exists`: a link may lead to another computer.
    let has = |a: &Path| a.join(".git").symlink_metadata().is_ok();
    folder.ancestors().any(has)
}

/// What a walk would ask for in `folder` and is a link: it may lead to another computer.
fn linked_rule(folder: &Path) -> Option<PathBuf> {
    let names = [".gitignore", ".ignore", ".git", ".jj"];
    let mut paths = names.into_iter().map(|name| folder.join(name));
    paths.find(|p| p.symlink_metadata().is_ok_and(|m| m.is_symlink()))
}

/// Whether a walk may ask for the rules in `folder`.
pub fn has_plain_rules(folder: &Path) -> bool {
    linked_rule(folder).is_none()
}

/// The link that keeps a walk of `folder` from having any rules. Links in the user's home and above
/// it are the user's own, such as those of a tool for dotfiles, and do not count, unless `folder` is
/// itself above home and the link is in it.
pub fn no_rules_by(folder: &Path) -> Option<PathBuf> {
    // In the form that the open folder has.
    let home = std::env::home_dir().and_then(|h| Workspace::new(&h).ok());
    linked_rule_below(folder, home.as_ref().map(Workspace::root))
}

fn linked_rule_below(folder: &Path, home: Option<&Path>) -> Option<PathBuf> {
    // The opened folder may itself be above home, and is not trusted for that.
    let own = |above: &Path| {
        home.is_some_and(|home| home == above || above != folder && home.starts_with(above))
    };
    let mut folders = folder.ancestors().take_while(|above| !own(above));
    folders.find_map(linked_rule)
}

/// Walks what `shown` lets through, by the rules of git, or without git by those of the folder's own
/// `.gitignore` files. Every walk of the app starts here. A folder whose rules are behind a link is
/// left out; if there is a `no_rules_by`, no rules count at all.
///
/// The builder has room for one filter only: another `filter_entry` lets these folders in again.
pub fn walk(
    folder: &Path,
    git: bool,
    shown: impl Fn(&ignore::DirEntry) -> bool + Send + Sync + 'static,
) -> ignore::WalkBuilder {
    let mut walk = ignore::WalkBuilder::new(folder);
    // Not `parents`: the builder reads those above also without it.
    let rules = no_rules_by(folder).is_none();
    let is_dir = |e: &ignore::DirEntry| e.file_type().is_some_and(|t| t.is_dir());
    walk.hidden(false)
        .require_git(git)
        .parents(git)
        // For `.git/info/exclude` the walk would go where a `.git` file points to, which may be
        // another computer.
        .git_exclude(false)
        .ignore(rules)
        .git_ignore(rules)
        .filter_entry(move |e| {
            e.depth() == 0 || shown(e) && (!is_dir(e) || has_plain_rules(e.path()))
        });
    walk
}

pub fn search(ws: &Workspace, query: &str, cancel: &AtomicBool) -> Result<String, String> {
    if query.is_empty() {
        return Err("query must not be empty".into());
    }
    let git = in_git_repo(ws.root());
    let shown = |e: &ignore::DirEntry| !is_git(e.file_name()) && !is_temp(e.file_name());
    let walk = walk(ws.root(), git, shown)
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    let mut out = String::new();
    let mut hits = 0;
    // Links are not followed, and `is_file` is false for them, so nothing outside is read.
    for entry in walk.flatten() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let rel = entry.path().strip_prefix(ws.root()).unwrap_or(entry.path());
        let rel = rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let Ok(bytes) = load(ws, entry.path(), &rel) else {
            continue;
        };
        for (i, line) in String::from_utf8_lossy(&bytes).lines().enumerate() {
            if !line.contains(query) {
                continue;
            }
            out.push_str(&format!(
                "{rel}:{}: {}\n",
                i + 1,
                cut(line, MAX_HIT_LINE_BYTES)
            ));
            hits += 1;
            if hits == MAX_SEARCH_HITS || out.len() > MAX_OUTPUT_BYTES {
                return Ok(format!(
                    "{}\n[output cut]",
                    cut(&out, MAX_OUTPUT_BYTES).trim_end()
                ));
            }
        }
    }
    if hits == 0 {
        return Ok("no matches".into());
    }
    out.pop();
    Ok(out)
}

/// Full file text before and after.
pub struct Edit {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
}

/// Refuses `.git`: a hook or config written there runs code the user never sees in a diff. And the
/// files of `Workspace::keep_from_agent`.
fn writable(ws: &Workspace, path: &Path) -> Result<PathBuf, String> {
    let full = ws.confine(path)?;
    if full
        .strip_prefix(ws.root())
        .is_ok_and(|p| p.components().any(|c| is_git(c.as_os_str())))
    {
        return Err(format!(
            "{}: writing under .git is not allowed",
            path.display()
        ));
    }
    if ws.is_kept(&full) {
        return Err(format!(
            "{}: these are the editor's own settings, which only the user may change",
            path.display()
        ));
    }
    in_project(ws, full, &path.display().to_string())
}

pub fn plan_edit(ws: &Workspace, path: &str, old: &str, new: &str) -> Result<Edit, String> {
    if old.is_empty() {
        return Err("old_string must not be empty".into());
    }
    let full = writable(ws, Path::new(path))?;
    let before = load_utf8(ws, &full, path)?;
    let (mut old, mut new) = (old.to_string(), new.to_string());
    // Models send LF; files checked out on Windows often have CRLF.
    if !before.contains(&old) && before.contains("\r\n") && !old.contains('\r') {
        old = old.replace('\n', "\r\n");
    }
    // Unless the text to replace is one of the parts that have LF in a file with both.
    if before.contains("\r\n") && !old.replace("\r\n", "").contains('\n') {
        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    match before.matches(&old).count() {
        0 => Err("old_string not found".into()),
        1 => Ok(Edit {
            path: full,
            after: before.replacen(&old, &new, 1),
            before,
        }),
        n => Err(format!("old_string occurs {n} times; include more context")),
    }
}

/// `before` is "" for a new file.
pub fn plan_write(ws: &Workspace, path: &str, content: &str) -> Result<Edit, String> {
    let full = writable(ws, Path::new(path))?;
    let before = if full.exists() {
        load_utf8(ws, &full, path)?
    } else {
        String::new()
    };
    Ok(Edit {
        path: full,
        before,
        after: content.into(),
    })
}

/// Writes a planned edit, creating parent directories. The path is checked again: the user
/// may have taken minutes to approve it.
// shortcut: another program can change the file or swap in a link between the check and the write,
// and a hard link to a file outside is written through; open once and check the handle if the
// folder has to be safe from programs that run on this machine.
pub fn apply(ws: &Workspace, edit: &Edit) -> Result<(), String> {
    let inside = edit.path.strip_prefix(ws.root()).unwrap_or(&edit.path);
    let shown = inside.display().to_string();
    let full = writable(ws, inside)?;
    let unchanged = full == edit.path
        && if full.exists() {
            load_utf8(ws, &full, &shown).is_ok_and(|now| now == edit.before)
        } else {
            edit.before.is_empty()
        };
    if !unchanged {
        return Err(STALE.into());
    }
    let err = |e: std::io::Error| format!("{shown}: {e}");
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).map_err(err)?;
    }
    fs::write(&full, &edit.after).map_err(err)
}

fn shell(cmd: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        // raw_arg: cmd.exe does not understand the backslash quoting that `args` applies.
        c.raw_arg(format!("/S /C \"{cmd}\""));
        // Else a git.bat in the (untrusted) project runs when the user approves `git status`.
        c.env("NoDefaultCurrentDirectoryInExePath", "1");
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    }
}

/// For every program the app starts: no window, a process group for `kill_tree`, and without the
/// variables in `scrub_env`, which hold API keys.
pub fn prepare(command: &mut Command, scrub_env: &[String]) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(command, 0x0800_0000); // CREATE_NO_WINDOW
    #[cfg(not(windows))]
    std::os::unix::process::CommandExt::process_group(command, 0);
    for name in scrub_env.iter().filter(|n| !n.is_empty()) {
        command.env_remove(name);
    }
}

/// cmd.exe cannot use a UNC working directory (a mapped drive canonicalises to one) and
/// silently runs in C:\Windows instead.
fn is_network_root(root: &Path) -> bool {
    root.as_os_str().as_encoded_bytes().starts_with(br"\\")
}

/// A child started after `prepare`, and all that it starts from then on. Dropping it ends them
/// (on Windows), also when the app itself ends, unless `let_go` was called.
///
/// It is a job object. Without one, for example because the system refuses it, only what `kill_tree`
/// finds is ended. A program that asks to leave the job is refused: `sh` would do so each time.
pub struct Group {
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;
    use std::ptr::null;

    unsafe extern "system" {
        fn CreateJobObjectW(security: *const c_void, name: *const u16) -> *mut c_void;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            info: *const Limits,
            len: u32,
        ) -> i32;
        fn TerminateJobObject(job: *mut c_void, code: u32) -> i32;
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`
    #[repr(C)]
    #[derive(Default)]
    struct Limits {
        times: [i64; 2],
        flags: u32,
        working_set: [usize; 2],
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
        io: [u64; 6],
        memory: [usize; 4],
    }

    /// Whether closing the last handle of the job, which is ours, ends what is in it.
    pub fn end_on_close(job: &OwnedHandle, on: bool) -> bool {
        const EXTENDED: i32 = 9;
        const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        let limits = Limits {
            flags: if on { KILL_ON_JOB_CLOSE } else { 0 },
            ..Limits::default()
        };
        let len = size_of::<Limits>() as u32;
        // SAFETY: the handle is open, and `limits` is what this class expects, of that length.
        unsafe { SetInformationJobObject(job.as_raw_handle(), EXTENDED, &limits, len) != 0 }
    }

    pub fn with(child: &Child) -> Option<OwnedHandle> {
        // SAFETY: both may be null.
        let job = unsafe { CreateJobObjectW(null(), null()) };
        if job.is_null() {
            return None;
        }
        // SAFETY: it was just made, and nobody else closes it.
        let job = unsafe { OwnedHandle::from_raw_handle(job) };
        // SAFETY: both handles are open.
        let put = |j: &OwnedHandle| unsafe {
            AssignProcessToJobObject(j.as_raw_handle(), child.as_raw_handle()) != 0
        };
        (end_on_close(&job, true) && put(&job)).then_some(job)
    }

    pub fn end(job: &OwnedHandle) {
        // SAFETY: the handle is open.
        unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
    }
}

impl Group {
    /// Call it right after the start: what the child started before is not in it.
    #[cfg_attr(not(windows), allow(unused_variables))]
    pub fn of(child: &Child) -> Group {
        Group {
            #[cfg(windows)]
            job: job::with(child),
        }
    }

    /// Ends the child and the others, and waits for the child.
    pub fn kill(&self, child: &mut Child) {
        // First, as it finds what was started before `of` only while the child is there.
        kill_tree(child);
        #[cfg(windows)]
        self.job.iter().for_each(job::end);
    }

    /// The child has ended by itself: what it left running goes on.
    pub fn let_go(self) {
        #[cfg(windows)]
        self.job.iter().for_each(|job| {
            job::end_on_close(job, false);
        });
    }
}

/// Held while a program is started. Windows makes a process first and lets it run after that: if this
/// one ends in between, the other stays for good and never runs.
static STARTING: Mutex<()> = Mutex::new(());

/// Starts a program after `prepare`. All programs but those in the terminal start here.
// shortcut: if this process is killed or crashes in the middle of a start, a process that never ran
// can still stay; give CreateProcess the job itself (PROC_THREAD_ATTRIBUTE_JOB_LIST) once Rust has
// `spawn_with_attributes`.
pub fn start(command: &mut Command) -> std::io::Result<(Child, Group)> {
    static AT_EXIT: Once = Once::new();
    AT_EXIT.call_once(|| {
        unsafe extern "C" {
            fn atexit(last: extern "C" fn()) -> i32;
        }
        extern "C" fn last() {
            start_no_more();
        }
        // SAFETY: `last` does not unwind.
        unsafe { atexit(last) };
    });
    let _starting = STARTING.lock().unwrap_or_else(PoisonError::into_inner);
    let child = command.spawn()?;
    let group = Group::of(&child);
    Ok((child, group))
}

/// The last thing before the process ends: waits for a start that is under way, and lets no other
/// begin. Whoever tries waits until the end.
pub fn start_no_more() {
    static DONE: Once = Once::new();
    // A start can hang, for example on a folder in `PATH` that is away. The window is gone already.
    DONE.call_once(|| hold(&STARTING, Duration::from_secs(2)));
}

/// Takes the lock for good, or gives up after `limit`.
fn hold(lock: &'static Mutex<()>, limit: Duration) {
    let start = Instant::now();
    while start.elapsed() < limit {
        match lock.try_lock() {
            Ok(guard) => return std::mem::forget(guard),
            Err(TryLockError::Poisoned(e)) => return std::mem::forget(e.into_inner()),
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Ends a child started after `prepare`, with what runs below it. On Windows it does not find what
/// was started by a program that has ended: `Group` does.
pub fn kill_tree(child: &mut Child) {
    let pid = child.id();
    let mut killer = if cfg!(windows) {
        let mut c = Command::new("taskkill");
        c.args(["/T", "/F", "/PID", &pid.to_string()]);
        c
    } else {
        let mut c = Command::new("kill");
        c.args(["-KILL", "--", &format!("-{pid}")]);
        c
    };
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut killer, 0x0800_0000);
    killer
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok((mut killer, _group)) = start(&mut killer) {
        let _ = killer.wait();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `cmd` in the root. The command itself is NOT confined; the caller asks the user first.
/// `scrub_env` names variables (API keys) the child must not see.
pub fn run_command(
    ws: &Workspace,
    cmd: &str,
    timeout: Duration,
    cancel: &AtomicBool,
    scrub_env: &[String],
) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    let mut cmd = cmd;
    if cfg!(windows) {
        if is_network_root(ws.root()) {
            return Err("commands cannot run in a folder on a network drive".into());
        }
        // cmd /C silently drops everything after the first line.
        cmd = cmd.trim_end_matches(['\r', '\n']);
        if cmd.contains(['\r', '\n']) {
            return Err("send one line; join commands with &&".into());
        }
    }
    let err = |e: std::io::Error| format!("could not run command: {e}");
    let (mut reader, writer) = std::io::pipe().map_err(err)?;
    let mut command = shell(cmd);
    command.current_dir(ws.root()).stdin(Stdio::null());
    command
        .stdout(writer.try_clone().map_err(err)?)
        .stderr(writer);
    prepare(&mut command, scrub_env);
    let (mut child, group) = start(&mut command).map_err(err)?;
    drop(command); // closes our copies of the write end, so the reader can see EOF

    let output = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done) = mpsc::channel::<()>();
    let sink = Arc::clone(&output);
    std::thread::spawn(move || {
        let _done_tx = done_tx;
        let mut chunk = [0; 8192];
        // Keeps draining past the limit so the child never blocks on a full pipe.
        while let Ok(n @ 1..) = reader.read(&mut chunk) {
            let mut out = sink.lock().unwrap_or_else(PoisonError::into_inner);
            let room = (MAX_OUTPUT_BYTES + 1).saturating_sub(out.len());
            out.extend_from_slice(&chunk[..n.min(room)]);
        }
    });

    let start = Instant::now();
    let end = loop {
        if let Some(status) = child.try_wait().map_err(err)? {
            break format!("[exit {}]", status.code().unwrap_or(-1));
        }
        if cancel.load(Ordering::Relaxed) {
            group.kill(&mut child);
            break "[cancelled]".into();
        }
        if start.elapsed() >= timeout {
            group.kill(&mut child);
            break format!("[timed out after {}s]", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    group.let_go();
    // Bounded wait: a background process the command left behind keeps the pipe open.
    let _ = done.recv_timeout(Duration::from_millis(500));

    let bytes = output.lock().unwrap_or_else(PoisonError::into_inner);
    let text = String::from_utf8_lossy(&bytes);
    let mark = if text.len() > MAX_OUTPUT_BYTES {
        "\n[output cut]"
    } else {
        ""
    };
    Ok(format!("{}{mark}\n{end}", cut(&text, MAX_OUTPUT_BYTES)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    fn ws() -> (tempfile::TempDir, Workspace) {
        let d = tempfile::tempdir().unwrap();
        let w = Workspace::new(d.path()).unwrap();
        (d, w)
    }

    fn put(w: &Workspace, path: &str, text: &str) {
        let p = w.root().join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn search(w: &Workspace, query: &str) -> Result<String, String> {
        super::search(w, query, &AtomicBool::new(false))
    }

    fn run(w: &Workspace, cmd: &str) -> String {
        run_command(w, cmd, COMMAND_TIMEOUT, &AtomicBool::new(false), &[]).unwrap()
    }

    const SLEEP: &str = if cfg!(windows) {
        "ping -n 30 127.0.0.1"
    } else {
        "sleep 30"
    };

    #[test]
    fn the_apps_own_temporary_files_are_not_there() {
        let dir = tempfile::tempdir().unwrap();
        let ws = Workspace::new(dir.path()).unwrap();
        let name = format!("{}3", crate::workspace::TEMP);
        let inside = format!("{name}4/b.txt");
        fs::create_dir(ws.root().join(format!("{name}4"))).unwrap();
        for file in ["a.txt", &name, &inside] {
            fs::write(ws.root().join(file), "needle").unwrap();
        }
        assert_eq!(list_dir(&ws, ".").unwrap(), "a.txt");
        let found = search(&ws, "needle").unwrap();
        assert_eq!(found, "a.txt:1: needle");
        for file in [&name, &inside] {
            let not = Err(format!("{file}: not a project file"));
            assert_eq!(read_file(&ws, file), not);
            assert_eq!(plan_write(&ws, file, "x").map(|_| String::new()), not);
            let edit = plan_edit(&ws, file, "needle", "x");
            assert_eq!(edit.map(|_| String::new()), not);
        }
        assert!(list_dir(&ws, &format!("{name}4")).is_err());
        assert!(plan_write(&ws, &name.to_uppercase().replace('3', "9"), "x").is_err());
    }

    #[test]
    fn the_apps_settings_are_the_users_to_change() {
        let (_d, mut w) = ws();
        put(&w, "cfg/config.json", "needle");
        put(&w, "cfg/other.json", "x");
        let own = ["config.json", "config.json.tmp", "keybindings.json"];
        w.keep_from_agent(own.map(|name| w.root().join("cfg").join(name)));
        // The folder is not there at all.
        w.keep_from_agent([w.root().join("later/config.json")]);
        let mut names = vec![
            "cfg/config.json".to_owned(),
            "cfg/config.json.tmp".to_owned(),
            "cfg/keybindings.json".to_owned(),
            // A folder in its place would keep the app from its settings.
            "cfg/keybindings.json/x".to_owned(),
            "later/config.json".to_owned(),
            w.root().join("cfg/config.json").display().to_string(),
        ];
        if cfg!(windows) {
            names.extend(["CFG/Config.JSON", "cfg/KEYBINDINGS.json"].map(str::to_owned));
        }
        if crate::workspace::tests::link_dir(&w.root().join("cfg"), &w.root().join("link")) {
            names.push("link/config.json".into());
            names.push("link/keybindings.json".into());
            // The other way round: the app is told of the link.
            w.keep_from_agent([w.root().join("link/linked.json")]);
            names.push("cfg/linked.json".into());
        }
        #[cfg(windows)]
        if let Some(short) = short_name(&w.root().join("cfg/config.json")) {
            names.push(short);
        }
        for name in &names {
            let refused = |e: Result<Edit, String>| e.err().unwrap().contains("own settings");
            assert!(refused(plan_write(&w, name, "x")), "{name}");
            assert!(refused(plan_edit(&w, name, "needle", "x")), "{name}");
        }
        // Also if it became one while the user was asked.
        let edit = plan_write(&w, "cfg/new.json", "x").unwrap();
        w.keep_from_agent([w.root().join("cfg/new.json")]);
        let refused = apply(&w, &edit).unwrap_err();
        assert!(refused.contains("own settings"));
        // The model need not know where the folder is, which may be in the user's home.
        let root = w.root().display().to_string();
        assert!(refused.contains("new.json") && !refused.contains(&root));
        // Reading is not refused, nor is what lies beside them.
        assert_eq!(read_file(&w, "cfg/config.json").unwrap(), "needle");
        apply(&w, &plan_write(&w, "cfg/other.json", "y").unwrap()).unwrap();
        assert!(plan_write(&w, "cfg/config.json5", "x").is_ok());
    }

    #[test]
    fn another_name_of_the_apps_settings_is_not_the_agents() {
        let (_d, mut w) = ws();
        // Outside the open folder, as they are.
        let home = tempfile::tempdir().unwrap();
        let config = home.path().join("config.json");
        fs::write(&config, "needle").unwrap();
        put(&w, "a.txt", "needle");
        for (from, to) in [(&config, "link.json"), (&w.root().join("a.txt"), "b.txt")] {
            if fs::hard_link(from, w.root().join(to)).is_err() {
                // Two drives.
                println!("no hard links: not tested");
                return;
            }
        }
        let missing = home.path().join("later/keybindings.json");
        // A kept folder is looked at like the files.
        let folder = home.path().join("extensions");
        fs::create_dir(&folder).unwrap();
        w.keep_from_agent([missing, folder, config.clone()]);
        let refused = |e: String| assert!(e.contains("own settings"), "{e}");
        refused(read_file(&w, "link.json").unwrap_err());
        refused(plan_write(&w, "link.json", "x").err().unwrap());
        refused(plan_edit(&w, "link.json", "needle", "x").err().unwrap());
        // Other files with two names are files like any other.
        assert_eq!(read_file(&w, "a.txt").unwrap(), "needle");
        assert!(plan_edit(&w, "b.txt", "needle", "x").is_ok());
        assert_eq!(
            search(&w, "needle").unwrap(),
            "a.txt:1: needle\nb.txt:1: needle"
        );
        // Also if it became one while the user was asked.
        put(&w, "new.txt", "needle");
        let edit = plan_write(&w, "new.txt", "x").unwrap();
        fs::remove_file(w.root().join("new.txt")).unwrap();
        fs::hard_link(&config, w.root().join("new.txt")).unwrap();
        assert!(apply(&w, &edit).is_err());
        assert_eq!(fs::read_to_string(&config).unwrap(), "needle");
        // Without the links the names are free again.
        fs::remove_file(&config).unwrap();
        fs::remove_file(w.root().join("new.txt")).unwrap();
        assert_eq!(read_file(&w, "link.json").unwrap(), "needle");
    }

    /// The 8.3 name of a file, if the drive has one that is another.
    #[cfg(windows)]
    fn short_name(path: &Path) -> Option<String> {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new("cmd");
        cmd.raw_arg(format!(
            "/D /S /C \"for %I in (\"{}\") do @echo %~sI\"",
            path.display()
        ));
        let out = String::from_utf8(cmd.output().ok()?.stdout).ok()?;
        Some(out.trim().to_owned()).filter(|s| s.contains('~'))
    }

    #[test]
    fn specs_name_six_tools() {
        let specs = specs();
        let names: Vec<_> = specs
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "read_file",
                "list_dir",
                "search",
                "edit_file",
                "write_file",
                "run_command"
            ]
        );
    }

    #[test]
    fn list_dir_marks_dirs() {
        let (_d, w) = ws();
        put(&w, "b.txt", "");
        put(&w, "a/x", "");
        assert_eq!(list_dir(&w, ".").unwrap(), "a/\nb.txt");
        assert!(list_dir(&w, "..").is_err());
    }

    #[test]
    fn edit_unique_ok() {
        let (_d, w) = ws();
        put(&w, "f", "one two three");
        let e = plan_edit(&w, "f", "two", "2").unwrap();
        assert_eq!(e.after, "one 2 three");
        assert_eq!(fs::read_to_string(&e.path).unwrap(), "one two three");
        apply(&w, &e).unwrap();
        assert_eq!(fs::read_to_string(&e.path).unwrap(), "one 2 three");
    }

    #[test]
    fn edit_missing_and_ambiguous() {
        let (_d, w) = ws();
        put(&w, "f", "x x");
        assert!(
            plan_edit(&w, "f", "y", "z")
                .err()
                .unwrap()
                .contains("not found")
        );
        assert!(
            plan_edit(&w, "f", "x", "z")
                .err()
                .unwrap()
                .contains("2 times")
        );
        assert!(plan_edit(&w, "f", "", "z").is_err());
    }

    #[test]
    fn edit_matches_lf_text_in_crlf_file() {
        let (_d, w) = ws();
        put(&w, "f", "a\r\nb\r\nc\r\n");
        assert_eq!(
            plan_edit(&w, "f", "a\nb", "a\nB").unwrap().after,
            "a\r\nB\r\nc\r\n"
        );
    }

    #[test]
    fn edit_keeps_crlf_when_only_the_new_text_has_line_ends() {
        let (_d, w) = ws();
        put(&w, "f", "a\r\nb\r\nc\r\n");
        for (old, new) in [("b", "b1\nb2"), ("b\r\n", "b1\nb2\r\n")] {
            assert_eq!(
                plan_edit(&w, "f", old, new).unwrap().after,
                "a\r\nb1\r\nb2\r\nc\r\n"
            );
        }
        // In a file with both, the lines keep the ending they have.
        put(&w, "mixed", "a\r\nb\nc\n");
        assert_eq!(
            plan_edit(&w, "mixed", "b\nc", "B\nC").unwrap().after,
            "a\r\nB\nC\n"
        );
    }

    #[test]
    fn edit_refuses_non_utf8() {
        let (_d, w) = ws();
        fs::write(w.root().join("f"), b"ab\xff").unwrap();
        assert!(plan_edit(&w, "f", "ab", "c").is_err());
        assert!(plan_write(&w, "f", "c").is_err());
        assert!(read_file(&w, "f").unwrap().starts_with("ab"));
    }

    #[test]
    fn write_new_file_creates_dirs() {
        let (_d, w) = ws();
        let e = plan_write(&w, "d/e/f.txt", "hi").unwrap();
        assert_eq!(e.before, "");
        apply(&w, &e).unwrap();
        assert_eq!(
            fs::read_to_string(w.root().join("d/e/f.txt")).unwrap(),
            "hi"
        );
    }

    #[test]
    fn apply_refuses_stale_edit() {
        let (_d, w) = ws();
        put(&w, "f", "one");
        let e = plan_edit(&w, "f", "one", "two").unwrap();
        put(&w, "f", "changed");
        assert_eq!(
            apply(&w, &e).unwrap_err(),
            "File changed since the edit was proposed"
        );
        assert_eq!(fs::read_to_string(&e.path).unwrap(), "changed");

        let e = plan_write(&w, "new", "mine").unwrap();
        put(&w, "new", "theirs");
        assert!(apply(&w, &e).is_err());
        assert_eq!(fs::read_to_string(&e.path).unwrap(), "theirs");

        let e = plan_edit(&w, "f", "changed", "x").unwrap();
        fs::remove_file(&e.path).unwrap();
        assert!(apply(&w, &e).is_err());
        assert!(!e.path.exists());
    }

    #[test]
    fn apply_refuses_path_outside_root() {
        let (_d, w) = ws();
        let other = tempfile::tempdir().unwrap();
        let e = Edit {
            path: other.path().join("x"),
            before: String::new(),
            after: "no".into(),
        };
        assert!(apply(&w, &e).is_err());
        assert!(!e.path.exists());
    }

    #[test]
    fn write_under_dot_git_refused() {
        let (_d, w) = ws();
        put(&w, ".git/config", "a");
        for p in [
            ".git/config",
            ".git/hooks/pre-commit",
            ".GIT/x",
            "sub/.git/x",
            ".git",
        ] {
            assert!(plan_write(&w, p, "b").is_err(), "{p}");
        }
        assert!(plan_edit(&w, ".git/config", "a", "b").is_err());
        let e = Edit {
            path: w.root().join(".git").join("config"),
            before: "a".into(),
            after: "b".into(),
        };
        assert!(apply(&w, &e).is_err());
        assert!(plan_write(&w, ".gitignore", "x").is_ok());
        if crate::workspace::tests::link_dir(&w.root().join(".git"), &w.root().join("g")) {
            assert!(plan_write(&w, "g/config", "b").is_err());
        }
    }

    #[test]
    fn read_refuses_binary() {
        let (_d, w) = ws();
        put(&w, "bin", "a\0b");
        assert!(read_file(&w, "bin").is_err());
    }

    #[test]
    fn read_refuses_too_large_and_cuts_long() {
        let (_d, w) = ws();
        fs::File::create(w.root().join("huge"))
            .unwrap()
            .set_len(MAX_READ_BYTES + 1)
            .unwrap();
        assert!(read_file(&w, "huge").is_err());
        put(&w, "long", &"é".repeat(60_000));
        let out = read_file(&w, "long").unwrap();
        assert!(
            out.ends_with("\n[file cut: 100000 of 120000 bytes]"),
            "{}",
            &out[out.len() - 60..]
        );
        put(&w, "odd", &format!("a{}", "é".repeat(60_000)));
        assert!(
            read_file(&w, "odd")
                .unwrap()
                .contains("[file cut: 99999 of 120001 bytes]")
        );
    }

    #[test]
    fn search_respects_gitignore() {
        let (_d, w) = ws();
        put(&w, ".gitignore", "ignored/\n");
        put(&w, "src/a.txt", "needle\n");
        put(&w, "ignored/b.txt", "needle\n");
        put(&w, ".git/c.txt", "needle\n");
        assert_eq!(search(&w, "needle").unwrap(), "src/a.txt:1: needle");
        put(&w, ".hidden", "other\n");
        assert_eq!(search(&w, "other").unwrap(), ".hidden:1: other");
    }

    #[test]
    fn search_respects_gitignore_without_a_repository() {
        let (_d, w) = ws();
        put(&w, ".gitignore", "ignored/\n");
        put(&w, "src/a.txt", "needle\n");
        put(&w, "ignored/b.txt", "needle\n");
        assert_eq!(search(&w, "needle").unwrap(), "src/a.txt:1: needle");
    }

    #[test]
    fn search_outside_a_repository_ignores_rules_from_above() {
        let (_d, w) = ws();
        put(&w, ".gitignore", "*\n");
        put(&w, "plain/a.txt", "needle\n");
        let plain = Workspace::new(&w.root().join("plain")).unwrap();
        assert_eq!(search(&plain, "needle").unwrap(), "a.txt:1: needle");
    }

    #[test]
    fn search_in_a_repository_ignores_rules_from_above_it() {
        let (_d, w) = ws();
        put(&w, ".gitignore", "*\n");
        put(&w, "repo/.git/HEAD", "");
        put(&w, "repo/a.txt", "needle\n");
        let repo = Workspace::new(&w.root().join("repo")).unwrap();
        assert_eq!(search(&repo, "needle").unwrap(), "a.txt:1: needle");
    }

    #[test]
    fn rules_behind_links_are_not_read() {
        let (_d, w) = ws();
        put(&w, "sub/.gitignore", "b.txt\n");
        for file in ["a.txt", "b.txt", "sub/a.txt", "sub/b.txt", "deep/a.txt"] {
            put(&w, file, "needle\n");
        }
        let hits = |root: &Path| {
            let ws = Workspace::new(root).unwrap();
            let found = search(&ws, "needle").unwrap();
            found
                .lines()
                .map(|l| l.split(':').next().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hits(w.root()),
            ["a.txt", "b.txt", "deep/a.txt", "sub/a.txt"]
        );
        let link = |at: &str| {
            let at = w.root().join(at.split('/').collect::<PathBuf>());
            crate::workspace::tests::link_dir(&w.root().join("deep"), &at)
        };
        for name in [".gitignore", ".ignore", ".git", ".jj"] {
            let at = format!("sub/x/{name}");
            put(&w, "sub/x/a.txt", "needle\n");
            if !link(&at) {
                println!("no links: not tested");
                return;
            }
            assert_eq!(
                hits(w.root()),
                ["a.txt", "b.txt", "deep/a.txt", "sub/a.txt"],
                "{name}"
            );
            fs::remove_dir_all(w.root().join("sub/x")).unwrap();
        }
        // In the folder itself or above it: no rules at all.
        assert!(link(".ignore"));
        assert_eq!(hits(&w.root().join("sub")), ["a.txt", "b.txt"]);
        assert_eq!(
            hits(w.root()),
            ["a.txt", "b.txt", "deep/a.txt", "sub/a.txt", "sub/b.txt"]
        );
    }

    #[test]
    fn links_in_the_users_home_and_above_do_not_count() {
        let (_d, w) = ws();
        let home = w.root().join("home");
        let project = home.join("code").join("project");
        for folder in [&project, &w.root().join("real")] {
            fs::create_dir_all(folder).unwrap();
        }
        let link = |folder: &Path| {
            let at = folder.join(".gitignore");
            crate::workspace::tests::link_dir(&w.root().join("real"), &at).then_some(at)
        };
        let below = |home| linked_rule_below(&project, home);
        let (at_root @ Some(_), Some(at_home)) = (link(w.root()), link(&home)) else {
            println!("no links: not tested");
            return;
        };
        assert_eq!(below(Some(&home)), None);
        // A project that is not in the home folder.
        let other = w.root().join("other");
        assert_eq!(
            linked_rule_below(&project, Some(&other)),
            Some(at_home.clone())
        );
        assert_eq!(below(None), Some(at_home));
        let code = home.join("code");
        assert_eq!(linked_rule_below(&code, Some(&project)), None);
        let between = link(&code);
        assert_eq!(below(Some(&home)), between);
        // The folder opened is above home: it counts, those above it do not.
        assert_eq!(linked_rule_below(w.root(), Some(&home)), at_root);
        let inside = link(&project);
        assert_eq!(below(Some(&home)), inside);
        // The home folder itself, opened.
        assert_eq!(linked_rule_below(&home, Some(&home)), None);
    }

    #[test]
    fn the_last_step_waits_for_a_start_but_not_for_ever() {
        static HUNG: Mutex<()> = Mutex::new(());
        static FREE: Mutex<()> = Mutex::new(());
        let limit = Duration::from_millis(300);
        let start = Instant::now();
        let hung = HUNG.lock();
        std::thread::scope(|s| s.spawn(|| hold(&HUNG, limit)).join().unwrap());
        assert!(start.elapsed() >= limit && start.elapsed() < limit * 5);
        drop(hung);
        assert!(HUNG.try_lock().is_ok());
        hold(&FREE, limit);
        assert!(FREE.try_lock().is_err());
    }

    #[test]
    fn a_git_file_does_not_lead_a_search_to_another_computer() {
        let (_d, w) = ws();
        // Addresses that are kept free for examples.
        put(&w, ".git", "gitdir: //192.0.2.111/x\n");
        put(&w, "sub/.git", "gitdir: //192.0.2.112/x\n");
        put(&w, "sub/a.txt", "needle\n");
        let t = Instant::now();
        assert_eq!(list_dir(&w, "sub").unwrap(), ".git\na.txt");
        assert_eq!(search(&w, "needle").unwrap(), "sub/a.txt:1: needle");
        assert!(t.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn search_stops_when_cancelled() {
        let (_d, w) = ws();
        put(&w, "a", "needle\n");
        let stopped = super::search(&w, "needle", &AtomicBool::new(true));
        assert_eq!(stopped, Err("Cancelled.".into()));
    }

    #[test]
    fn search_is_bounded() {
        let (_d, w) = ws();
        put(&w, "f", &format!("{}\n", "q".repeat(1000)).repeat(500));
        let out = search(&w, "q").unwrap();
        assert!(out.len() <= MAX_OUTPUT_BYTES + 200);
        put(&w, "g", &"z\n".repeat(500));
        assert_eq!(
            search(&w, "z")
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("g:"))
                .count(),
            MAX_SEARCH_HITS
        );
    }

    #[test]
    fn command_output_and_exit() {
        let (_d, w) = ws();
        let out = run(&w, "echo hi");
        assert!(out.contains("hi") && out.contains("[exit 0]"), "{out}");
        let out = run(&w, "echo err 1>&2&& exit 3");
        assert!(out.contains("err") && out.contains("[exit 3]"), "{out}");
    }

    #[test]
    fn command_runs_in_root() {
        let (_d, w) = ws();
        let out = run(&w, if cfg!(windows) { "cd" } else { "pwd" });
        let name = w.root().file_name().unwrap().to_str().unwrap();
        assert!(out.contains(name), "{out}");
    }

    #[test]
    fn command_keeps_quotes() {
        let (_d, w) = ws();
        let out = run(&w, "echo \"a b\"");
        assert!(out.contains("a b") && !out.contains('\\'), "{out}");
    }

    #[cfg(windows)]
    #[test]
    fn command_ignores_planted_program() {
        let (_d, w) = ws();
        put(&w, "whoami.bat", "@echo PLANTED\r\n");
        // Some shells already set the variable, which would hide a missing fix.
        const VAR: &str = "NoDefaultCurrentDirectoryInExePath";
        let base = Command::new("cmd")
            .args(["/C", "whoami"])
            .current_dir(w.root())
            .env_remove(VAR)
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&base.stdout).contains("PLANTED"));
        let set = Some((VAR.as_ref(), Some("1".as_ref())));
        assert_eq!(shell("x").get_envs().find(|(k, _)| *k == VAR), set);
        assert!(!run(&w, "whoami").contains("PLANTED"));
        assert!(run(&w, r".\whoami.bat").contains("PLANTED"));
    }

    #[cfg(windows)]
    #[test]
    fn network_root_detected() {
        for p in [r"\\?\UNC\server\share", r"\\server\share\x"] {
            assert!(is_network_root(Path::new(p)), "{p}");
        }
        assert!(!is_network_root(Path::new(r"C:\project")));
    }

    #[cfg(windows)]
    #[test]
    fn command_refuses_several_lines() {
        let (_d, w) = ws();
        for cmd in ["echo one\necho two", "echo one\r\necho two", "\necho two"] {
            let r = run_command(&w, cmd, COMMAND_TIMEOUT, &AtomicBool::new(false), &[]);
            assert!(r.unwrap_err().contains("&&"), "{cmd:?}");
        }
        assert!(run(&w, "echo one\r\n\n").contains("[exit 0]"));
    }

    #[test]
    fn command_env_is_scrubbed() {
        let (_d, w) = ws();
        // Set by cargo for every test process, so no set_var is needed.
        let cmd = if cfg!(windows) {
            "echo [%CARGO_MANIFEST_DIR%]"
        } else {
            "echo \"[$CARGO_MANIFEST_DIR]\""
        };
        assert!(run(&w, cmd).contains("openide-agent"));
        let scrub = ["CARGO_MANIFEST_DIR".to_string()];
        let out = run_command(&w, cmd, COMMAND_TIMEOUT, &AtomicBool::new(false), &scrub).unwrap();
        assert!(!out.contains("openide-agent"), "{out}");
    }

    #[test]
    fn command_timeout_kills() {
        let (_d, w) = ws();
        let t = Instant::now();
        let out = run_command(
            &w,
            SLEEP,
            Duration::from_secs(1),
            &AtomicBool::new(false),
            &[],
        )
        .unwrap();
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(out.ends_with("[timed out after 1s]"), "{out}");
    }

    /// A command that starts a program in the background, by way of one that ends at once. It
    /// makes the file `alive` after three seconds.
    fn background(w: &Workspace) -> &'static str {
        put(
            w,
            "late.bat",
            "@ping -n 4 127.0.0.1 >nul\r\n@echo x> alive\r\n@exit\r\n",
        );
        if cfg!(windows) {
            r#"cmd /C "start /B .\late.bat""#
        } else {
            "sh -c '(sleep 3; echo x > alive) &'"
        }
    }

    #[test]
    fn a_command_is_ended_with_all_it_started() {
        let (_d, w) = ws();
        let cmd = format!("{} && {SLEEP}", background(&w));
        for (time, stop) in [(1000, false), (60_000, true)] {
            let cancel = AtomicBool::new(false);
            let out = std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(1000));
                    cancel.store(stop, Ordering::Relaxed);
                });
                run_command(&w, &cmd, Duration::from_millis(time), &cancel, &[]).unwrap()
            });
            assert!(!out.contains("[exit"), "{out}");
            std::thread::sleep(Duration::from_secs(4));
            assert!(!w.root().join("alive").exists(), "{out}");
        }
    }

    #[test]
    fn what_a_finished_command_started_goes_on() {
        let (_d, w) = ws();
        assert!(run(&w, background(&w)).contains("[exit 0]"));
        std::thread::sleep(Duration::from_secs(4));
        assert!(w.root().join("alive").exists());
    }

    #[test]
    fn command_cancel_kills() {
        let (_d, w) = ws();
        let cancel = AtomicBool::new(false);
        let t = Instant::now();
        let out = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                cancel.store(true, Ordering::Relaxed);
            });
            run_command(&w, SLEEP, COMMAND_TIMEOUT, &cancel, &[]).unwrap()
        });
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(out.ends_with("[cancelled]"), "{out}");
        assert!(run_command(&w, "echo hi", COMMAND_TIMEOUT, &cancel, &[]).is_err());
    }

    #[test]
    fn command_output_is_cut() {
        let (_d, w) = ws();
        let cmd = if cfg!(windows) {
            "for /L %i in (1,1,20000) do @echo xxxxxxxxxx"
        } else {
            "yes xxxxxxxxxx | head -n 20000"
        };
        let out = run(&w, cmd);
        assert!(out.len() <= MAX_OUTPUT_BYTES + 200, "{}", out.len());
        assert!(out.contains("[output cut]") && out.contains("[exit 0]"));
    }
}
