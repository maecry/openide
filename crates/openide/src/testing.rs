//! What the tests of several modules share.

use std::fs;
use std::path::PathBuf;

use crate::app::{Ide, Overlay, name, poll};
use crate::commands::Commands;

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
            fs::write(dir.path().join("work").join(f), "text\n").unwrap();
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

/// Polls as the window does, until `done` or five seconds have passed.
pub(crate) fn poll_until(ide: &mut Ide, done: impl Fn(&Ide) -> bool) {
    let start = std::time::Instant::now();
    while !done(ide) {
        assert!(start.elapsed().as_secs() < 5, "nothing arrived");
        poll(ide);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
