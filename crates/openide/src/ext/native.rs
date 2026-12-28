//! The thread that starts the extension host and talks with it, through RSCode's crates. What comes from the
//! host is checked here for its size and goes on as plain values.
//!
//! Nobody here waits for good: if the app does not take what is there, this thread waits in `Ui::say`, then the
//! crate's reader, then the host. `Host::stop` closes the first and has the process ended after its time, which
//! ends each read and write on its pipe.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Child, Command, Stdio};
use std::slice;
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel};
use std::time::{Duration, Instant};

use config::workspace::Workspace;
use exthost::console::format_console_entry;
use exthost::main_thread::{MainThread, Path};
use exthost::main_thread_storage::MainThreadStorage;
use exthost::rpc::{Arg, Reply};
use exthost::scan::ScannedExtension;
use exthost::session::{
    ForwardedRequest, OBSERVED_REQ, Session, SessionPaths, init_data, window_logs_path,
    workspace_data,
};
use exthost::{ExtensionHost, HostOptions, Inbox, OnEnd, Program, Runtime, Waker};
use openide_agent::tools;
use serde_json::{Value, json};

use super::host::{Ends, FromHost, Host, Launch, ToHost};
use super::runtime::VSCODE;
use super::services::{By, Missing, by};
use super::settings_native::UserSettings;
use super::store_native::hold_logs;
use crate::app::Wake;
use crate::lsp::transport::filter_stderr;

/// Of the arguments of one call, and of one answer, as JSON.
const MAX_ARGS: usize = 1024 * 1024;
/// Of the same in memory, where a short text can hold very many values.
const MAX_HELD: usize = 4 * 1024 * 1024;
/// What is shown of the host's stderr, in bytes.
const MAX_STDERR: u64 = 64 * 1024;
/// Characters of an error that the host answers with.
const MAX_ERROR: usize = 2000;
/// Characters of what an extension writes to its console in one call, as in VS Code.
const MAX_CONSOLE: usize = 100_000;
/// What the app gets of that, in bytes: a little more than it shows, so that it sees a login that is cut.
const MAX_TEXT: usize = 16 * 1024;
/// The same of the stack.
const MAX_STACK: usize = 8 * 1024;
/// Of an address, in bytes.
const MAX_URI: usize = 16 * 1024;
/// How long a host takes to end at most: 6 s after Terminate, and then it is killed.
const END: Duration = Duration::from_secs(9);

/// The variables that the host gets, in any case of letters. Everything else may be a secret.
const PASSED: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "COMPUTERNAME",
    "ComSpec",
    "DriverData",
    "HOME",
    "HOMEDRIVE",
    "HOMEPATH",
    "LANG",
    "LOCALAPPDATA",
    "LOGNAME",
    "NO_PROXY",
    "NODE_EXTRA_CA_CERTS",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PSModulePath",
    "PUBLIC",
    "SESSIONNAME",
    "SHELL",
    "SSL_CERT_FILE",
    "SystemDrive",
    "SystemRoot",
    "TEMP",
    "TMP",
    "TZ",
    "USER",
    "USERDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "windir",
];
/// Only without a user and a password in the address.
const PROXIES: &[&str] = &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"];
#[cfg(target_os = "linux")]
const DESKTOP: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY", "DBUS_SESSION_BUS_ADDRESS"];

fn is_passed(name: &OsStr, value: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let is_in = |list: &[&str]| list.iter().any(|one| one.eq_ignore_ascii_case(name));
    #[cfg(target_os = "linux")]
    if is_in(DESKTOP) || name.starts_with("XDG_") || name.starts_with("LC_") {
        return true;
    }
    let plain = |value: &str| !value.contains('@');
    is_in(PASSED) || is_in(PROXIES) && value.to_str().is_some_and(plain)
}

/// Returns at once. A failure comes as `Closed`.
pub fn start(launch: Launch, wake: Wake) -> Host {
    let inbox = Inbox::default();
    let (shutdown, waker) = (inbox.shutdown_handle(), inbox.waker());
    let stop = move |from: Receiver<FromHost>| {
        std::thread::spawn(move || {
            drop(from);
            // It takes a lock.
            shutdown.close();
        });
    };
    let run = move |Ends { sent, say }| {
        let ui = Ui { say, wake };
        let thread = std::thread::Builder::new().name("ext-session".into());
        let work = move || work(launch, &ui, sent, inbox);
        thread.spawn(work).expect("a thread can start")
    };
    Host::new(move || waker.wake(), stop, run)
}

/// The way to the app.
#[derive(Clone)]
struct Ui {
    say: SyncSender<FromHost>,
    wake: Wake,
}

impl Ui {
    /// Waits while the app has not taken what is there. After `Host::stop` it goes nowhere.
    fn say(&self, m: FromHost) {
        if self.say.send(m).is_ok() {
            (self.wake)();
        }
    }
}

fn work(launch: Launch, ui: &Ui, sent: Receiver<ToHost>, inbox: Inbox) {
    let logs = window_logs_path(&launch.data);
    let _logs = logs.parent().and_then(hold_logs);
    let (process, gone) = channel();
    let (stderr, lines) = channel();
    let session = || run(launch, ui, sent, inbox, process, stderr, &lines);
    let why = catch_unwind(AssertUnwindSafe(session));
    let why = why.unwrap_or_else(|_| "of an error in OpenIDE".into());
    // Its last words may say more than we know, and come a moment later.
    let until = Instant::now() + Duration::from_millis(300);
    while let Ok(line) = lines.recv_timeout(until.saturating_duration_since(Instant::now())) {
        ui.say(FromHost::Log(line));
    }
    ui.say(FromHost::Closed(why));
    // So that the end of this thread is the end of the process. Nothing is sent there.
    gone.recv_timeout(END).ok();
}

/// Until the end of the host, or `Host::stop`. Gives the reason.
fn run(
    launch: Launch,
    ui: &Ui,
    sent: Receiver<ToHost>,
    inbox: Inbox,
    process: Sender<()>,
    stderr: Sender<String>,
    lines: &Receiver<String>,
) -> String {
    let shutdown = inbox.shutdown_handle();
    let program = program(&launch, process, stderr, inbox.waker());
    let (mut session, started) = match begin(launch, program, ui, sent, inbox) {
        Ok(begun) => begun,
        Err(e) => return format!("it did not start: {}", reason(&e)),
    };
    ui.say(FromHost::Ready);
    loop {
        if shutdown.is_closed() {
            return "it was stopped".into();
        }
        lines
            .try_iter()
            .for_each(|line| ui.say(FromHost::Log(line)));
        session.flush_main_thread();
        if let Some(Err(e)) = session.take_result(started) {
            ui.say(FromHost::Log(message(&e)));
        }
        let wrong = match session.pump(session.idle_timeout()) {
            Ok(true) => continue,
            Ok(false) => match session.host.fault() {
                Some(fault) => fault.to_owned(),
                None => return "it ended by itself".into(),
            },
            Err(e) => reason(&e),
        };
        return format!("it sent what OpenIDE cannot read: {wrong}");
    }
}

/// One line that may be shown.
fn reason(error: &anyhow::Error) -> String {
    let text: String = format!("{error:#}").chars().take(MAX_ERROR).collect();
    filter_stderr(&text)
}

/// Starts the host and tells it all it needs to begin. Whether it did shows later: an extension that starts with it
/// may wait for the user, and the request given is answered after that.
fn begin(
    launch: Launch,
    program: Program,
    ui: &Ui,
    sent: Receiver<ToHost>,
    inbox: Inbox,
) -> anyhow::Result<(Session, u32)> {
    // As `quality` below, and before the first registry is made.
    config::registry::use_stable_quality();
    let workspace = launch.folder.map(Workspace::folder);
    let paths = SessionPaths {
        app_root: &launch.runtime.root,
        user_data: &launch.data,
        workspace: workspace.as_ref(),
    };
    let global = launch.data.join("User").join("globalStorage");
    let storage = MainThreadStorage::open(&paths, &global, None)?;
    let extensions = launch.extensions.into_iter().map(|e| ScannedExtension {
        // As the host spells it: `Installed::id` is in small letters.
        id: e.manifest["identifier"]["value"]
            .as_str()
            .unwrap_or(&e.id)
            .into(),
        location: e.folder,
        description: e.manifest,
    });
    let extensions: Vec<_> = extensions.collect();
    let mut init = init_data(&paths, &extensions, VSCODE);
    init.fields["quality"] = json!("stable");
    // Else nobody knows which extension wrote a line of the log.
    init.fields["consoleForward"]["includeStack"] = json!(true);

    // Else Bun fetches a missing package from the network and runs it.
    let preload = format!("--preload={}", launch.runtime.preload().display());
    let extra_args = vec!["--no-install".to_owned(), preload];
    let options = HostOptions {
        program: Some(program),
        runtime: Runtime::Bun,
        entry: &launch.runtime.entry(),
        extra_env: Vec::new(),
        extra_args,
        inbox,
    };
    let mut session = Session::new(ExtensionHost::start(options, &init)?);
    session.storage = Some(storage);
    let (reply, replies) = channel();
    let to_app = ui.clone();
    let mut missing = Missing::default();
    let send = move |call| forward(call, &to_app, &reply, &mut missing);
    session.forward(path, send, replies);
    let (settings, lines) = UserSettings::new(&launch.data, &extensions, &launch.editor);
    lines
        .into_iter()
        .for_each(|line| ui.say(FromHost::Log(line)));
    let shared = settings.shared();
    session.main_thread = Some(Box::new(Link {
        sent,
        ui: ui.clone(),
        waiting: Vec::new(),
        ids: extensions.iter().map(|e| e.id.clone()).collect(),
        settings,
        kept: launch.kept,
    }));
    // The session sends it only if it serves files. Without it the host takes `C:\A` and `c:\a` for two.
    let disk = json!({ "$mid": 1, "scheme": "file", "path": "/dummy" });
    let args = vec![disk, json!(files::disk::CAPABILITIES)];
    session.notify("ExtHostFileSystemInfo", "$acceptProviderInfos", args);
    let data = workspace.as_ref().map(|w| workspace_data(&init, w));
    // Only for what the host is told now. With it the session would take each change of a setting itself, and serve the
    // next one inside of it: a host that sends many would make the stack overflow. `Link::handle` takes them.
    session.configuration = Some(shared);
    let started = session.begin(&extensions, data);
    session.configuration = None;
    Ok((session, started))
}

/// `process` and `stderr` are dropped once the process, and its stderr, are gone.
fn program(launch: &Launch, process: Sender<()>, stderr: Sender<String>, waker: Waker) -> Program {
    let (root, scrub_env) = (launch.runtime.root.clone(), launch.scrub_env.clone());
    let path = launch.runtime.bun();
    let start = move |command: &mut Command| -> io::Result<(Child, OnEnd)> {
        environment(command, &scrub_env);
        // Not the open folder: Bun runs what a `bunfig.toml` there names.
        command.current_dir(root);
        command.stdin(Stdio::null()).stdout(Stdio::null());
        command.stderr(Stdio::piped());
        let (mut child, group) = tools::start(command)?;
        if let Some(from) = child.stderr.take() {
            let thread = std::thread::Builder::new().name("ext-stderr".into());
            thread.spawn(move || read_stderr(from, stderr, &waker))?;
        }
        let end = move |by_itself| {
            // What an extension started, such as a browser, is the user's by now. After a crash or a kill it is not.
            if by_itself {
                group.let_go();
            } else {
                drop(group);
            }
            drop(process);
        };
        Ok((child, Box::new(end)))
    };
    let start = Box::new(start);
    Program { path, start }
}

/// Leaves of our variables only what is `PASSED`, and what the crate has set.
fn environment(command: &mut Command, scrub_env: &[String]) {
    let set = command.get_envs();
    let set = set.filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())));
    let set: Vec<_> = set.collect();
    command.env_clear();
    command.envs(std::env::vars_os().filter(|(name, value)| is_passed(name, value)));
    command.envs(set);
    tools::prepare(command, scrub_env);
}

/// Reads to the end, so that the host never waits in a write.
fn read_stderr(mut from: impl Read, lines: Sender<String>, waker: &Waker) {
    let mut head = BufReader::new(from.by_ref().take(MAX_STDERR));
    let mut line = Vec::new();
    while matches!(head.read_until(b'\n', &mut line), Ok(1..)) {
        let text = String::from_utf8_lossy(&line).trim_end().to_owned();
        lines.send(text).ok();
        waker.wake();
        line.clear();
    }
    drop(lines);
    io::copy(&mut from, &mut io::sink()).ok();
}

// ---- Calls ----

/// Who answers. `None`: the session.
fn path(service: &str, method: &str) -> Option<Path> {
    match by(service, method) {
        Some(By::Session) => None,
        Some(By::Seen) => Some(Path::Observed),
        Some(By::App | By::Nothing) | None => Some(Path::Forwarded),
    }
}

/// Hands a call of the host to the app, or answers it if that would not know it.
fn forward(
    call: ForwardedRequest,
    ui: &Ui,
    reply: &Sender<(u32, Result<Value, Value>)>,
    missing: &mut Missing,
) {
    let ForwardedRequest {
        req,
        proxy: service,
        method,
        mut args,
    } = call;
    if service.is_empty() {
        return ui.say(FromHost::Cancel(req));
    }
    let who = by(service, &method);
    if matches!(who, None | Some(By::Nothing)) {
        // `undefined`, as RSCode does: an error would end code that does not expect one.
        reply.send((req, Ok(Value::Null))).ok();
        let line = who.is_none().then(|| missing.note(service, &method));
        return line
            .flatten()
            .into_iter()
            .for_each(|line| ui.say(FromHost::Log(line)));
    }
    if !fits(&args) {
        let why = format!("{service}.{method} was refused: its arguments are too large");
        if req != OBSERVED_REQ {
            reply.send((req, Err(error(&why)))).ok();
        }
        return ui.say(FromHost::Log(why));
    }
    if service == "MainThreadConsole" {
        // Not on the UI thread: it is JSON in a text.
        args = args.first().map(console).into_iter().collect();
    }
    ui.say(if req == OBSERVED_REQ {
        FromHost::Saw {
            service,
            method,
            args,
        }
    } else {
        FromHost::Call {
            req,
            service,
            method,
            args,
        }
    });
}

/// What an extension wrote to its console, for the app: `severity`, `text` and `stack`.
pub fn console(entry: &Value) -> Value {
    let all = entry["arguments"].as_str().unwrap_or_default();
    let severity = entry["severity"].as_str().filter(|s| s.len() < 10);
    if all.len() > MAX_CONSOLE && all.chars().count() > MAX_CONSOLE {
        let text = "A line of more than 100,000 characters was left out.";
        return json!({ "severity": severity, "text": text, "stack": "" });
    }
    let start = |text: &str, max| text[..text.floor_char_boundary(max)].to_owned();
    let stack = all.rfind("\"__$stack\"").map_or("", |at| &all[at..]);
    let text = start(&format_console_entry(entry), MAX_TEXT);
    json!({ "severity": severity, "text": text, "stack": start(stack, MAX_STACK) })
}

/// Only what an address is made of. `None` if it is none, or too long.
fn plain_uri(uri: &Value) -> Option<Value> {
    let parts = ["scheme", "authority", "path", "query", "fragment"];
    let parts = parts.map(|part| (part, uri[part].as_str().unwrap_or_default()));
    let size: usize = parts.iter().map(|(_, text)| text.len()).sum();
    let all = parts.map(|(part, text)| (part.to_owned(), json!(text)));
    (!parts[0].1.is_empty() && size <= MAX_URI).then(|| Value::Object(all.into_iter().collect()))
}

/// Whether the values are at most `MAX_ARGS` bytes of JSON, and take about `MAX_HELD` at most: see `weight`.
fn fits(values: &[Value]) -> bool {
    if super::weight(values, MAX_HELD) > MAX_HELD {
        return false;
    }
    struct Room(usize);
    impl Write for Room {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let left = self.0.checked_sub(bytes.len());
            self.0 = left.ok_or(io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Room(MAX_ARGS), values).is_ok()
}

/// As VS Code sends an `Error`.
fn error(message: &str) -> Value {
    json!({ "$isError": true, "name": "Error", "message": message, "stack": "" })
}

/// What the app sent, and which of its calls are not answered yet.
struct Link {
    sent: Receiver<ToHost>,
    ui: Ui,
    /// The request, and the app's own number for it.
    waiting: Vec<(u32, u64)>,
    /// Of the extensions that run.
    ids: HashSet<String>,
    settings: UserSettings,
    kept: Sender<String>,
}

impl Link {
    fn update_setting(
        &mut self,
        session: &mut Session,
        method: &str,
        args: &[Arg],
    ) -> Result<Reply, String> {
        let small = |arg: &Arg| match arg {
            Arg::Json(value) => fits(slice::from_ref(value)),
            Arg::Undefined => true,
            _ => false,
        };
        if !args.iter().all(small) {
            return Err("The value of the setting is too large, or not one that JSON has".into());
        }
        // The extension may look at the setting as soon as it has the answer.
        let done = self.settings.update(method, args);
        for said in self.settings.kept.drain(..) {
            self.kept.send(said).ok();
            (self.ui.wake)();
        }
        if let Some(change) = done? {
            tell_settings(session, change);
        }
        Ok(Reply::Empty)
    }
}

fn tell_settings(session: &mut Session, change: Vec<Value>) {
    session.notify(
        "ExtHostConfiguration",
        "$acceptConfigurationChanged",
        change,
    );
}

impl MainThread for Link {
    fn handle(
        &mut self,
        session: &mut Session,
        service: &'static str,
        method: &str,
        args: &[Arg],
    ) -> Option<Result<Reply, Value>> {
        if service == "MainThreadConfiguration"
            && let "$updateConfigurationOption" | "$removeConfigurationOption" = method
        {
            let done = self.update_setting(session, method, args);
            return Some(done.map_err(|why| error(&why)));
        }
        // Nothing of ours is forwarded, so an address is the same outside.
        if (service, method) == ("MainThreadWindow", "$asExternalUri") {
            let uri = args.first().and_then(|arg| match arg {
                Arg::Json(uri) => plain_uri(uri),
                _ => None,
            });
            return Some(uri.map(Reply::Json).ok_or_else(|| error("No address")));
        }
        if service != "MainThreadStorage" {
            return None;
        }
        // It is for keeping settings in step between computers, which we do not.
        if method == "$registerExtensionStorageKeysToSync" {
            return Some(Ok(Reply::Empty));
        }
        // Everything stored stays in memory too: not under any name that the host makes up.
        let known =
            matches!(args.get(1), Some(Arg::Json(Value::String(id))) if self.ids.contains(id));
        (!known).then(|| Err(error("No such extension runs")))
    }

    /// In the order in which the app sent them.
    fn flush(&mut self, session: &mut Session) {
        let mut read = None;
        for m in self.sent.try_iter() {
            // It reads nothing any more, and all that waits can take seconds to write.
            if session.host.terminated() {
                return;
            }
            match m {
                ToHost::Answer { req, result } => {
                    session.reply(req, result.map_err(|why| error(&why)));
                }
                ToHost::Commands { req, list } => {
                    session.reply(req, Ok((*list).clone()));
                }
                ToHost::Call {
                    id,
                    service,
                    method,
                    args,
                } => {
                    let args = args.into_iter().map(Arg::from_value).collect();
                    self.waiting
                        .push((session.send_request(service, method, args), id));
                }
                // Once for all of them: a number that is typed gives many.
                ToHost::ReadSettings(editor) => read = Some(editor),
            }
        }
        if let Some(editor) = read {
            let (change, wrong) = self.settings.read(&editor);
            wrong
                .into_iter()
                .for_each(|line| self.ui.say(FromHost::Log(line)));
            change
                .into_iter()
                .for_each(|change| tell_settings(session, change));
        }
        let ui = &self.ui;
        self.waiting.retain(|(req, id)| {
            let Some(result) = session.take_result(*req) else {
                return true;
            };
            let result = match result {
                Ok(value) if fits(slice::from_ref(&value)) => Ok(value),
                Ok(_) => Err("The answer is too large".into()),
                Err(e) => Err(message(&e)),
            };
            ui.say(FromHost::Reply { id: *id, result });
            false
        });
    }
}

/// Of an error as the host sends it, which may be any value.
fn message(error: &Value) -> String {
    let text = error["message"].as_str().or(error.as_str());
    let text = text.unwrap_or("The extension failed without saying why");
    text.chars().take(MAX_ERROR).collect()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, OnceLock};

    use openide_agent::config::{Config, EditorConfig, Provider};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    use tempfile::TempDir;

    use super::*;
    use crate::ext::runtime::RuntimeDir;
    use crate::testing;

    /// Longer than a host takes that has to be killed.
    const ENDS: Duration = Duration::from_secs(9);

    fn fake() -> PathBuf {
        static BUILT: OnceLock<PathBuf> = OnceLock::new();
        // The copy of this program that `the_host_sees_only_listed_variables` starts is told.
        let build = || match std::env::var_os("OPENIDE_TEST_FAKE") {
            Some(built) => built.into(),
            None => testing::example("fake_exthost"),
        };
        BUILT.get_or_init(build).clone()
    }

    /// Until it gives something, for at most 30 s: the machine may be busy.
    fn wait<T>(what: &str, mut get: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(got) = get() {
                return got;
            }
            assert!(start.elapsed().as_secs() < 30, "{what}: nothing came");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn runs(pid: &Value) -> bool {
        let pid = Pid::from_u32(pid.as_u64().unwrap() as u32);
        let mut system = System::new().unwrap();
        let one = ProcessesToUpdate::Some(&[pid]);
        system.refresh_processes_specifics(one, true, ProcessRefreshKind::nothing());
        system.process(pid).is_some()
    }

    /// `fake_exthost` with a script, run by `start`.
    struct Try {
        dir: TempDir,
        host: Option<Host>,
        came: RefCell<VecDeque<FromHost>>,
    }

    impl Try {
        fn new(script: Value) -> Try {
            Try::again(tempfile::tempdir().unwrap(), script, |_| ())
        }

        /// In a folder that may have been used before.
        fn again(dir: TempDir, mut script: Value, change: impl FnOnce(&mut Launch)) -> Try {
            let root = dir.path().join("exthost");
            let runtime = RuntimeDir { root };
            fs::create_dir_all(runtime.entry().parent().unwrap()).unwrap();
            if !runtime.bun().exists() {
                fs::copy(fake(), runtime.bun()).unwrap();
            }
            let log = dir.path().join("log");
            fs::remove_file(&log).ok();
            script["log"] = json!(log);
            fs::write(runtime.entry(), script.to_string()).unwrap();
            let mut launch = launch(&dir, runtime);
            change(&mut launch);
            let host = Some(start(launch, Arc::new(|| ())));
            let came = RefCell::default();
            Try { dir, host, came }
        }

        fn host(&self) -> &Host {
            self.host.as_ref().unwrap()
        }

        /// The first of what comes that is wanted. The rest is dropped.
        fn until<T>(&self, what: &str, mut want: impl FnMut(FromHost) -> Option<T>) -> T {
            wait(what, || {
                let mut came = self.came.borrow_mut();
                came.extend(self.host().take(200).0);
                std::iter::from_fn(|| came.pop_front()).find_map(&mut want)
            })
        }

        fn ready(&self) {
            self.until("ready", |m| match m {
                FromHost::Closed(why) => panic!("{why}"),
                m => matches!(m, FromHost::Ready).then_some(()),
            });
        }

        fn call(&self) -> (u32, &'static str, String, Vec<Value>) {
            self.until("a call", |m| match m {
                FromHost::Call {
                    req,
                    service,
                    method,
                    args,
                } => Some((req, service, method, args)),
                FromHost::Closed(why) => panic!("{why}"),
                _ => None,
            })
        }

        fn closed(&self) -> String {
            self.until("the end", |m| match m {
                FromHost::Closed(why) => Some(why),
                _ => None,
            })
        }

        /// What the fake wrote in its log under this name, once there is one that is wanted.
        fn logged(&self, what: &str, want: impl Fn(&Value) -> bool) -> Value {
            wait(what, || {
                let all = fs::read_to_string(self.dir.path().join("log")).ok()?;
                // The last line may not be whole.
                let lines = all
                    .lines()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok());
                let mut lines = lines.filter_map(|mut l| l.get_mut(what).map(Value::take));
                lines.find(&want)
            })
        }

        fn request(&self, method: &str) -> Value {
            self.logged("request", |r| r[1] == method)[2].clone()
        }

        fn gone(&self, within: Duration, pids: &[&Value]) {
            let start = Instant::now();
            while pids.iter().any(|pid| runs(pid)) {
                assert!(start.elapsed() < within, "a process is left");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn launch(dir: &TempDir, runtime: RuntimeDir) -> Launch {
        Launch {
            runtime,
            data: dir.path().join("extensions-data"),
            folder: None,
            extensions: testing::install_hello(&dir.path().join("extensions")),
            editor: EditorConfig::default(),
            scrub_env: Vec::new(),
            kept: channel().0,
        }
    }

    fn answer(req: u32, result: Result<Value, String>) -> ToHost {
        ToHost::Answer { req, result }
    }

    fn ping(id: u64) -> ToHost {
        ToHost::Call {
            id,
            service: "ExtHostCommands",
            method: "$executeContributedCommand",
            args: vec![json!("hello.ping")],
        }
    }

    fn reply(t: &Try, wanted: u64) -> Result<Value, String> {
        t.until("a reply", |m| match m {
            FromHost::Reply { id, result } if id == wanted => Some(result),
            FromHost::Closed(why) => panic!("{why}"),
            _ => None,
        })
    }

    #[test]
    fn the_handshake_and_a_call() {
        let t = Try::new(json!({
            "calls": [["MainThreadMessageService", "$showMessage", 1, "hello"],
                ["MainThreadCommands", "$registerCommand", "a.b"]],
            "answers": { "$executeContributedCommand": "pong", "$activateByEvent": { "error": "no such event" } },
        }));
        t.ready();
        let start = t.logged("start", |_| true);
        assert_eq!(start["cwd"], json!(t.dir.path().join("exthost")));
        let args = start["args"].as_array().unwrap();
        assert!(args.contains(&json!("--no-install")), "{args:?}");
        assert!(args.contains(&json!("--no-env-file")), "{args:?}");
        let gaps = t.dir.path().join("exthost").join("bun-gaps.js");
        let preload = json!(format!("--preload={}", gaps.display()));
        // It has to come before the script.
        assert!(args[..args.len() - 2].contains(&preload), "{args:?}");
        let init = t.logged("init", |_| true);
        let about = [
            &init["version"],
            &init["quality"],
            &init["environment"]["appName"],
        ];
        assert_eq!(about, [VSCODE, "stable", "OpenIDE"]);
        assert_eq!(init["consoleForward"]["includeStack"], true);
        assert_eq!(init["extensions"]["allExtensions"][0]["name"], "hello");

        let (first, service, method, args) = t.call();
        let said = (service, method.as_str(), args);
        let wanted = (
            "MainThreadMessageService",
            "$showMessage",
            vec![json!(1), json!("hello")],
        );
        assert_eq!(said, wanted);
        let (second, ..) = t.call();
        // The call goes out before the answers that were queued after it.
        assert!(t.host().send(ping(7)));
        assert!(t.host().send(answer(second, Err("not now".into()))));
        assert!(t.host().send(answer(first, Ok(json!({ "picked": 0 })))));
        assert_eq!(reply(&t, 7), Ok(json!("pong")));
        t.logged("reply", |r| *r == json!([first, { "picked": 0 }]));
        let error = t.logged("error", |r| r[0] == second);
        assert_eq!(error[1]["message"], "not now");
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        let at = |text: &str| log.find(text).unwrap();
        assert!(at("$executeContributedCommand") < at("not now") && at("not now") < at("picked"));

        t.host().send(ToHost::Call {
            id: 8,
            service: "ExtHostExtensionService",
            method: "$activateByEvent",
            args: vec![json!("x"), json!(0)],
        });
        assert_eq!(reply(&t, 8), Err("no such event".into()));
    }

    #[test]
    fn a_missing_program_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("exthost");
        fs::create_dir_all(root.join("out-exthost")).unwrap();
        let host = start(launch(&dir, RuntimeDir { root }), Arc::new(|| ()));
        let came = RefCell::default();
        let host = Some(host);
        let why = Try { dir, host, came }.closed();
        assert!(why.starts_with("it did not start: "), "{why}");
    }

    /// Runs the test again in a process of its own with these variables. True in that process.
    fn again_with(name: &str, set: &[(&str, &str)]) -> bool {
        const CHILD: &str = "OPENIDE_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            return true;
        }
        let mut child = Command::new(std::env::current_exe().unwrap());
        let name = format!("ext::native::tests::{name}");
        child.args([&name, "--exact", "--nocapture"]);
        child.envs(set.iter().copied()).env(CHILD, "1");
        child.env("OPENIDE_TEST_FAKE", fake());
        child.env("TEMP", std::env::temp_dir());
        let out = child.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}{error}");
        assert!(said.contains("1 passed"), "{said}");
        false
    }

    #[test]
    fn the_host_sees_only_listed_variables() {
        let secret = ["OPENAI_API_KEY", "MY_SECRET", "NODE_OPTIONS", "BUN_OPTIONS"];
        for proxy in ["http://p:1", "http://u:s@p:1"] {
            let mut set = secret.map(|name| (name, "x")).to_vec();
            set.push(("HTTPS_PROXY", proxy));
            if !again_with("the_host_sees_only_listed_variables", &set) {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let t = Try::again(dir, json!({}), |l| l.scrub_env = vec!["TEMP".into()]);
            t.ready();
            let env = t.logged("start", |_| true)["env"].take();
            let env = env.as_object().unwrap();
            let has = |name: &str| env.keys().any(|n| n.eq_ignore_ascii_case(name));
            for name in secret.iter().chain(&["TEMP", "OPENIDE_TEST_CHILD"]) {
                assert!(!has(name), "{name}");
            }
            assert!(has("PATH") && has("VSCODE_PID"), "{env:?}");
            assert!(!cfg!(windows) || has("SystemRoot"), "{env:?}");
            let plain = std::env::var("HTTPS_PROXY").unwrap() == "http://p:1";
            assert_eq!(has("HTTPS_PROXY"), plain);
            return;
        }
    }

    #[test]
    fn what_the_host_is_told_holds_no_key() {
        const KEY: &str = "sk-the-value-of-a-key";
        // The second is one that passes if it holds no key.
        let names = ["SOME_PROVIDERS_KEY", "SSL_CERT_FILE"];
        let set = names.map(|name| (name, KEY));
        if !again_with("what_the_host_is_told_holds_no_key", &set) {
            return;
        }
        let mut cfg = Config::default();
        cfg.providers.extend(names.map(|name| Provider {
            name: "p".into(),
            base_url: format!("https://{KEY}@example.com/v1"),
            key_env: Some(name.into()),
            models: vec!["m".into()],
        }));
        cfg.change_editor(|e| e.font_size = 21.5);
        let dir = tempfile::tempdir().unwrap();
        // Where it is for the app.
        cfg.save(&dir.path().join("config.json")).unwrap();
        let t = Try::again(dir, json!({}), |l| {
            l.editor = cfg.editor;
            l.scrub_env = cfg
                .providers
                .iter()
                .filter_map(|p| p.key_env.clone())
                .collect();
        });
        t.ready();
        t.request("$startExtensionHost");
        // Of our settings only those of the editor.
        let told = t.request("$initializeConfiguration")[0].take();
        assert_eq!(told["defaults"]["contents"]["editor"]["fontSize"], 21.5);
        assert!(!told.to_string().contains("example.com"));
        // Its variables with their values, and each message it got.
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        assert!(log.contains("VSCODE_PID") && !log.contains(KEY));
    }

    #[test]
    fn a_frame_over_the_limit_ends_the_host() {
        for len in [16 * 1024 * 1024 + 1, u32::MAX] {
            // A frame of ours that is announced, and never comes.
            let raw = [&[1u8, 0, 0, 0, 9, 0, 0, 0, 0][..], &len.to_be_bytes()].concat();
            let t = Try::new(json!({ "raw": raw }));
            t.ready();
            let why = t.closed();
            assert!(
                why.contains("cannot read") && why.contains(&len.to_string()),
                "{why}"
            );
        }
    }

    #[test]
    fn a_flood_waits_in_the_host() {
        const ALL: u64 = 100_000;
        let t = Try::new(json!({ "flood": [ALL, 1000] }));
        let sent = || {
            let log = fs::read_to_string(t.dir.path().join("log")).unwrap_or_default();
            let lines = log
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok());
            lines.filter_map(|l| l["sent"].as_u64()).next_back()
        };
        // Until it stands still.
        let mut before = None;
        let sent = wait("the flood", || {
            std::thread::sleep(Duration::from_millis(500));
            let now = sent();
            let still = now.is_some() && now == before;
            before = now;
            still.then_some(now).flatten()
        });
        // What the pipe itself holds is not taken: 64 kB.
        assert!(sent <= 600 + 64, "{sent} were taken");
        for i in 0..ALL {
            assert_eq!(t.call().3[0], i);
        }
        // It still listens.
        t.host().send(ping(1));
        assert!(reply(&t, 1).is_ok());
    }

    #[test]
    fn garbage_ends_the_host() {
        let request = |rpc_id: u8, args: &str| {
            let len = (args.len() as u32).to_be_bytes();
            [
                &[1, 0, 0, 0, 1, rpc_id, 2, b'$', b'm'][..],
                &len,
                args.as_bytes(),
            ]
            .concat()
        };
        let deep = format!("[{}{}]", "[".repeat(10_000), "]".repeat(10_000));
        for bad in [
            vec![200, 0, 0, 0, 1],
            request(1, "[{\"a\":"),
            request(1, &deep),
            vec![1],
            vec![],
        ] {
            let t = Try::new(json!({ "messages": [bad] }));
            t.ready();
            let why = t.closed();
            assert!(why.contains("cannot read"), "{why}");
        }
        // Neither is a service: nobody but the log hears of them. Answers that nobody waits for are dropped.
        let no = vec![9, 0, 0, 0, 200, 0, 0, 0, 1, b'1'];
        let t = Try::new(json!({ "messages": [request(0, "[]"), no, request(255, "[7]")] }));
        t.ready();
        t.until("a line", |m| match m {
            FromHost::Log(line) => {
                assert_eq!(line, "Not implemented in OpenIDE: <unknown proxy>.$m");
                Some(())
            }
            _ => None,
        });
        t.logged("reply", |r| *r == json!([1, null]));
        t.host().send(ping(1));
        assert!(reply(&t, 1).is_ok());
    }

    #[test]
    fn an_unknown_call_is_answered_and_counted() {
        let call = json!(["MainThreadClipboard", "$readText"]);
        let quiet = json!(["MainThreadTelemetry", "$publicLog2", "x"]);
        let last = json!(["MainThreadCommands", "$last"]);
        let seen = json!(["MainThreadExtensionService", "$onDidActivateExtension", { "value": "a" }, 1, 2, 3]);
        let mut calls = vec![call; 1000];
        calls.extend([quiet, seen, last]);
        let t = Try::new(json!({ "calls": calls }));
        let (mut lines, mut saw) = (Vec::new(), 0);
        t.until("the last call", |m| {
            match m {
                FromHost::Log(line) => lines.push(line),
                FromHost::Saw { args, .. } => {
                    assert_eq!(args.len(), 4);
                    saw += 1;
                }
                FromHost::Call { method, .. } => {
                    assert_eq!(method, "$last");
                    return Some(());
                }
                _ => {}
            }
            None
        });
        let said = "Not implemented in OpenIDE: MainThreadClipboard.$readText";
        let more = [10, 100, 1000].map(|n| format!("{said} ({n} times)"));
        assert_eq!((&lines[0][..], &lines[1..]), (said, &more[..]));
        assert_eq!(saw, 1);
        // Each got its answer, also the two after them.
        t.logged("reply", |r| *r == json!([1002, null]));
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        assert_eq!(log.matches("{\"reply\":").count(), 1002);
    }

    #[test]
    fn arguments_over_1_mb_are_refused() {
        let long = "x".repeat(MAX_ARGS);
        let t = Try::new(json!({ "calls": [
            ["MainThreadCommands", "$registerCommand", long],
            ["MainThreadCommands", "$registerCommand", "a.b"],
        ], "answers": { "$executeContributedCommand": long } }));
        t.ready();
        let log = t.until("a line", |m| match m {
            FromHost::Log(line) => Some(line),
            FromHost::Call { .. } => panic!("it came through"),
            _ => None,
        });
        assert!(
            log.starts_with("MainThreadCommands.$registerCommand was refused"),
            "{log}"
        );
        assert_eq!(t.call().3, [json!("a.b")]);
        t.logged("error", |e| e[0] == 1);
        // The same for what it answers.
        t.host().send(ping(1));
        assert!(reply(&t, 1).unwrap_err().contains("too large"));
    }

    #[test]
    fn many_small_values_are_refused() {
        // 1 MB on the wire, 90 MB as values.
        let next = json!([["MainThreadCommands", "$registerCommand", "a.b"]]);
        let t = Try::new(json!({ "values": 250_000, "calls": next }));
        t.ready();
        assert_eq!(t.call().3, [json!("a.b")]);
        t.logged("error", |e| e[0] == 200);
        // 16 MB of them would be 1.4 GB.
        let t = Try::new(json!({ "values": 4_000_000 }));
        t.ready();
        let why = t.closed();
        assert!(why.contains("cannot read"), "{why}");
    }

    #[test]
    fn no_process_is_left() {
        let stubborn = json!({ "start_child": true, "ignore_terminate": true });
        let crash = json!({ "start_child": true, "exit_after_ready": true });
        for how in ["stop", "drop", "crash"] {
            let script = if how == "crash" { &crash } else { &stubborn };
            let mut t = Try::new(script.clone());
            t.ready();
            let pid = t.logged("start", |_| true)["pid"].take();
            let child = t.logged("child", |_| true);
            let begin = Instant::now();
            match how {
                "stop" => {
                    let thread = t.host.take().unwrap().stop();
                    assert!(begin.elapsed() < Duration::from_millis(100));
                    thread.join().unwrap();
                    assert!(!runs(&pid), "the thread ended before the process");
                }
                "drop" => drop(t.host.take()),
                _ => assert_eq!(t.closed(), "it ended by itself"),
            }
            t.gone(ENDS.saturating_sub(begin.elapsed()), &[&pid, &child]);
        }
    }

    #[test]
    fn a_clean_end_leaves_what_it_started() {
        let mut t = Try::new(json!({ "start_child": true }));
        t.ready();
        let pid = t.logged("start", |_| true)["pid"].take();
        let child = t.logged("child", |_| true);
        t.host.take().unwrap().stop().join().unwrap();
        assert!(!runs(&pid));
        std::thread::sleep(Duration::from_millis(500));
        let still = runs(&child);
        let id = child.as_u64().unwrap() as u32;
        let mut end = match cfg!(windows) {
            true => Command::new("taskkill"),
            false => Command::new("kill"),
        };
        if cfg!(windows) {
            end.args(["/F", "/PID"]);
        }
        end.arg(id.to_string()).output().unwrap();
        assert!(still, "it was ended");
    }

    #[test]
    fn stop_during_the_start_returns() {
        for started in [false, true] {
            let mut t = Try::new(json!({ "never_connect": true }));
            if started {
                t.logged("start", |_| true);
            }
            let begin = Instant::now();
            let thread = t.host.take().unwrap().stop();
            assert!(begin.elapsed() < Duration::from_millis(100));
            wait("the thread's end", || thread.is_finished().then_some(()));
            assert!(begin.elapsed() < ENDS);
            thread.join().unwrap();
        }
    }

    #[test]
    fn a_host_that_ends_at_once_is_told_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let begin = Instant::now();
        // It is no script, so the fake stops with a message.
        let t = Try::again(dir, json!({ "stderr": "one\ntwo" }), |l| {
            fs::write(l.runtime.entry(), "no script").unwrap();
        });
        let log = t.until("its last words", |m| match m {
            FromHost::Log(line) if line.contains("JSON") => Some(line),
            _ => None,
        });
        assert!(!log.contains('\n'), "{log}");
        let why = t.closed();
        assert!(why.contains("ended as it started"), "{why}");
        assert!(begin.elapsed().as_secs() < 20);
    }

    #[test]
    fn its_errors_are_lines_of_the_log() {
        let long = "y".repeat(100_000);
        let t = Try::new(json!({ "stderr": format!("one\r\ntwo\n{long}\nend\n") }));
        let line = || {
            t.until("a line", |m| match m {
                FromHost::Log(line) => Some(line),
                _ => None,
            })
        };
        assert_eq!((line().as_str(), line().as_str()), ("one", "two"));
        // The rest is read, or it would wait there.
        assert_eq!(line().len(), 64 * 1024 - 9);
        t.request("$startExtensionHost");
    }

    #[test]
    fn the_list_of_commands_is_let_go_once_it_is_sent() {
        let t = Try::new(json!({ "calls": [["MainThreadCommands", "$getCommands"]] }));
        t.ready();
        let (req, ..) = t.call();
        let list = Arc::new(json!(["a.b"]));
        let held = Arc::downgrade(&list);
        assert!(t.host().send(ToHost::Commands { req, list }));
        t.logged("reply", |r| *r == json!([req, ["a.b"]]));
        wait("the end of the list", || {
            (held.strong_count() == 0).then_some(())
        });
    }

    #[test]
    fn a_host_that_reads_nothing_is_ended() {
        let mut t = Try::new(json!({ "deaf": true }));
        t.ready();
        let pid = t.logged("start", |_| true)["pid"].take();
        t.request("$startExtensionHost");
        let big = || ToHost::Call {
            id: 1,
            service: "ExtHostCommands",
            method: "$executeContributedCommand",
            // Slow to write as JSON: what waits when the host is ended must not be written any more.
            args: vec![json!("\u{1}".repeat(100_000))],
        };
        let mut sent = 0;
        while t.host().send(big()) {
            sent += 1;
            assert!(sent < 3000, "it takes all");
        }
        let begin = Instant::now();
        let thread = t.host.take().unwrap().stop();
        assert!(begin.elapsed() < Duration::from_millis(100));
        thread.join().unwrap();
        assert!(begin.elapsed() < ENDS && !runs(&pid));
    }

    #[test]
    fn stop_during_a_flood() {
        let mut t = Try::new(json!({ "flood": [100_000, 1000] }));
        let pid = t.logged("start", |_| true)["pid"].take();
        t.logged("sent", |n| *n == 400);
        let begin = Instant::now();
        t.host.take().unwrap().stop().join().unwrap();
        // It reads Terminate, and nobody has to kill it.
        assert!(begin.elapsed().as_secs() < 5 && !runs(&pid));
    }

    #[test]
    fn a_start_does_not_wait_for_an_answer() {
        let t = Try::new(json!({
            "messages": [[6, 0, 0, 0, 9]],
            "silent": ["$startExtensionHost"],
            "calls": [["MainThreadMessageService", "$showMessage"]],
        }));
        t.ready();
        t.until("a cancel", |m| {
            matches!(m, FromHost::Cancel(9)).then_some(())
        });
        let (req, ..) = t.call();
        t.host().send(answer(req, Ok(json!(1))));
        t.logged("reply", |r| *r == json!([req, 1]));
        t.host().send(ping(3));
        assert_eq!(reply(&t, 3), Ok(Value::Null));
    }

    #[test]
    fn a_failed_start_is_in_the_log() {
        let answers = json!({ "$startExtensionHost": { "error": "no extensions" } });
        let t = Try::new(json!({ "answers": answers }));
        t.ready();
        t.until("a line", |m| match m {
            FromHost::Log(line) => (line == "no extensions").then_some(()),
            _ => None,
        });
    }

    #[test]
    fn state_is_kept() {
        let storage = "MainThreadStorage";
        let id = "openide.hello";
        let set = |shared: bool| json!([storage, "$setValue", shared, id, { "shared": shared }]);
        let get = |shared: bool| json!([storage, "$initializeExtensionStorage", shared, id]);
        let mut dir = tempfile::tempdir().unwrap();
        for folder in ["a", "b"] {
            fs::create_dir(dir.path().join(folder)).unwrap();
        }
        let mut run = |folder: &str, calls: Value| {
            let used = std::mem::replace(&mut dir, tempfile::tempdir().unwrap());
            let mut t = Try::again(used, json!({ "calls": calls }), |l| {
                l.folder = Some(l.data.with_file_name(folder));
            });
            t.ready();
            let last = calls.as_array().unwrap().len();
            t.logged("reply", |r| r[0] == last);
            let replies = [1, 2].map(|n| t.logged("reply", |r| r[0] == n)[1].take());
            t.host.take().unwrap().stop().join().unwrap();
            dir = t.dir;
            replies.map(|r| serde_json::from_str::<Value>(r.as_str().unwrap_or("null")).unwrap())
        };
        let (global, own) = (json!({ "shared": true }), json!({ "shared": false }));
        assert_eq!(
            run("a", json!([set(true), set(false)])),
            [Value::Null, Value::Null]
        );
        assert_eq!(
            run("a", json!([get(true), get(false)])),
            [global.clone(), own]
        );
        assert_eq!(
            run("b", json!([get(true), get(false)])),
            [global, Value::Null]
        );
    }

    #[test]
    fn an_address_for_outside_comes_back() {
        let call = |uri: Value| json!(["MainThreadWindow", "$asExternalUri", uri, {}]);
        let uri = json!({ "$mid": 1, "scheme": "http", "authority": "localhost:3", "path": "/a", "query": "b", "external": [1] });
        let long = json!({ "scheme": "http", "path": "x".repeat(100_000) });
        let calls = [
            call(uri),
            call(long),
            call(json!("http://x")),
            call(json!({ "scheme": 1 })),
        ];
        let t = Try::new(json!({ "calls": calls }));
        let want = json!({ "scheme": "http", "authority": "localhost:3", "path": "/a", "query": "b", "fragment": "" });
        let got = t.logged("reply", |r| r[0] == 1);
        assert_eq!(got[1], want);
        for n in 2..=4 {
            t.logged("error", |e| e[0] == n);
        }
    }

    #[test]
    fn a_console_entry_is_cut_before_the_app_gets_it() {
        let entry = |arguments: String| {
            json!([
                "MainThreadConsole", "$logExtensionHostMessage", { "severity": "log", "arguments": arguments }
            ])
        };
        let long = json!(["x".repeat(90_000)]).to_string();
        let too_long = json!(["x".repeat(100_001)]).to_string();
        let t = Try::new(json!({ "calls": [entry(long), entry(too_long)] }));
        let first = t.call().3[0].take();
        assert!(first.to_string().len() < 20_000);
        assert!(first["text"].as_str().unwrap().starts_with("xxx"));
        let second = t.call().3[0].take();
        assert!(
            second["text"]
                .as_str()
                .unwrap()
                .contains("100,000 characters")
        );
    }

    #[test]
    fn nothing_is_stored_under_a_made_up_name() {
        let t = Try::new(json!({ "calls": [
            ["MainThreadStorage", "$setValue", true, "openide.other", "x"],
            ["MainThreadStorage", "$registerExtensionStorageKeysToSync", { "id": "a", "version": "1" }, ["b"]],
        ] }));
        t.logged("error", |e| e[0] == 1);
        t.logged("reply", |r| *r == json!([2, null]));
    }

    const UPDATE: &str = "$updateConfigurationOption";
    const CHANGED: &str = "$acceptConfigurationChanged";

    fn update(target: u32, key: &str, value: Value) -> Value {
        json!(["MainThreadConfiguration", UPDATE, target, key, value])
    }

    fn settings_file(t: &Try) -> PathBuf {
        t.dir.path().join("extensions-data/User/settings.json")
    }

    /// With this as the file, and `fake.port` as a setting of the extension that is there.
    fn with_settings(text: Option<&str>, script: Value) -> Try {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("extensions-data/User");
        fs::create_dir_all(&user).unwrap();
        if let Some(text) = text {
            fs::write(user.join("settings.json"), text).unwrap();
        }
        // The open folder sets one too, which does not count.
        let folder = dir.path().join("open");
        fs::create_dir_all(folder.join(".vscode")).unwrap();
        let theirs = "{\"fake.port\": 666}";
        fs::write(folder.join(".vscode/settings.json"), theirs).unwrap();
        Try::again(dir, script, |l| {
            l.folder = Some(folder);
            l.editor.tab_size = 3;
            let manifest = Arc::make_mut(&mut l.extensions[0].manifest);
            manifest["contributes"]["configuration"] =
                json!({ "properties": { "fake.port": { "type": "number", "default": 5500 } } });
        })
    }

    #[test]
    fn a_death_during_an_update_is_seen() {
        let calls = json!([update(2, "fake.port", json!(1))]);
        let t = with_settings(None, json!({ "exit_on": CHANGED, "calls": calls }));
        t.ready();
        assert_eq!(t.closed(), "it ended by itself");
        // The update had arrived, and its answer was still to come.
        assert_eq!(t.request(CHANGED)[1]["keys"], json!(["fake.port"]));
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        assert!(!log.contains("{\"reply\":"));
        let text = fs::read_to_string(settings_file(&t)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({ "fake.port": 1 })
        );
    }

    #[test]
    fn an_extension_reads_its_defaults() {
        let t = with_settings(Some("{\"editor.wordWrap\": \"on\"}"), json!({}));
        let told = t.request("$initializeConfiguration")[0].take();
        let defaults = &told["defaults"]["contents"];
        assert_eq!(defaults["fake"]["port"], 5500);
        assert_eq!(defaults["editor"]["tabSize"], 3);
        assert_eq!(
            told["userLocal"]["contents"],
            json!({ "editor": { "wordWrap": "on" } })
        );
        // Nothing of the folder.
        assert_eq!(told["workspace"]["contents"], json!({}));
        assert!(!told.to_string().contains("666"));
    }

    #[test]
    fn an_update_is_kept_and_told_first() {
        let calls = json!([
            update(2, "fake.port", json!(5501)),
            update(2, "fake.port", json!("x".repeat(MAX_ARGS))),
            update(2, "fake.port", json!(5502)),
        ]);
        let t = with_settings(None, json!({ "calls": calls }));
        t.logged("reply", |r| *r == json!([1, null]));
        t.logged("reply", |r| *r == json!([3, null]));
        let error = t.logged("error", |r| r[0] == 2);
        assert!(error[1]["message"].as_str().unwrap().contains("too large"));
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        assert!(log.find(CHANGED).unwrap() < log.find("{\"reply\":[1").unwrap());
        assert_eq!(log.matches(CHANGED).count(), 2);
        let changed = t.request(CHANGED);
        assert_eq!(
            changed[0]["userLocal"]["contents"],
            json!({ "fake": { "port": 5501 } })
        );
        assert_eq!(changed[1]["keys"], json!(["fake.port"]));
        let text = fs::read_to_string(settings_file(&t)).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({ "fake.port": 5502 })
        );
    }

    #[test]
    fn a_workspace_update_is_refused() {
        let folder = json!(["MainThreadConfiguration", UPDATE, null, "fake.port", 1]);
        let calls = json!([
            update(5, "fake.port", json!(1)),
            update(6, "fake.port", json!(1)),
            folder
        ]);
        let t = with_settings(None, json!({ "calls": calls }));
        for n in 1..=3 {
            let error = t.logged("error", |r| r[0] == n);
            assert_eq!(
                error[1]["message"],
                "OpenIDE does not keep settings for a workspace yet."
            );
        }
        assert!(!settings_file(&t).exists());
        let theirs = t.dir.path().join("open/.vscode");
        assert_eq!(fs::read_dir(&theirs).unwrap().count(), 1);
        let text = fs::read_to_string(theirs.join("settings.json")).unwrap();
        assert_eq!(text, "{\"fake.port\": 666}");
    }

    #[test]
    fn a_broken_settings_file_counts_as_empty() {
        let broken = "{\"fake.port\": 1,\n\"x\": ";
        let calls = json!([update(2, "fake.port", json!(2))]);
        let t = with_settings(Some(broken), json!({ "calls": calls }));
        let line = t.until("a line", |m| match m {
            FromHost::Log(line) => Some(line),
            _ => None,
        });
        assert!(
            line.contains("settings.json counts as empty: line 2"),
            "{line}"
        );
        let told = t.request("$initializeConfiguration")[0].take();
        assert_eq!(told["userLocal"]["contents"], json!({}));
        t.logged("error", |r| r[0] == 1);
        assert_eq!(fs::read_to_string(settings_file(&t)).unwrap(), broken);
    }

    #[test]
    fn a_change_of_settings_is_told() {
        let t = with_settings(None, json!({}));
        t.ready();
        fs::write(settings_file(&t), "{\"fake.port\": 7}").unwrap();
        let editor = EditorConfig {
            tab_size: 3,
            word_wrap: true,
            ..EditorConfig::default()
        };
        t.host().send(ToHost::ReadSettings(editor));
        let changed = t.request(CHANGED);
        assert_eq!(changed[1]["keys"], json!(["editor.wordWrap", "fake.port"]));
        assert_eq!(changed[0]["userLocal"]["contents"]["fake"]["port"], 7);
        assert_eq!(
            changed[0]["defaults"]["contents"]["editor"]["wordWrap"],
            "on"
        );
        // Nothing changed: nothing is told.
        t.host().send(ToHost::ReadSettings(editor));
        t.host().send(ping(1));
        assert!(reply(&t, 1).is_ok());
        let log = fs::read_to_string(t.dir.path().join("log")).unwrap();
        assert_eq!(log.matches(CHANGED).count(), 1);
    }

    /// VS Code's own code reads what we tell it, and writes through us.
    #[test]
    fn a_real_extension_has_settings() {
        const CODE: &str = r#"const { commands, workspace } = require("vscode");
            const all = () => ["fake.port", "editor.tabSize"].map((key) => workspace.getConfiguration().get(key));
            const run = async () => {
              const seen = [all()], heard = [];
              workspace.onDidChangeConfiguration((e) => heard.push(e.affectsConfiguration("fake.port")));
              const own = workspace.getConfiguration("fake");
              await own.update("port", 5501, true);
              seen.push(all());
              const failed = await own.update("port", 1).then(() => "", (e) => e.message);
              const unknown = await own.update("none", 1, true).then(() => "", (e) => e.message);
              await own.update("port", undefined, true);
              seen.push(all());
              return [seen, heard, failed, unknown];
            };
            exports.activate = () => commands.registerCommand("hello.ping", run);"#;
        let Some(runtime) = testing::exthost() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let mut launch = launch(&dir, runtime);
        launch.folder = Some(dir.path().join("extensions"));
        launch.editor.tab_size = 3;
        fs::write(launch.extensions[0].folder.join("extension.js"), CODE).unwrap();
        let manifest = Arc::make_mut(&mut launch.extensions[0].manifest);
        manifest["contributes"]["configuration"] =
            json!({ "properties": { "fake.port": { "type": "number", "default": 5500 } } });
        let host = Some(start(launch, Arc::new(|| ())));
        let came = RefCell::default();
        let t = Try { dir, host, came };
        t.ready();
        t.host().send(ToHost::Call {
            id: 1,
            service: "ExtHostExtensionService",
            method: "$activateByEvent",
            args: vec![json!("onCommand:hello.ping"), json!(0)],
        });
        let result = t.until("the end of the command", |m| {
            match m {
                FromHost::Closed(why) => panic!("{why}"),
                FromHost::Reply { id: 1, .. } => {
                    t.host().send(ping(2));
                }
                FromHost::Reply { result, .. } => return Some(result.unwrap()),
                FromHost::Call { req, .. } => {
                    t.host().send(answer(req, Ok(Value::Null)));
                }
                _ => {}
            }
            None
        });
        assert_eq!(result[0], json!([[5500, 3], [5501, 3], [5500, 3]]));
        assert_eq!(result[1], json!([true, true]));
        let failed = result[2].as_str().unwrap();
        assert!(
            failed.contains("does not keep settings for a workspace"),
            "{failed}"
        );
        let unknown = result[3].as_str().unwrap();
        assert!(
            unknown.contains("not a registered configuration"),
            "{unknown}"
        );
        assert_eq!(fs::read_to_string(settings_file(&t)).unwrap(), "{\n}");
    }

    #[test]
    fn the_host_knows_the_file_system() {
        let t = Try::new(json!({}));
        let args = t.request("$acceptProviderInfos");
        assert_eq!(args[0]["scheme"], "file");
        // `PathCaseSensitive`
        let sensitive = args[1].as_u64().unwrap() & 1024 != 0;
        assert_eq!(sensitive, cfg!(target_os = "linux"));
    }

    /// With `bun.exe` and VS Code's own JavaScript, if they are there.
    #[test]
    fn real_host_starts() {
        let Some(runtime) = testing::exthost() else {
            return;
        };
        let mut dir = tempfile::tempdir().unwrap();
        for count in 1..=2 {
            let begin = Instant::now();
            let host = start(launch(&dir, runtime.clone()), Arc::new(|| ()));
            let came = RefCell::default();
            let host = Some(host);
            let mut t = Try { dir, host, came };
            t.ready();
            println!("ready after {} ms", begin.elapsed().as_millis());
            t.host().send(ToHost::Call {
                id: 1,
                service: "ExtHostExtensionService",
                method: "$activateByEvent",
                args: vec![json!("onCommand:hello.ping"), json!(0)],
            });
            let (mut asked, mut said) = (false, false);
            let result = t.until("the end of the command", |m| {
                match m {
                    FromHost::Closed(why) => panic!("{why}"),
                    FromHost::Log(line) => println!("log: {line}"),
                    FromHost::Reply { id: 1, result } => {
                        assert_eq!(result, Ok(Value::Null));
                        t.host().send(ping(2));
                    }
                    FromHost::Reply { result, .. } => return Some(result),
                    FromHost::Call {
                        req,
                        service,
                        method,
                        args,
                    } => {
                        println!("{} ms {service}.{method}", begin.elapsed().as_millis());
                        let value = match method.as_str() {
                            "$showMessage" => {
                                assert_eq!(args[1], "hello from extension");
                                asked = true;
                                json!(0) // the first button
                            }
                            "$logExtensionHostMessage" => {
                                said |= args[0].to_string().contains("picked=Yes");
                                Value::Null
                            }
                            // Of an output channel, which has to have a name.
                            "$register" => json!("ext-output-1"),
                            _ => Value::Null,
                        };
                        t.host().send(answer(req, Ok(value)));
                    }
                    _ => {}
                }
                None
            });
            // It counts in what is stored.
            assert_eq!(result, Ok(json!(count)));
            assert!(asked && said);
            let begin = Instant::now();
            t.host.take().unwrap().stop().join().unwrap();
            println!("gone after {} ms", begin.elapsed().as_millis());
            assert!(begin.elapsed().as_secs() < 6, "it had to be killed");
            dir = t.dir;
        }
    }
}
