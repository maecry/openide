//! Changes on disk in the open folder, gathered into batches on another thread.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use openide_agent::workspace::is_temp;
use rune_fs_watch::{RecursiveMode, Watcher};

use crate::app::{Ide, Wake};
use crate::explorer;

/// One write is several events: a batch ends when nothing came for this long.
const QUIET: Duration = Duration::from_millis(100);
/// A batch does not wait longer than this for quiet.
const LONGEST: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Changes {
    /// In the form of the watched folder's path. Nothing under `.git`, and no `bulk::TEMP`.
    pub paths: HashSet<PathBuf>,
    /// Events were lost: anything may have changed.
    pub all: bool,
    /// What is checked out, a branch or the index changed: `HEAD`, `index`, `packed-refs` or
    /// something in `refs/`, right below `.git`.
    pub git: bool,
}

/// Whether `Changes::git` is about this path, given from `.git`.
fn is_state(path: &Path) -> bool {
    let is = |name: &str| path == Path::new(name);
    is("HEAD") || is("index") || is("packed-refs") || path.starts_with("refs")
}

pub struct Watch {
    batches: Receiver<Changes>,
    /// Dropping it ends the thread.
    _watcher: Watcher,
}

impl Watch {
    // shortcut: on Linux registering visits each folder, here on the caller's thread; move it to
    // the other thread if opening large folders is slow there.
    pub fn new(folder: &Path, wake: Wake) -> rune_fs_watch::Result<Watch> {
        let (event_tx, events) = channel();
        let (batch_tx, batches) = channel();
        let mut watcher = Watcher::new(move |ev| {
            event_tx.send(ev).ok();
        })?;
        watcher.watch(folder, RecursiveMode::Recursive)?;
        let git = folder.join(".git");
        let temp = |p: &PathBuf| p.iter().any(is_temp);
        std::thread::spawn(move || {
            while let Ok(first) = events.recv() {
                let start = Instant::now();
                let mut batch = Changes::default();
                let mut next = Ok(first);
                while let Ok(event) = next {
                    match event {
                        Ok(ev) => {
                            batch.all |= ev.need_rescan();
                            for path in ev.paths {
                                if let Ok(path) = path.strip_prefix(&git) {
                                    batch.git |= is_state(path);
                                } else if !temp(&path) {
                                    batch.paths.insert(path);
                                }
                            }
                        }
                        Err(_) => batch.all = true,
                    }
                    next = if start.elapsed() < LONGEST {
                        events.recv_timeout(QUIET)
                    } else {
                        Err(RecvTimeoutError::Timeout)
                    };
                }
                if batch.all || batch.git || !batch.paths.is_empty() {
                    if batch_tx.send(batch).is_err() {
                        return;
                    }
                    wake();
                }
            }
        });
        Ok(Watch {
            batches,
            _watcher: watcher,
        })
    }
}

impl Ide {
    pub fn pump_watch(&mut self) -> bool {
        // Until it is known which changes are the user's.
        if self.writing() {
            return false;
        }
        let mut hit = false;
        while let Some(batch) = self.watch.as_ref().and_then(|w| w.batches.try_recv().ok()) {
            self.files_changed(&batch);
            hit = true;
        }
        // A refresh would lose the name being typed in the tree, so it waits for that.
        if !self.stale_folders.is_empty() && self.files.editing().is_none() {
            self.refresh_stale_folders();
            hit = true;
        }
        hit
    }

    /// Everything that follows from a change on disk.
    fn files_changed(&mut self, batch: &Changes) {
        self.scm_batch(batch);
        if !batch.all && batch.paths.is_empty() {
            return;
        }
        // First, while open documents still hold the text from before.
        self.follow_batch(batch);
        self.file_list.stale = true;
        self.reload_clean_docs();
        self.follow_batch_done(batch);
        self.tell_changed(&batch.paths);
        let ignore_rules = |p: &PathBuf| p.file_name().is_some_and(|n| n == ".gitignore");
        if batch.all || batch.paths.iter().any(ignore_rules) {
            self.stale_folders.extend(explorer::folders(&self.files));
        }
        for path in &batch.paths {
            self.mark_stale(path);
        }
    }

    /// Has the explorer read the folder of `path` again, if it shows that.
    pub fn mark_stale(&mut self, path: &Path) {
        let Some(root) = &self.folder else { return };
        let Some(folder) = path.parent().and_then(|p| p.strip_prefix(root).ok()) else {
            return;
        };
        let id = explorer::id_of(folder);
        // Folders the tree does not show, such as build output, need no refresh.
        if id.is_empty() || self.files.is_branch(&id) {
            self.stale_folders.insert(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openide_agent::workspace::TEMP;
    use std::fs;
    use std::sync::Arc;

    #[test]
    fn files_that_are_to_take_anothers_place_are_no_news() {
        let dir = tempfile::tempdir().unwrap();
        let watch = Watch::new(dir.path(), Arc::new(|| {})).unwrap();
        let temp = dir.path().join(format!("{TEMP}0").to_uppercase());
        fs::write(&temp, "x").unwrap();
        fs::rename(&temp, dir.path().join("a.txt")).unwrap();
        fs::write(dir.path().join("end.txt"), "").unwrap();
        let mut seen = HashSet::new();
        while !seen.contains("end.txt") {
            let batch = watch.batches.recv_timeout(Duration::from_secs(5)).unwrap();
            seen.extend(batch.paths.iter().map(|p| crate::app::name(p)));
        }
        assert!(seen.contains("a.txt"));
        assert!(!seen.iter().any(|n| is_temp(n.as_ref())), "{seen:?}");
    }

    #[test]
    fn what_git_does_is_told_without_its_files() {
        for path in ["HEAD", "index", "packed-refs", "refs/heads/a/b"] {
            assert!(is_state(Path::new(path)), "{path}");
        }
        for path in ["", "index.lock", "logs/HEAD", "config", "objects/ab/cd"] {
            assert!(!is_state(Path::new(path)), "{path}");
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git/logs")).unwrap();
        let watch = Watch::new(dir.path(), Arc::new(|| {})).unwrap();
        fs::write(dir.path().join(".git/logs/HEAD"), "x").unwrap();
        fs::write(dir.path().join(".git/HEAD.lock"), "x").unwrap();
        let none = watch.batches.recv_timeout(Duration::from_millis(500));
        assert!(none.is_err());
        fs::rename(
            dir.path().join(".git/HEAD.lock"),
            dir.path().join(".git/HEAD"),
        )
        .unwrap();
        let batch = watch.batches.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(batch.git && !batch.all && batch.paths.is_empty());
    }
}
