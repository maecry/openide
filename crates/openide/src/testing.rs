//! What the tests of several modules share.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::app::{EDITOR, Ide, Overlay, name, poll};
use crate::commands::{Commands, Place};
use crate::git::{self, GitError, Limit, Repo};

/// The app with the folder `work` open, and its settings beside that folder.
pub(crate) struct Fixture {
    pub(crate) dir: tempfile::TempDir,
    pub(crate) ide: Ide,
}

impl Fixture {
    pub(crate) fn new(files: &[&str]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("work")).unwrap();
        for f in files {
            let path = dir.path().join("work").join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "text\n").unwrap();
        }
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        ide.open_folder(dir.path().join("work"));
        Fixture { dir, ide }
    }

    pub(crate) fn path(&self, f: &str) -> PathBuf {
        self.dir.path().join("work").join(f)
    }

    pub(crate) fn open(&mut self, f: &str) {
        self.ide.open_file(&self.path(f));
    }

    pub(crate) fn edit(&mut self) {
        let i = self.ide.active.unwrap();
        self.ide.docs[i].text.insert("new ");
        self.ide.docs[i].edited = Some(Instant::now()); // as the editor's `on_change` does
    }

    pub(crate) fn run(&mut self, id: &str) {
        assert!(Commands::run(&mut self.ide, id));
    }

    pub(crate) fn asks(&self) -> bool {
        matches!(self.ide.overlay, Overlay::Confirm(_))
    }

    /// Presses a button of the open question.
    pub(crate) fn answer(&mut self, id: &str) {
        let Overlay::Confirm(c) = std::mem::replace(&mut self.ide.overlay, Overlay::None) else {
            panic!("no question")
        };
        assert!(c.buttons.iter().any(|b| b.1 == id));
        self.run(id);
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.ide.docs.iter().map(|d| name(&d.path)).collect()
    }
}

/// What a server of `Ide::attach_fake` was told since the last call: each method with its parameters.
pub(crate) fn told(ide: &mut Ide, log: &std::sync::Mutex<Vec<String>>) -> Vec<(String, Value)> {
    ide.lsp.clients[0].notify("x/mark", Value::Null);
    let start = Instant::now();
    loop {
        assert!(start.elapsed().as_secs() < 30, "it reads nothing");
        std::thread::sleep(Duration::from_millis(5));
        let mut log = log.lock().unwrap();
        if log.last().is_some_and(|line| line.contains("x/mark")) {
            let all = log.drain(..).map(|line| {
                let mut line: Value = serde_json::from_str(&line).unwrap();
                let method = line["method"].as_str().unwrap_or_default().to_owned();
                (method, line["params"].take())
            });
            return all
                .filter(|(m, _)| !m.is_empty() && m != "x/mark")
                .collect();
        }
    }
}

/// The window, without a screen.
pub(crate) fn window(ide: Ide) -> rune::Runtime<Ide> {
    let env = rune::Env::new(true, 1.0);
    let mut rt = rune::Runtime::new(ide, crate::app::view, (1200.0, 760.0), env);
    rt.frame(0.0);
    rt
}

/// Frames in which nothing changes: only in those Rune goes by what it kept of the one before.
pub(crate) fn rest(rt: &mut rune::Runtime<Ide>) {
    for _ in 0..20 {
        rt.frame(0.05);
    }
}

/// `window` with all that runs in the real one, and the keyboard in the editor.
pub(crate) fn live_window(ide: Ide) -> rune::Runtime<Ide> {
    let mut rt = window(ide);
    rt.hooks.on_key_capture = Some(crate::app::on_key);
    rt.poll = Some(|s: &mut Ide, _, tx| {
        let hit = poll(s) | crate::app::timers(s, tx);
        s.run_effects(tx);
        hit
    });
    rt.update(|_, tx| tx.focus(EDITOR, false));
    rt.frame(0.3);
    rt
}

pub(crate) fn click(rt: &mut rune::Runtime<Ide>, key: &str) {
    let (x, y) = rt.find(key).unwrap();
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(0.05);
}

/// In a test no window says that the frame was shown.
pub(crate) fn presented(rt: &mut rune::Runtime<Ide>) {
    for id in rt.core_mut().take_after_presented() {
        let shown = rune::PresentedOutcome::Presented(None);
        rt.core_mut().answer_after_presented(id, shown);
    }
    rt.frame(0.3);
}

/// Where the keyboard is.
pub(crate) fn place(rt: &mut rune::Runtime<Ide>) -> Place {
    rt.frame(0.3);
    let place = std::cell::Cell::new(Place::Elsewhere);
    rt.update(|s, tx| place.set(s.place(|key| tx.focus_within(key))));
    place.get()
}

/// Polls as the window does, until `done` or 30 seconds have passed: a slow machine needs many of them now and then.
pub(crate) fn poll_until(ide: &mut Ide, done: impl Fn(&Ide) -> bool) {
    poll_for(ide, 30, done);
}

pub(crate) fn poll_for(ide: &mut Ide, seconds: u64, done: impl Fn(&Ide) -> bool) {
    let start = Instant::now();
    while !done(ide) {
        assert!(start.elapsed().as_secs() < seconds, "nothing arrived");
        poll(ide);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Moves a folder of the test's own, for up to 10 seconds: Windows refuses now and then while something else looks
/// into it. Seen on GitHub with error 87, for a reason not found.
pub(crate) fn move_folder(from: &Path, to: &Path) {
    let start = Instant::now();
    while let Err(e) = fs::rename(from, to) {
        assert!(start.elapsed().as_secs() < 10, "not moved: {e}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Polls as the window does, follow mode too, until `done` or 30 seconds have passed. `in_editor`:
/// the keyboard is in the middle of the window.
pub(crate) fn until(ide: &mut Ide, in_editor: bool, done: impl Fn(&Ide) -> bool) {
    let start = Instant::now();
    while !done(ide) {
        assert!(start.elapsed().as_secs() < 30, "it did not happen");
        poll(ide);
        ide.follow_step(Instant::now(), in_editor);
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// `until` a change to a file made after everything before it has been taken in by follow mode,
/// which must be on.
pub(crate) fn sync(ide: &mut Ide, in_editor: bool) {
    let path = ide.folder.as_ref().unwrap().join("sync.txt");
    let text = format!("{:?}", Instant::now());
    fs::write(&path, &text).unwrap();
    until(ide, in_editor, |s| {
        let mut all = s.follow.session().iter();
        all.any(|c| c.path == path && c.after == text)
    });
    ide.follow.unlist(&path);
}

/// False if this system lets the tests make no link.
pub(crate) fn link_dir(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .args([link, target])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A new repository with settings of its own, so that those of the machine do not matter. `None`
/// if there is no git.
pub(crate) fn repo() -> Option<(tempfile::TempDir, Repo)> {
    let dir = tempfile::tempdir().unwrap();
    let repo = Repo {
        root: dir.path().to_owned(),
        scrub_env: Vec::new(),
    };
    if run_git(&repo, &["init", "-b", "main"]) == Err(GitError::Missing) {
        println!("git is missing: not tested");
        return None;
    }
    for (key, value) in [
        ("user.name", "t"),
        ("user.email", "t@t"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", "false"),
        ("core.hooksPath", ".git/hooks"),
    ] {
        git(&repo, &["config", key, value]);
    }
    Some((dir, repo))
}

fn run_git(repo: &Repo, args: &[&str]) -> Result<Vec<u8>, GitError> {
    let limit = Limit {
        time: Duration::from_secs(30),
        bytes: 1 << 20,
    };
    git::run(repo, args, b"", limit)
}

/// What git prints. For a test's own commits.
pub(crate) fn git(repo: &Repo, args: &[&str]) -> String {
    let out = run_git(repo, args).unwrap_or_else(|e| panic!("{args:?}: {e:?}"));
    String::from_utf8(out).unwrap()
}

/// Has git run this `sh` script at that moment, from the root of the repository.
pub(crate) fn hook(root: &Path, name: &str, script: &str) {
    let path = root.join(".git/hooks").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The path of an example, built here: `cargo test <name>` leaves examples as they were, or out.
pub(crate) fn example(name: &str) -> PathBuf {
    let args = "build --offline -p openide --message-format=json --example";
    let out = std::process::Command::new(env!("CARGO"))
        .args(args.split(' '))
        .arg(name)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    let mut lines = out.stdout.split(|b| *b == b'\n');
    let program = lines.find_map(|line| {
        let message: Value = serde_json::from_slice(line).ok()?;
        (message["target"]["name"] == name)
            .then(|| message["executable"].as_str().map(PathBuf::from))?
    });
    program.expect("cargo names the program")
}

/// The folder that `tools/exthost.py` made, for tests with the real extension host. `None` if there is none.
#[cfg(feature = "extensions")]
pub(crate) fn exthost() -> Option<crate::ext::RuntimeDir> {
    let set = std::env::var_os("OPENIDE_EXTHOST_DIR");
    // Where the app looks from `target/debug`.
    let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/openide");
    match crate::ext::find(set, &app) {
        Ok(dir) => Some(dir),
        Err(why) => {
            println!("not tested: {why}");
            None
        }
    }
}

/// Installs the extension in `tests/hello` into the folder `extensions`, and lists it.
#[cfg(feature = "extensions")]
pub(crate) fn install_hello(extensions: &Path) -> Vec<crate::ext::Installed> {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/hello/extension");
    let to = extensions.join("openide.hello-1.0.0");
    fs::create_dir_all(&to).unwrap();
    for file in ["package.json", "extension.js"] {
        fs::copy(from.join(file), to.join(file)).unwrap();
    }
    let entry = serde_json::json!([{ "identifier": { "id": "openide.hello" }, "version": "1.0.0",
        "relativeLocation": "openide.hello-1.0.0" }]);
    fs::write(extensions.join("extensions.json"), entry.to_string()).unwrap();
    crate::ext::installed(extensions)
}
