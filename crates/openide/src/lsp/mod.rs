//! Language servers of the open folder: when one starts, starts again and ends. What it says on the
//! way is in `client.rs`.

#[allow(dead_code)] // Task 18 uses the rest
pub mod client;
#[cfg(test)]
mod fake;
pub mod transport;
#[allow(dead_code)] // Task 18 uses the rest
pub mod uri;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openide_agent::config::{Config, ServerConfig};

use crate::agent_panel::visible;
use crate::app::{Confirm, EDITOR, Ide, Overlay, canonical_file, is_on_network};
use client::{Client, Event, State};
use transport::{Conn, Launch, find_program};

/// How often a server starts again by itself in `RESTART_TIME`.
const RESTARTS: usize = 3;
const RESTART_TIME: Duration = Duration::from_secs(180);

pub struct ServerSpec {
    pub name: &'static str,
    pub command: &'static str,
    pub args: &'static [&'static str],
    /// Extensions, each with what the protocol calls its language.
    pub files: &'static [(&'static str, &'static str)],
}

pub const SERVERS: &[ServerSpec] = &[
    ServerSpec {
        name: "rust-analyzer",
        command: "rust-analyzer",
        args: &[],
        files: &[("rs", "rust")],
    },
    ServerSpec {
        name: "typescript-language-server",
        command: "typescript-language-server",
        args: &["--stdio"],
        files: &[
            ("ts", "typescript"),
            ("mts", "typescript"),
            ("cts", "typescript"),
            ("tsx", "typescriptreact"),
            ("js", "javascript"),
            ("mjs", "javascript"),
            ("cjs", "javascript"),
            ("jsx", "javascriptreact"),
        ],
    },
    ServerSpec {
        name: "pyright-langserver",
        command: "pyright-langserver",
        args: &["--stdio"],
        files: &[("py", "python"), ("pyi", "python")],
    },
    ServerSpec {
        name: "gopls",
        command: "gopls",
        args: &[],
        files: &[("go", "go")],
    },
    ServerSpec {
        name: "clangd",
        command: "clangd",
        args: &[],
        files: &[
            ("c", "c"),
            ("h", "cpp"),
            ("cc", "cpp"),
            ("cpp", "cpp"),
            ("cxx", "cpp"),
            ("hpp", "cpp"),
            ("hh", "cpp"),
        ],
    },
];

#[derive(Default)]
pub struct Lsp {
    /// Of the open folder, one for each name. Take one out with `Ide::stop_servers`.
    pub clients: Vec<Client>,
    /// Where `find_program` looks.
    pub path: OsString,
    /// How each client was started, by its name.
    runs: HashMap<String, Run>,
    /// What was found for a command, until Restart Language Server.
    found: HashMap<String, Option<PathBuf>>,
    /// The folder that the open question is about, and the file that needs a server.
    pub asked: Option<(PathBuf, PathBuf)>,
    /// Folders whose question was closed without an answer.
    dismissed: HashSet<PathBuf>,
    /// Answers that could not be saved. They hold until the app ends.
    unsaved: HashMap<PathBuf, bool>,
    /// What the notice said already: each click on a tab would say it again.
    told: HashSet<String>,
    /// Threads that end a server.
    pub ending: Vec<JoinHandle<()>>,
}

impl Lsp {
    pub fn new() -> Lsp {
        Lsp {
            // A test must not find what this machine has.
            path: match cfg!(test) {
                true => OsString::new(),
                false => std::env::var_os("PATH").unwrap_or_default(),
            },
            ..Lsp::default()
        }
    }
}

struct Run {
    program: PathBuf,
    args: Vec<String>,
    /// The file that it was first needed for.
    file: PathBuf,
    /// Whether it got ready since it was last started.
    ready: bool,
    restarts: Vec<Instant>,
}

/// What the settings, or else `SERVERS`, have for a file.
struct Server {
    name: String,
    command: String,
    args: Vec<String>,
}

fn server_of(cfg: &Config, file: &Path) -> Option<Server> {
    let extension = file.extension()?.to_str()?;
    let is_it = |e: &str| e.eq_ignore_ascii_case(extension);
    let mut own = cfg.language_servers.iter();
    if let Some(own) = own.find(|s| {
        let mut all = s.extensions.iter();
        all.any(|e| is_it(e.trim_start_matches('.')))
    }) {
        return (!own.command.trim().is_empty()).then(|| Server {
            name: own_name(cfg, own),
            command: own.command.trim().to_owned(),
            args: own.args.clone(),
        });
    }
    let mut all = SERVERS.iter();
    let spec = all.find(|s| s.files.iter().any(|(e, _)| is_it(e)))?;
    Some(Server {
        name: spec.name.to_owned(),
        command: spec.command.to_owned(),
        args: spec.args.iter().map(|a| a.to_string()).collect(),
    })
}

/// The program's name. With the language, if another entry runs the same program in another way,
/// such as `node` with another script.
fn own_name(cfg: &Config, own: &ServerConfig) -> String {
    let stem = |s: &ServerConfig| {
        let stem = Path::new(s.command.trim()).file_stem();
        stem.unwrap_or_default().to_string_lossy().into_owned()
    };
    let name = stem(own);
    let other = |s: &ServerConfig| (&s.command, &s.args) != (&own.command, &own.args);
    let mut all = cfg.language_servers.iter();
    match all.any(|s| other(s) && stem(s) == name) {
        true => format!("{name} ({})", own.language),
        false => name,
    }
}

impl Ide {
    /// Starts the server for a file that the user has brought up, or asks whether one may start in
    /// this folder. Never call it for what an agent or a search opened.
    pub fn want_server(&mut self, path: &Path) {
        let Some(folder) = self.folder.clone().filter(|_| self.is_inside(path)) else {
            return;
        };
        let allowed = self.servers_allowed(&folder);
        // Over the network a server does not see each change, and `cmd.exe` cannot work there.
        if allowed == Some(false) || is_on_network(&folder) {
            return;
        }
        let Some(server) = server_of(&self.cfg, path) else {
            return;
        };
        if self.lsp.clients.iter().any(|c| c.name == server.name) {
            return;
        }
        let Some(program) = self.find_server(&server) else {
            return;
        };
        if allowed == Some(true) {
            let run = Run {
                program,
                args: server.args,
                file: path.to_owned(),
                ready: false,
                restarts: Vec::new(),
            };
            self.start_server(server.name, run);
        } else if matches!(self.overlay, Overlay::None) && !self.lsp.dismissed.contains(&folder) {
            self.overlay = Overlay::Confirm(Confirm {
                message: format!(
                    "Start {} for this folder? Language servers may run code from the folder, such as build scripts.",
                    visible(&server.name)
                ),
                buttons: vec![
                    ("Start", "openide.lsp.allow"),
                    ("Not in This Folder", "openide.lsp.deny"),
                ],
                focus: EDITOR,
            });
            self.lsp.asked = Some((folder, path.to_owned()));
        }
    }

    /// `None` if the user was not asked, or did not answer.
    fn servers_allowed(&self, folder: &Path) -> Option<bool> {
        let saved = &self.cfg.language_server_folders;
        let saved = folder.to_str().and_then(|f| saved.get(f));
        saved.or(self.lsp.unsaved.get(folder)).copied()
    }

    fn find_server(&mut self, server: &Server) -> Option<PathBuf> {
        let command = Path::new(&server.command);
        let is_name = command.file_name() == Some(command.as_os_str());
        if !is_name && !command.is_absolute() {
            self.tell_once(format!(
                "The language server {} was not started: its command must be a name on PATH or an absolute path.",
                visible(&server.command)
            ));
            return None;
        }
        let lsp = &mut self.lsp;
        let found = lsp.found.entry(server.command.clone());
        let found = found.or_insert_with(|| match is_name {
            true => find_program(&server.command, &lsp.path),
            false => command.is_file().then(|| command.to_owned()),
        });
        let program = found.clone()?;
        let real = canonical_file(&program).ok()?;
        // Whoever wrote the folder could have put it there: PATH may name a folder in it.
        if self.is_inside(&program) || self.is_inside(&real) {
            self.tell_once(format!(
                "The language server {} was not started: its program is in the open folder.",
                visible(&server.name)
            ));
            return None;
        }
        Some(program)
    }

    fn tell_once(&mut self, said: String) {
        if self.lsp.told.insert(said.clone()) {
            self.add_notice(said);
        }
    }

    /// What the notice says already may be about a file that was not saved.
    fn add_notice(&mut self, said: String) {
        let all = [self.notice.take(), Some(said)].into_iter().flatten();
        self.notice = Some(all.collect::<Vec<_>>().join("\n"));
    }

    fn start_server(&mut self, name: String, run: Run) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let launch = Launch {
            program: run.program.clone(),
            args: run.args.clone(),
            root: root.clone(),
            scrub_env: self.key_envs(),
        };
        let conn = Conn::start(launch, self.wake_handle());
        let client = Client::new(name.clone(), conn, root, Instant::now());
        self.lsp.clients.push(client);
        self.lsp.runs.insert(name, run);
    }

    /// For the question of `want_server`.
    pub fn answer_servers(&mut self, allow: bool) {
        let Some((folder, file)) = self.lsp.asked.take() else {
            return;
        };
        if self.folder.as_ref() == Some(&folder) {
            self.remember_answer(folder, allow);
            self.want_server(&file);
        }
    }

    /// The question was closed: it comes again only after the next start of the app.
    pub fn dismiss_servers(&mut self) {
        if let Some((folder, _)) = self.lsp.asked.take() {
            self.lsp.dismissed.insert(folder);
        }
    }

    fn remember_answer(&mut self, folder: PathBuf, allow: bool) {
        let Some(key) = folder.to_str().map(str::to_owned) else {
            self.lsp.unsaved.insert(folder, allow);
            return;
        };
        let saved = match &self.cfg_error {
            Some(why) => Err(why.clone()),
            // Not `self.cfg`: another window or an editor may have written settings since.
            None => Config::load(&self.cfg_path)
                .and_then(|mut cfg| {
                    cfg.language_server_folders.insert(key.clone(), allow);
                    cfg.save(&self.cfg_path)
                })
                .map_err(|e| format!("Could not save the settings: {e}")),
        };
        match saved {
            Ok(()) => {
                self.cfg.language_server_folders.insert(key, allow);
            }
            Err(why) => {
                self.notice = Some(why);
                self.lsp.unsaved.insert(folder, allow);
            }
        }
    }

    /// Takes in what the servers sent, and starts one that stopped again.
    pub fn pump_lsp(&mut self) -> bool {
        let now = Instant::now();
        let lsp = &mut self.lsp;
        lsp.ending.retain(|t| !t.is_finished());
        let (mut hit, mut more, mut stopped) = (false, false, Vec::new());
        for client in &mut lsp.clients {
            let (events, rest) = client.pump(now);
            more |= rest;
            for event in events {
                match event {
                    Event::Ready => {
                        hit = true;
                        if let Some(run) = lsp.runs.get_mut(&client.name) {
                            run.ready = true;
                        }
                    }
                    Event::Stopped => {
                        hit = true;
                        stopped.push(client.name.clone());
                    }
                    // Task 18 and later take these in.
                    Event::Reply(..) | Event::Notification(..) => {}
                }
            }
        }
        for name in stopped {
            self.server_stopped(name, now);
        }
        if more {
            (self.wake_handle())();
        }
        hit
    }

    fn server_stopped(&mut self, name: String, now: Instant) {
        let Some(mut run) = self.lsp.runs.remove(&name) else {
            return;
        };
        // One that never gets ready takes a third of the time for each start, so it would go on for
        // ever.
        if run.ready {
            run.restarts
                .retain(|t| now.saturating_duration_since(*t) < RESTART_TIME);
        }
        if run.restarts.len() < RESTARTS {
            run.restarts.push(now);
            run.ready = false;
            self.stop_servers(|c| c.name == name);
            return self.start_server(name, run);
        }
        self.lsp.runs.insert(name.clone(), run);
        let client = self.lsp.clients.iter().find(|c| c.name == name);
        if let Some(State::Stopped(why)) = client.map(|c| &c.state) {
            let why = why.trim_end_matches('.');
            self.add_notice(format!(
                "{} stopped: {why}. Run \"Restart Language Server\" to try again.",
                visible(&name)
            ));
        }
    }

    /// Takes these out at once, so that nothing they still say counts. They end on threads.
    pub fn stop_servers(&mut self, which: impl Fn(&Client) -> bool) {
        let lsp = &mut self.lsp;
        for client in lsp.clients.extract_if(.., |c| which(c)) {
            lsp.runs.remove(&client.name);
            lsp.ending.push(client.stop());
        }
    }

    /// The server of the file in front, also one that was not found before, as the settings have it
    /// now. Asks nothing: only the answer to the question allows a folder.
    pub fn restart_server(&mut self) {
        self.lsp.found.clear();
        self.lsp.told.clear();
        let path = self.active_doc().map(|d| d.path.clone());
        let name = |path: &Path| server_of(&self.cfg, path).map(|s| s.name);
        let wanted = path.as_deref().and_then(name);
        // And those that the settings have no longer for the file they were started for.
        let old = |(is, run): &(&String, &Run)| {
            wanted.as_ref() == Some(*is) || name(&run.file).as_ref() != Some(*is)
        };
        let runs = self.lsp.runs.iter().filter(old);
        let old: Vec<_> = runs.map(|(name, _)| name.clone()).collect();
        self.stop_servers(|c| old.contains(&c.name));
        let folder = self.folder.as_deref();
        let allowed = folder.and_then(|f| self.servers_allowed(f));
        if allowed == Some(true)
            && let Some(path) = &path
        {
            self.want_server(path);
        }
        let runs = |name: &String| self.lsp.clients.iter().any(|c| c.name == *name);
        if !wanted.as_ref().is_some_and(runs) {
            let mut said = "No language server is running for this file.".to_owned();
            let folder = self.folder.as_ref();
            let may_ask = folder.is_some_and(|f| {
                allowed.is_none() && !self.lsp.dismissed.contains(f) && !is_on_network(f)
            });
            if may_ask && wanted.is_some() && path.is_some_and(|p| self.is_inside(&p)) {
                said += " Open the file again to start one.";
            }
            self.add_notice(said);
        }
    }

    /// After `language_server_folders` changed: the user may have taken the folder out.
    pub fn check_servers(&mut self) {
        let folder = self.folder.as_deref();
        if folder.and_then(|f| self.servers_allowed(f)) != Some(true) {
            self.stop_servers(|_| true);
        }
    }

    /// Another folder: all that belongs to the one before goes.
    pub fn leave_servers(&mut self) {
        self.stop_servers(|_| true);
        self.lsp.told.clear();
        if self.lsp.asked.take().is_some() {
            self.overlay = Overlay::None;
        }
    }

    /// Of the server for the file in front, for the status bar.
    pub fn server_status(&self) -> Option<String> {
        let path = &self.active_doc()?.path;
        let server = server_of(&self.cfg, path).filter(|_| self.is_inside(path))?;
        let mut clients = self.lsp.clients.iter();
        let state = match clients.find(|c| c.name == server.name).map(|c| &c.state) {
            Some(State::Starting) => " starting",
            Some(State::Ready) => "",
            Some(State::Stopped(_)) => " stopped",
            None if self.folder.as_deref().is_some_and(is_on_network) => " off: network folder",
            None if self.lsp.found.get(&server.command) == Some(&None) => " not found",
            None => return None,
        };
        Some(visible(&server.name) + state)
    }

    /// A server over pipes that follows `script` (see `fake.rs`), as if the folder was allowed and
    /// this one had just been started for it. The log has each message that it got.
    #[cfg(test)]
    pub fn attach_fake(
        &mut self,
        extension: &str,
        script: serde_json::Value,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        let root = self.folder.clone().unwrap();
        let key = root.to_str().unwrap().to_owned();
        self.cfg.language_server_folders.insert(key, true);
        let file = root.join(format!("fake.{extension}"));
        let name = server_of(&self.cfg, &file).unwrap().name;
        let (read, their_write) = std::io::pipe().unwrap();
        let (their_read, write) = std::io::pipe().unwrap();
        let log = std::sync::Arc::<std::sync::Mutex<Vec<String>>>::default();
        let lines = log.clone();
        std::thread::spawn(move || {
            fake::serve(script, their_read, their_write, |line| {
                lines.lock().unwrap().push(line.to_owned());
            })
        });
        let conn = Conn::over(read, write, self.wake_handle());
        let client = Client::new(name.clone(), conn, root, Instant::now());
        self.lsp.clients.push(client);
        let run = Run {
            program: PathBuf::new(),
            args: Vec::new(),
            file,
            ready: false,
            restarts: Vec::new(),
        };
        self.lsp.runs.insert(name, run);
        log
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Effect, name, on_close_request, poll};
    use crate::commands::Commands;
    use crate::lsp::client::tests::fake_lsp;
    use crate::testing::{Fixture, click, poll_for, poll_until, until, window};
    use rune::Tx;
    use serde_json::{Value, json};
    use std::fs;

    const CANCEL: &str = "openide.confirm.cancel";

    /// With programs of these names on the path. They do not run.
    fn installed(files: &[&str], servers: &[&str]) -> Fixture {
        let mut f = Fixture::new(files);
        f.ide.lsp.path = f.dir.path().join("bin").into();
        fs::create_dir(&f.ide.lsp.path).unwrap();
        for server in servers {
            let end = if cfg!(windows) { ".exe" } else { "" };
            let program = Path::new(&f.ide.lsp.path).join(format!("{server}{end}"));
            fs::write(program, "no program").unwrap();
        }
        f
    }

    fn up(f: &mut Fixture, file: &str) {
        let path = f.path(file);
        f.ide.open_for_user(&path);
    }

    fn clients(ide: &Ide) -> Vec<&str> {
        ide.lsp.clients.iter().map(|c| c.name.as_str()).collect()
    }

    fn folder(f: &Fixture) -> String {
        let folder = f.ide.folder.as_ref().unwrap();
        folder.to_str().unwrap().to_owned()
    }

    fn saved(f: &Fixture) -> Config {
        Config::load(&f.ide.cfg_path).unwrap()
    }

    fn allow(f: &mut Fixture) {
        let folder = folder(f);
        f.ide.cfg.language_server_folders.insert(folder, true);
    }

    fn own(f: &mut Fixture, extension: &str, command: &str, args: &[&str]) {
        f.ide.cfg.language_servers.push(ServerConfig {
            language: "x".into(),
            command: command.into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            extensions: vec![extension.into()],
        });
    }

    fn notice(ide: &Ide) -> &str {
        ide.notice.as_deref().unwrap_or_default()
    }

    /// `fake_lsp` as the server for `.rs`, and its log.
    fn fake(f: &mut Fixture, mut script: Value) -> PathBuf {
        let log = f.dir.path().join("log");
        script["log"] = json!(log);
        let file = f.dir.path().join("script.json");
        fs::write(&file, script.to_string()).unwrap();
        let program = fake_lsp();
        own(
            f,
            "rs",
            program.to_str().unwrap(),
            &[file.to_str().unwrap()],
        );
        log
    }

    fn sent(log: &Path, method: &str) -> usize {
        let log = fs::read_to_string(log).unwrap_or_default();
        log.matches(&format!("\"method\":\"{method}\"")).count()
    }

    fn end(ide: &mut Ide) {
        ide.stop_servers(|_| true);
        ide.lsp
            .ending
            .drain(..)
            .for_each(|t| t.join().expect("it ends"));
    }

    #[test]
    fn the_folder_is_asked_about_once() {
        let mut f = installed(
            &["main.rs", "b.rs", "a.py", "a.txt"],
            &["rust-analyzer", "pyright-langserver"],
        );
        up(&mut f, "a.txt");
        assert!(!f.asks());
        up(&mut f, "main.rs");
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question")
        };
        assert_eq!(
            c.message,
            "Start rust-analyzer for this folder? Language servers may run code from the folder, such as build scripts."
        );
        let labels: Vec<_> = c.buttons.iter().map(|b| b.0).collect();
        assert_eq!(labels, ["Start", "Not in This Folder"]);
        assert_eq!(c.focus, EDITOR);
        assert!(f.ide.lsp.clients.is_empty());
        // Escape saves nothing, and is enough until the next start.
        f.ide.overlay = Overlay::None;
        f.run(CANCEL);
        up(&mut f, "b.rs");
        up(&mut f, "a.py");
        assert!(!f.asks() && f.ide.lsp.clients.is_empty());
        assert!(saved(&f).language_server_folders.is_empty());

        let path = std::mem::take(&mut f.ide.lsp.path);
        f.ide = Ide::new(f.ide.cfg_path.clone());
        f.ide.lsp.path = path;
        f.ide.open_start(None);
        // Another window has written something since.
        let mut other = saved(&f);
        other.dark = Some(true);
        other.save(&f.ide.cfg_path).unwrap();
        up(&mut f, "main.rs");
        f.answer("openide.lsp.allow");
        assert_eq!(clients(&f.ide), ["rust-analyzer"]);
        let now = saved(&f);
        assert_eq!(now.language_server_folders, [(folder(&f), true)].into());
        assert_eq!(now.dark, Some(true));
        // It counts for the folder and all servers, one of each.
        up(&mut f, "b.rs");
        up(&mut f, "a.py");
        assert!(!f.asks());
        assert_eq!(clients(&f.ide), ["rust-analyzer", "pyright-langserver"]);
        end(&mut f.ide);
    }

    #[test]
    fn a_question_keeps_the_keyboard() {
        let mut f = installed(&["a.rs", "b.rs", "a.txt"], &["rust-analyzer"]);
        let focus = |f: &mut Fixture| {
            let all = std::mem::take(&mut f.ide.effects);
            all.iter().any(|e| matches!(e, Effect::Focus(_)))
        };
        up(&mut f, "a.txt");
        assert!(focus(&mut f));
        up(&mut f, "a.rs");
        assert!(f.asks() && !focus(&mut f));
        // The same for a tab.
        f.ide.overlay = Overlay::None;
        f.ide.go_to_tab(1);
        assert!(f.asks() && !focus(&mut f));
        // Under another overlay it waits for the next time.
        f.ide.overlay = Overlay::Settings;
        up(&mut f, "b.rs");
        assert!(matches!(f.ide.overlay, Overlay::Settings));
        f.ide.overlay = Overlay::None;
        up(&mut f, "b.rs");
        assert!(f.asks());
        // A start with a file, which would have the keyboard at once.
        for (file, asks) in [("a.rs", true), ("a.txt", false)] {
            let mut ide = Ide::new(f.ide.cfg_path.clone());
            ide.lsp.path = f.ide.lsp.path.clone();
            ide.open_start(Some(&f.path(file)));
            assert_eq!(matches!(ide.overlay, Overlay::Confirm(_)), asks);
            assert_eq!(ide.docs[0].text.focused, !asks);
        }
    }

    /// In the window, whose question gives the keyboard to the editor.
    #[test]
    fn the_answer_gives_the_keyboard_to_the_editor() {
        let mut f = installed(&["a.rs"], &["rust-analyzer"]);
        up(&mut f, "a.rs");
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        assert_ne!(
            crate::testing::place(&mut rt),
            crate::commands::Place::Editor
        );
        click(&mut rt, "confirm/openide.lsp.deny");
        assert_eq!(
            crate::testing::place(&mut rt),
            crate::commands::Place::Editor
        );
        assert!(rt.state.lsp.clients.is_empty());
    }

    #[test]
    fn a_question_that_closing_the_window_replaced_comes_again() {
        let mut f = installed(&["a.rs"], &["rust-analyzer"]);
        up(&mut f, "a.rs");
        f.edit();
        f.run("workbench.action.closeWindow");
        f.answer(CANCEL);
        up(&mut f, "a.rs");
        f.answer("openide.lsp.deny");
        assert!(f.ide.lsp.clients.is_empty());
    }

    #[test]
    fn a_denied_folder_starts_nothing() {
        let mut f = installed(&["a.rs", "b.rs", "a.go"], &["rust-analyzer", "gopls"]);
        up(&mut f, "a.rs");
        f.answer("openide.lsp.deny");
        assert_eq!(
            saved(&f).language_server_folders,
            [(folder(&f), false)].into()
        );
        up(&mut f, "b.rs");
        up(&mut f, "a.go");
        f.run("openide.lsp.restart");
        assert!(!f.asks() && f.ide.lsp.clients.is_empty());
        assert_eq!(
            notice(&f.ide),
            "No language server is running for this file."
        );
        assert_eq!(f.ide.server_status(), None);
        // Nor after the next start.
        let mut again = Ide::new(f.ide.cfg_path.clone());
        again.lsp.path = f.ide.lsp.path.clone();
        again.open_start(Some(&f.path("a.rs")));
        assert!(matches!(again.overlay, Overlay::None) && again.lsp.clients.is_empty());
    }

    #[test]
    fn an_answer_counts_although_the_settings_cannot_be_written() {
        let mut f = installed(&["a.rs", "b.rs"], &["rust-analyzer"]);
        fs::write(&f.ide.cfg_path, "{").unwrap();
        f.ide.load_cfg();
        f.ide.notice = None;
        up(&mut f, "a.rs");
        f.answer("openide.lsp.allow");
        assert_eq!(clients(&f.ide), ["rust-analyzer"]);
        assert!(notice(&f.ide).contains("Could not read"));
        assert_eq!(fs::read_to_string(&f.ide.cfg_path).unwrap(), "{");
        // Once the file is right again, the answer still holds in this run.
        fs::write(&f.ide.cfg_path, "{}").unwrap();
        f.ide.load_cfg();
        up(&mut f, "b.rs");
        assert!(!f.asks() && f.ide.lsp.clients.len() == 1);
        end(&mut f.ide);
    }

    #[test]
    fn a_folder_taken_out_of_the_settings_loses_its_servers() {
        let mut f = Fixture::new(&["a.rs"]);
        f.ide.attach_fake("rs", json!({}));
        let mut cfg = f.ide.cfg.clone();
        cfg.dark = Some(true);
        f.ide.take_cfg(cfg.clone());
        assert_eq!(f.ide.lsp.clients.len(), 1);
        cfg.language_server_folders.clear();
        f.ide.take_cfg(cfg);
        assert!(f.ide.lsp.clients.is_empty());
    }

    /// Another program or window has written the file since this one read it.
    #[test]
    fn an_allowance_taken_away_on_disk_stays_away() {
        for now in [None, Some(false)] {
            let mut f = installed(&["a.rs"], &["rust-analyzer"]);
            let (key, work) = (folder(&f), f.path(""));
            up(&mut f, "a.rs");
            f.answer("openide.lsp.allow");
            assert_eq!(f.ide.lsp.clients.len(), 1);
            let other = f.dir.path().join("other");
            fs::create_dir(&other).unwrap();

            let mut disk = saved(&f);
            disk.language_server_folders.remove(&key);
            disk.language_server_folders
                .extend(now.map(|n| (key.clone(), n)));
            disk.save(&f.ide.cfg_path).unwrap();
            // Whatever else saves the settings ends the server too.
            f.ide.use_model("P", "m");
            assert!(f.ide.lsp.clients.is_empty());
            f.ide.open_folder(other);
            assert_eq!(saved(&f).language_server_folders.get(&key), now.as_ref());
            f.ide.open_folder(work);
            up(&mut f, "a.rs");
            assert_eq!(f.asks(), now.is_none());
            assert!(f.ide.lsp.clients.is_empty());
            let saved = saved(&f).language_server_folders;
            assert_eq!(saved.get(&key), now.as_ref());
            assert_eq!(f.ide.cfg.language_server_folders, saved);
            end(&mut f.ide);
        }
    }

    #[test]
    fn a_settings_file_that_was_broken_since_is_not_written_over() {
        let mut f = installed(&["a.rs"], &["rust-analyzer"]);
        up(&mut f, "a.rs");
        f.answer("openide.lsp.allow");
        fs::write(&f.ide.cfg_path, "{ half").unwrap();
        assert!(!f.ide.save_cfg());
        assert_eq!(fs::read_to_string(&f.ide.cfg_path).unwrap(), "{ half");
        assert!(notice(&f.ide).contains("Could not save the settings"));
        end(&mut f.ide);
    }

    #[test]
    fn an_answer_for_the_folder_before_does_nothing() {
        for allow in ["openide.lsp.allow", "openide.lsp.deny"] {
            let mut f = installed(&["a.rs", "other/b.rs"], &["rust-analyzer"]);
            up(&mut f, "a.rs");
            let asked = f.ide.lsp.asked.clone();
            f.ide.open_folder(f.path("other"));
            assert!(matches!(f.ide.overlay, Overlay::None));
            for asked in [None, asked] {
                if asked.is_some() {
                    f.ide.lsp.asked = asked;
                }
                f.run(allow);
                assert!(f.ide.lsp.clients.is_empty() && !f.asks());
                assert!(f.ide.cfg.language_server_folders.is_empty());
                assert!(saved(&f).language_server_folders.is_empty());
            }
            up(&mut f, "other/b.rs");
            assert!(f.asks());
        }
    }

    #[test]
    fn a_notice_about_a_server_does_not_stop_a_jump() {
        let mut f = Fixture::new(&["a.rs"]);
        fs::write(f.path("a.rs"), "one\ntwo\n").unwrap();
        own(&mut f, "rs", "tools/x", &[]);
        f.ide.search.query = rune::TextEdit::new("two");
        f.run("openide.search.run");
        poll_until(&mut f.ide, |s| s.search.tree.get("a.rs:1:0").is_some());
        f.ide.open_hit("a.rs:1:0");
        assert!(notice(&f.ide).contains("must be a name on PATH"));
        assert_eq!(f.ide.docs[0].text.selected(), "two");
    }

    /// Everything that is not the user bringing up a file of the folder.
    #[test]
    fn an_agents_file_starts_nothing() {
        let mut f = installed(&["a.rs", "b.rs"], &["rust-analyzer"]);
        allow(&mut f);
        f.ide.follow.forced = Some(true);
        crate::testing::sync(&mut f.ide, false);
        fs::write(f.path("a.rs"), "an agent's\n").unwrap();
        until(&mut f.ide, false, |s| {
            s.active_doc().is_some_and(|d| name(&d.path) == "a.rs")
        });
        f.open("b.rs");
        let out = f.path("../out.rs");
        fs::write(&out, "").unwrap();
        f.ide.open_for_user(&out);
        f.ide.new_untitled();
        f.ide.docs.last_mut().unwrap().path = "Untitled.rs".into();
        f.ide.go_to_tab(f.ide.docs.len() - 1);
        assert!(f.ide.lsp.clients.is_empty() && !f.asks());
        // Until the user goes to it.
        let i = f.ide.tab_index("a.rs").unwrap();
        f.ide.go_to_tab(i);
        assert_eq!(clients(&f.ide), ["rust-analyzer"]);
        end(&mut f.ide);
    }

    #[test]
    fn a_click_on_a_file_or_a_tab_starts_its_server() {
        for tab in [false, true] {
            let mut f = installed(&["a.rs", "a.txt"], &["rust-analyzer"]);
            allow(&mut f);
            f.open("a.rs");
            f.open("a.txt");
            let mut rt = window(f.ide);
            assert!(rt.state.lsp.clients.is_empty());
            click(&mut rt, if tab { "t-a.rs" } else { "a.rs" });
            assert_eq!(clients(&rt.state), ["rust-analyzer"], "tab: {tab}");
            rt.update(|s, _| end(s));
        }
    }

    #[test]
    fn only_the_tab_in_front_asks_after_a_start() {
        let mut f = installed(&["a.rs", "b.go", "a.txt"], &["rust-analyzer", "gopls"]);
        for (front, server) in [("a.txt", None), ("b.go", Some("Start gopls "))] {
            for file in ["a.rs", "b.go", "a.txt"] {
                f.open(file);
            }
            f.open(front);
            on_close_request(&mut f.ide, &mut Tx::default());
            let path = f.ide.lsp.path.clone();
            f.ide = Ide::new(f.ide.cfg_path.clone());
            f.ide.lsp.path = path;
            f.ide.open_start(None);
            assert_eq!(f.names().len(), 3);
            assert!(f.ide.effects.is_empty() && f.ide.docs.iter().all(|d| !d.text.focused));
            match (&f.ide.overlay, server) {
                (Overlay::None, None) => {}
                (Overlay::Confirm(c), Some(start)) => assert!(c.message.starts_with(start)),
                _ => panic!("{front}"),
            }
            f.ide.overlay = Overlay::None;
        }
    }

    #[test]
    fn another_folder_ends_the_servers() {
        let mut f = Fixture::new(&["a.rs"]);
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        for close in [false, true] {
            f.ide.open_folder(f.path(""));
            let log = f.ide.attach_fake("rs", json!({}));
            poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
            match close {
                true => f.run("workbench.action.closeFolder"),
                false => f.ide.open_folder(other.clone()),
            }
            assert!(f.ide.lsp.clients.is_empty() && f.ide.lsp.runs.is_empty());
            end(&mut f.ide);
            let log = log.lock().unwrap();
            assert!(log.last().unwrap().contains("\"exit\""), "{log:?}");
        }
    }

    #[test]
    fn closing_the_window_ends_the_servers() {
        let mut f = Fixture::new(&["a.rs"]);
        allow(&mut f);
        let log = fake(&mut f, json!({}));
        up(&mut f, "a.rs");
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        on_close_request(&mut f.ide, &mut Tx::default());
        assert!(f.ide.lsp.clients.is_empty());
        assert!(f.ide.lsp.ending.iter().all(|t| t.is_finished()));
        assert_eq!(sent(&log, "exit"), 1);

        // One that does not listen gets its four seconds, and no more.
        let mut f = Fixture::new(&["a.rs"]);
        allow(&mut f);
        fake(&mut f, json!({"ignore": ["shutdown", "exit"]}));
        up(&mut f, "a.rs");
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        let start = Instant::now();
        on_close_request(&mut f.ide, &mut Tx::default());
        assert!((3..6).contains(&start.elapsed().as_secs()));
        assert!(f.ide.lsp.ending.iter().all(|t| t.is_finished()));
    }

    #[test]
    fn three_restarts_then_it_stays_stopped() {
        let mut f = Fixture::new(&["a.rs"]);
        allow(&mut f);
        let log = fake(&mut f, json!({"exit_on": "initialized"}));
        up(&mut f, "a.rs");
        let failed = |s: &Ide| s.notice.is_some();
        poll_for(&mut f.ide, 60, failed);
        assert_eq!(sent(&log, "initialize"), 4);
        assert_eq!(
            notice(&f.ide),
            "fake_lsp stopped: It ended. Run \"Restart Language Server\" to try again."
        );
        assert_eq!(f.ide.server_status().unwrap(), "fake_lsp stopped");
        // Neither time nor a click on the tab starts it.
        up(&mut f, "a.rs");
        std::thread::sleep(Duration::from_millis(300));
        poll(&mut f.ide);
        assert_eq!(sent(&log, "initialize"), 4);
        assert_eq!(f.ide.lsp.clients.len(), 1);
        // The command does, with all its tries.
        f.ide.notice = None;
        f.run("openide.lsp.restart");
        assert_eq!(f.ide.server_status().unwrap(), "fake_lsp starting");
        poll_for(&mut f.ide, 60, failed);
        assert_eq!(sent(&log, "initialize"), 8);
        end(&mut f.ide);
    }

    /// A stop after `RESTART_TIME` is not one of a row, except of a server that never gets ready.
    #[test]
    fn only_stops_close_together_count() {
        let mut f = Fixture::new(&["a.rs"]);
        f.ide.attach_fake("rs", json!({}));
        let start = Instant::now();
        let mut stop = |ready, minutes: u64| {
            f.ide.lsp.runs.get_mut("rust-analyzer").unwrap().ready = ready;
            let now = start + Duration::from_secs(60 * minutes);
            f.ide.server_stopped("rust-analyzer".into(), now);
            f.ide.lsp.runs["rust-analyzer"].restarts.len()
        };
        assert_eq!([0, 1, 2, 3].map(|m| stop(true, m)), [1, 2, 3, 3]);
        assert_eq!([4, 20].map(|m| stop(true, m)), [3, 1]);
        assert_eq!([23, 26, 40].map(|m| stop(false, m)), [2, 3, 3]);
        end(&mut f.ide);
    }

    #[test]
    fn restart_takes_the_settings_as_they_are_now() {
        let mut f = installed(&["a.rs", "a.txt"], &["rust-analyzer"]);
        allow(&mut f);
        up(&mut f, "a.rs");
        assert_eq!(clients(&f.ide), ["rust-analyzer"]);
        // Installed while the app runs.
        own(&mut f, "rs", "ra2", &[]);
        up(&mut f, "a.rs");
        assert_eq!(f.ide.server_status().unwrap(), "ra2 not found");
        assert_eq!(clients(&f.ide), ["rust-analyzer"]);
        let bin = PathBuf::from(&f.ide.lsp.path);
        for file in ["ra2", "ra2.exe"] {
            fs::write(bin.join(file), "no program").unwrap();
        }
        up(&mut f, "a.rs");
        assert_eq!(f.ide.server_status().unwrap(), "ra2 not found");
        f.run("openide.lsp.restart");
        assert_eq!(clients(&f.ide), ["ra2"]);
        assert_eq!(f.ide.notice, None);
        // Switched off.
        f.ide.cfg.language_servers[0].command.clear();
        f.run("openide.lsp.restart");
        assert!(f.ide.lsp.clients.is_empty());
        assert_eq!(f.ide.server_status(), None);
        assert_eq!(
            notice(&f.ide),
            "No language server is running for this file."
        );
        end(&mut f.ide);
    }

    #[test]
    fn restart_asks_nothing_and_starts_nothing_unasked() {
        let mut f = installed(&["a.rs"], &["rust-analyzer"]);
        f.open("a.rs");
        f.run("openide.lsp.restart");
        assert!(!f.asks() && f.ide.lsp.clients.is_empty());
        let plain = "No language server is running for this file.";
        assert_eq!(
            f.ide.notice.take().unwrap(),
            format!("{plain} Open the file again to start one.")
        );
        // Where that would do nothing it is not said.
        up(&mut f, "a.rs");
        assert!(f.asks());
        f.ide.overlay = Overlay::None;
        f.run(CANCEL);
        f.run("openide.lsp.restart");
        assert_eq!(notice(&f.ide), plain);
    }

    #[test]
    fn a_command_must_be_a_name_or_absolute() {
        for command in ["tools/x.exe", r".\x", "../x"] {
            let mut f = Fixture::new(&["a.rs", "tools/x.exe"]);
            allow(&mut f);
            own(&mut f, ".RS", command, &[]);
            up(&mut f, "a.rs");
            assert!(f.ide.lsp.clients.is_empty(), "{command}");
            assert!(notice(&f.ide).contains("must be a name on PATH or an absolute path"));
            // Said once.
            up(&mut f, "a.rs");
            assert_eq!(f.ide.notice, None);
        }
        // An absolute one that is not there.
        let mut f = Fixture::new(&["a.rs"]);
        let gone = f.path("../gone.exe");
        own(&mut f, "rs", gone.to_str().unwrap(), &[]);
        up(&mut f, "a.rs");
        assert!(!f.asks());
        assert_eq!(f.ide.server_status().unwrap(), "gone not found");
    }

    #[test]
    fn a_program_in_the_folder_is_not_started() {
        let program = if cfg!(windows) { "bin/x.exe" } else { "bin/x" };
        for (absolute, linked) in [(true, false), (false, false), (false, true)] {
            let mut f = Fixture::new(&["a.rs", program]);
            let mut bin = PathBuf::from(folder(&f)).join("bin");
            if linked {
                let link = f.dir.path().join("link");
                if !crate::testing::link_dir(&bin, &link) {
                    continue;
                }
                bin = link;
            }
            let command = bin.join(Path::new(program).file_name().unwrap());
            let command = if absolute {
                command.to_str().unwrap()
            } else {
                "x"
            };
            f.ide.lsp.path = bin.into();
            own(&mut f, "rs", command, &[]);
            for allowed in [false, true] {
                if allowed {
                    allow(&mut f);
                    f.ide.lsp.told.clear();
                }
                up(&mut f, "a.rs");
                assert!(!f.asks() && f.ide.lsp.clients.is_empty());
                assert_eq!(
                    notice(&f.ide),
                    "The language server x was not started: its program is in the open folder."
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_on_a_network_drive_gets_no_server() {
        let mut f = installed(&[], &["rust-analyzer"]);
        for root in [r"\\?\UNC\host.invalid\s\work", r"\\host.invalid\s\work"] {
            f.ide.folder = Some(root.into());
            let file = PathBuf::from(root).join("a.rs");
            f.ide.want_server(&file);
            allow(&mut f);
            f.ide.want_server(&file);
            assert!(!f.asks() && f.ide.lsp.clients.is_empty());
            f.ide.docs = vec![crate::doc::Doc::new_untitled(1)];
            f.ide.docs[0].path = file;
            f.ide.active = Some(0);
            assert_eq!(
                f.ide.server_status().unwrap(),
                "rust-analyzer off: network folder"
            );
        }
    }

    #[test]
    fn no_server_without_a_path() {
        let mut f = Fixture::new(&["a.rs"]);
        up(&mut f, "a.rs");
        assert!(!f.asks() && f.ide.lsp.clients.is_empty());
        assert_eq!(f.ide.server_status().unwrap(), "rust-analyzer not found");
    }

    #[test]
    fn two_ways_to_run_one_program_are_two_servers() {
        let mut f = Fixture::new(&[]);
        own(&mut f, "vue", "node.exe", &["vue.js"]);
        own(&mut f, "svelte", "node.exe", &["svelte.js"]);
        f.ide.cfg.language_servers[0].language = "vue".into();
        f.ide.cfg.language_servers[1].language = "svelte".into();
        let name = |f: &Fixture, file: &str| server_of(&f.ide.cfg, Path::new(file)).unwrap().name;
        assert_eq!(name(&f, "a.vue"), "node (vue)");
        assert_eq!(name(&f, "a.svelte"), "node (svelte)");
        f.ide.cfg.language_servers.pop();
        assert_eq!(name(&f, "a.vue"), "node");
    }

    #[test]
    fn a_silent_server_wakes_the_window_at_its_limit() {
        let mut f = Fixture::new(&["a.rs"]);
        let before = Instant::now();
        f.ide.attach_fake("rs", json!({"ignore": ["initialize"]}));
        let (_, next) = f.ide.tick(Instant::now());
        let limit = next.unwrap() - before;
        assert!((59..=61).contains(&limit.as_secs()));
        end(&mut f.ide);
        assert_eq!(f.ide.tick(Instant::now()).1, None);
    }

    #[test]
    fn the_status_bar_tells_the_servers_state() {
        let mut f = Fixture::new(&["a.rs", "a.txt"]);
        f.open("a.rs");
        f.ide.attach_fake("rs", json!({}));
        let mut rt = window(f.ide);
        let shown = |rt: &rune::Runtime<Ide>| {
            let all = rt.elements();
            let find = |key: &str| all.iter().find(|e| e.key.as_deref() == Some(key));
            let lsp = find("status/lsp")?;
            let at = |key| find(key).unwrap().rect[0];
            assert!(at("status/eol") < lsp.rect[0] && lsp.rect[0] < at("status/language"));
            lsp.text.clone()
        };
        assert_eq!(shown(&rt).unwrap(), "rust-analyzer starting");
        rt.update(|s, _| poll_until(s, |s| s.lsp.clients[0].state == State::Ready));
        rt.frame(0.1);
        assert_eq!(shown(&rt).unwrap(), "rust-analyzer");
        rt.update(|s, _| {
            s.lsp.clients[0].state = State::Stopped("why".into());
        });
        rt.frame(0.1);
        assert_eq!(shown(&rt).unwrap(), "rust-analyzer stopped");
        let path = rt.state.folder.as_ref().unwrap().join("a.txt");
        rt.update(|s, _| s.open_file(&path));
        // It takes a moment to go.
        rt.frame(0.5);
        rt.frame(0.5);
        assert_eq!(shown(&rt), None);
    }

    /// No row, no key; only the restart is in the palette.
    #[test]
    fn the_answers_are_no_commands_of_a_list() {
        let commands = Commands::default_set();
        for (id, listed) in [
            ("openide.lsp.allow", false),
            ("openide.lsp.deny", false),
            ("openide.lsp.restart", true),
        ] {
            assert_eq!(commands.bindable(id).is_some(), listed, "{id}");
            assert_eq!(commands.keys_for(id), None);
        }
    }
}
