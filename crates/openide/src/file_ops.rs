//! Copying files and folders for the user, on a thread of its own.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openide_agent::workspace::{Workspace, valid_name};

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, entry_path, name};
use crate::bulk::{count, list, new_temp};
use crate::save::same_file;

/// Files and folders, and bytes, in one job.
const LIMITS: (usize, u64) = (10_000, 2 * 1024 * 1024 * 1024);
const BLOCK: usize = 1024 * 1024;

/// A copy that runs. What it makes has another name until all of it is there.
pub struct CopyJob {
    pub to: Vec<PathBuf>,
    /// What the user is told of entries that were refused before it began.
    refused: Vec<String>,
    began: Instant,
    done: Receiver<Report>,
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

#[derive(Default)]
struct Report {
    /// The entries that are in their place.
    made: Vec<PathBuf>,
    /// Links inside copied folders.
    links: usize,
    /// Left out of copied folders, as the system would take the name for something else.
    odd: Vec<String>,
    /// What the user is told of entries that were not copied.
    failed: Vec<String>,
    /// The limits were reached. Nothing was copied.
    too_much: bool,
    /// Cancelled. Only `made` was copied.
    stopped: bool,
    /// Unfinished entries that could not be removed.
    left: Vec<String>,
}

enum Stop {
    Cancelled,
    TooMuch,
    Failed(io::Error),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Stop {
        Stop::Failed(e)
    }
}

/// A path as the system's own functions take it.
#[cfg(windows)]
pub fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    // For paths over 260 characters. What starts with `\\` has it already.
    let long = if path.to_string_lossy().starts_with(r"\\") {
        ""
    } else {
        r"\\?\"
    };
    let units = long.encode_utf16().chain(path.as_os_str().encode_wide());
    units.chain([0]).collect()
}

/// Renames, but never onto an entry that is there, not even one made this very moment. Both are
/// real paths, as `entry_path` gives them.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let taken = || io::Error::new(io::ErrorKind::AlreadyExists, "that name exists already");
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
        }
        let (from, to) = (wide(from), wide(to));
        // SAFETY: both end with a zero and outlive the call. `fs::rename` passes the flag that
        // replaces; without it the system refuses.
        match unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } {
            0 => match io::Error::last_os_error() {
                e if e.kind() == io::ErrorKind::AlreadyExists => Err(taken()),
                e => Err(e),
            },
            _ => Ok(()),
        }
    }
    // shortcut: a file made between the two is replaced; use `renameat2` and `renamex_np` when
    // these systems are supported.
    #[cfg(not(windows))]
    {
        if to.symlink_metadata().is_ok() {
            return Err(taken());
        }
        fs::rename(from, to)
    }
}

/// "a copy.txt" for "a.txt", or the first of "a copy 2.txt" and so on that is not taken. The name of
/// a folder has no ending.
pub fn copy_name(name: &str, folder: bool, taken: impl Fn(&str) -> bool) -> String {
    // The dot that starts ".env" is part of the name.
    let mut ends = name.char_indices().skip(1);
    let dot = ends.find(|(_, c)| *c == '.' && !folder);
    let (stem, end) = name.split_at(dot.map_or(name.len(), |(i, _)| i));
    let mut new = format!("{stem} copy{end}");
    let mut n = 2;
    while taken(&new) {
        new = format!("{stem} copy {n}{end}");
        n += 1;
    }
    new
}

struct Copier<'a> {
    /// What may still come.
    entries: usize,
    bytes: u64,
    links: usize,
    odd: Vec<String>,
    /// For `new_temp`.
    next: usize,
    cancelled: &'a dyn Fn() -> bool,
    block: Vec<u8>,
}

impl Copier<'_> {
    fn look(&self) -> Result<(), Stop> {
        match (self.cancelled)() {
            true => Err(Stop::Cancelled),
            false => Ok(()),
        }
    }

    fn count(&mut self) -> Result<(), Stop> {
        self.look()?;
        self.entries = self.entries.checked_sub(1).ok_or(Stop::TooMuch)?;
        Ok(())
    }

    /// Builds a copy of `from` in `dir` under a name for the time being, which goes to `temp`.
    fn entry(&mut self, from: &Path, dir: &Path, temp: &mut Option<PathBuf>) -> Result<(), Stop> {
        // `dir` may have become a link since the last entry, one that leads out of the open folder.
        if Workspace::new(dir)?.root() != dir {
            return Err(io::Error::other("the folder it goes into was replaced").into());
        }
        let from = entry_path(from)?;
        let kind = from.symlink_metadata()?.file_type();
        self.count()?;
        if kind.is_symlink() {
            Err(io::Error::other("it is a link").into())
        } else if kind.is_file() {
            let (path, file) = new_temp(dir, &mut self.next, |p| File::create_new(p))?;
            *temp = Some(path);
            self.file(&from, file)
        } else if !kind.is_dir() {
            Err(io::Error::other("it is neither a file nor a folder").into())
        } else if dir.ancestors().any(|above| same_file(above, &from)) {
            Err(io::Error::other("a folder cannot be copied into itself").into())
        } else {
            let (path, ()) = new_temp(dir, &mut self.next, |p| fs::create_dir(p))?;
            *temp = Some(path.clone());
            self.folder(from, path)
        }
    }

    // shortcut: a copy has none of the attributes, times and other streams of the file on Windows;
    // use `CopyFileExW`, which can be cancelled too, if someone needs them.
    fn file(&mut self, from: &Path, mut to: File) -> Result<(), Stop> {
        let from = File::open(from)?;
        if from.metadata()?.len() > self.bytes {
            return Err(Stop::TooMuch);
        }
        loop {
            self.look()?;
            self.block.clear();
            let n = (&from).take(BLOCK as u64).read_to_end(&mut self.block)?;
            if n == 0 {
                break;
            }
            // It may have grown.
            self.bytes = self.bytes.checked_sub(n as u64).ok_or(Stop::TooMuch)?;
            to.write_all(&self.block)?;
        }
        #[cfg(unix)]
        to.set_permissions(from.metadata()?.permissions())?;
        Ok(())
    }

    /// Into the empty folder `to`.
    fn folder(&mut self, from: PathBuf, to: PathBuf) -> Result<(), Stop> {
        let mut todo = vec![(from, to)];
        while let Some((from, to)) = todo.pop() {
            for entry in fs::read_dir(&from)? {
                let entry = entry?;
                self.count()?;
                if !valid_name(&entry.file_name()) {
                    self.odd.push(visible(&name(&entry.path())));
                    continue;
                }
                let kind = entry.file_type()?;
                let to = to.join(entry.file_name());
                if kind.is_dir() {
                    fs::create_dir(&to)?;
                    todo.push((entry.path(), to));
                } else if kind.is_file() {
                    self.file(&entry.path(), File::create_new(to)?)?;
                } else {
                    self.links += 1;
                }
            }
        }
        Ok(())
    }
}

/// For Windows, where a scanner that looks at a new file keeps it and its folder from being renamed
/// or removed for a moment.
fn patiently(act: impl Fn() -> io::Result<()>) -> io::Result<()> {
    let mut tries = 0;
    loop {
        match act() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && tries < 20 => tries += 1,
            done => return done,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Gives a finished copy its name, which must still be free.
fn put(temp: &Path, to: &Path) -> io::Result<()> {
    patiently(|| {
        // A folder on the way that became a link could lead out of the open one.
        if !entry_path(to).is_ok_and(|real| real == to) {
            return Err(io::Error::other("its folder is no longer there"));
        }
        rename_new(temp, to)
    })
}

impl Report {
    fn remove(&mut self, temp: &Path) {
        let gone = patiently(|| match temp.is_dir() {
            true => fs::remove_dir_all(temp),
            false => fs::remove_file(temp),
        });
        if gone.is_err() {
            self.left.push(name(temp));
        }
    }

    fn fail(&mut self, from: &Path, e: io::Error) {
        self.failed.push(not_copied(from, &e.to_string()));
    }

    fn told(&self) -> String {
        let mut told = match &self.made[..] {
            [] => "Nothing was copied.".to_owned(),
            [one] => format!("Copied {}.", visible(&name(one))),
            more => format!("Copied {}.", count(more.len(), "item")),
        };
        if self.stopped {
            told += " Copying was stopped.";
        }
        if self.too_much {
            told += " It is more than 10,000 files and folders, or more than 2 GB.";
        }
        if self.links > 0 && !self.made.is_empty() {
            let were = if self.links == 1 { "was" } else { "were" };
            told += &format!(" {} {were} left out.", count(self.links, "link"));
        }
        if !self.odd.is_empty() && !self.made.is_empty() {
            let names = list(&self.odd);
            told += &format!(" Left out, as Windows does not take the name: {names}.");
        }
        if !self.failed.is_empty() {
            let items = count(self.failed.len(), "item");
            told += &format!(" {items} could not be copied: {}.", list(&self.failed));
        }
        if !self.left.is_empty() {
            let names = list(&self.left);
            told += &format!(" Left over in the folder, and can be deleted: {names}.");
        }
        told
    }
}

fn not_copied(from: &Path, why: &str) -> String {
    format!("{} ({})", visible(&name(from)), visible(why))
}

/// Copies each `from` to its `to`, a free name in `dir`. An entry is copied as a whole or not at
/// all. None gets its name before all are there; what is in its place by then stays, also if the rest
/// is cancelled.
fn run(
    dir: &Path,
    pairs: &[(PathBuf, PathBuf)],
    limits: (usize, u64),
    cancelled: &dyn Fn() -> bool,
) -> Report {
    let mut report = Report::default();
    let mut copier = Copier {
        entries: limits.0,
        bytes: limits.1,
        links: 0,
        odd: Vec::new(),
        next: 0,
        cancelled,
        block: Vec::new(),
    };
    let mut made = Vec::new();
    for (from, to) in pairs {
        let mut temp = None;
        let done = copier.entry(from, dir, &mut temp);
        match (done, temp) {
            (Ok(()), Some(temp)) => made.push((temp, from, to)),
            (Ok(()), None) => {}
            (Err(why), temp) => {
                if let Some(temp) = temp {
                    report.remove(&temp);
                }
                match why {
                    Stop::Failed(e) => {
                        report.fail(from, e);
                        continue;
                    }
                    Stop::Cancelled => report.stopped = true,
                    Stop::TooMuch => report.too_much = true,
                }
                break;
            }
        }
    }
    for (temp, from, to) in made {
        report.stopped |= cancelled();
        if report.stopped || report.too_much {
            report.remove(&temp);
        } else if let Err(e) = put(&temp, to) {
            report.remove(&temp);
            report.fail(from, e);
        } else {
            report.made.push(to.clone());
        }
    }
    report.links = copier.links;
    report.odd = copier.odd;
    report
}

impl Ide {
    /// Puts the selected file or folder on the clipboard.
    pub fn copy_entry(&mut self) {
        let (Some(root), Some(id)) = (&self.folder, self.selected_id()) else {
            return;
        };
        // With the separators of the system, for other programs.
        match entry_path(&root.join(&id)) {
            Ok(path) => self.effects.push(Effect::CopyFile(path)),
            Err(e) => self.notice = Some(format!("Could not copy {}: {e}", visible(&id))),
        }
    }

    /// The path as a text.
    pub fn copy_entry_path(&mut self) {
        if let (Some(root), Some(id)) = (&self.folder, self.selected_id()) {
            let path: PathBuf = root.join(&id).components().collect();
            let path = path.to_string_lossy().into_owned();
            self.effects.push(Effect::Copy(path));
        }
    }

    /// Copies files and folders, which may be from anywhere, into the selected folder or beside
    /// the selected file. Never over what is there.
    pub fn paste_entries(&mut self, from: Vec<PathBuf>) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        if self.refuse_writing() {
            return;
        }
        if from.is_empty() {
            self.notice = Some("There are no files on the clipboard.".to_owned());
            return;
        }
        let folder = self.selected_folder();
        let id = folder.as_deref().unwrap_or("");
        let (dir, pairs, refused) = match self.plan_copy(&root, id, from) {
            Ok(plan) => plan,
            Err(e) => {
                self.notice = Some(format!("Could not copy: {}.", visible(&e)));
                return;
            }
        };
        if let Some(id) = &folder {
            self.load_folder(id);
            self.files.set_expanded(id, true);
        }
        let to = pairs.iter().map(|(_, to)| to.clone()).collect();
        let cancel = Arc::new(AtomicBool::new(false));
        let (stop, wake) = (cancel.clone(), self.wake_handle());
        let (tx, done) = channel();
        let thread = std::thread::spawn(move || {
            let cancelled = || stop.load(Ordering::Relaxed);
            tx.send(run(&dir, &pairs, LIMITS, &cancelled)).ok();
            wake();
        });
        self.copying = Some(CopyJob {
            to,
            refused,
            began: Instant::now(),
            done,
            cancel,
            thread,
        });
        self.notice = Some("Copying...".to_owned());
    }

    /// The real path of folder `id`, a free name in it for each entry, and why some get none.
    #[allow(clippy::type_complexity)] // taken apart as soon as it is returned
    fn plan_copy(
        &self,
        root: &Path,
        id: &str,
        from: Vec<PathBuf>,
    ) -> Result<(PathBuf, Vec<(PathBuf, PathBuf)>, Vec<String>), String> {
        if from.len() > LIMITS.0 {
            return Err("these are more than 10,000 files and folders".to_owned());
        }
        let ws = Workspace::new(root).map_err(|e| e.to_string())?;
        let dir = ws.resolve(id)?;
        let mut names = HashSet::new();
        let (mut pairs, mut refused) = (Vec::new(), Vec::new());
        for from in from {
            let shown = name(&from);
            let Some(file_name) = from.file_name() else {
                refused.push(not_copied(&from, "it is neither a file nor a folder"));
                continue;
            };
            let taken = |to: &Path| {
                to.symlink_metadata().is_ok()
                    || self.open_below(to).is_some()
                    // One of the others that are pasted now.
                    || names.contains(&name(to).to_lowercase())
            };
            let mut to = dir.join(file_name);
            if taken(&to) {
                to = dir.join(copy_name(&shown, from.is_dir(), |n| taken(&dir.join(n))));
            }
            if !valid_name(to.file_name().unwrap_or_default()) {
                refused.push(not_copied(&from, "invalid file name"));
                continue;
            }
            names.insert(name(&to).to_lowercase());
            pairs.push((from, to));
        }
        Ok((dir, pairs, refused))
    }

    pub fn pump_copy(&mut self) -> bool {
        let Some(job) = self.copying.take() else {
            return false;
        };
        let report = match job.done.try_recv() {
            Err(TryRecvError::Empty) => {
                self.copying = Some(job);
                return false;
            }
            got => got.ok(),
        };
        job.thread.join().ok();
        self.follow.waited_since(job.began);
        let Some(mut report) = report else {
            self.notice = Some("An error in OpenIDE ended the copying.".to_owned());
            return true;
        };
        report.failed.splice(..0, job.refused);
        for to in &report.made {
            self.follow.own(to);
            self.mark_stale(to);
        }
        self.list_files_again();
        self.notice = Some(report.told());
        true
    }

    /// Ends a copy, which removes what it began, and waits for that. What to tell the user, if one
    /// ran: it may have been done already.
    pub fn stop_copy(&mut self) -> Option<String> {
        let job = self.copying.take()?;
        job.cancel.store(true, Ordering::Relaxed);
        job.thread.join().ok();
        let report = job.done.try_recv();
        Some(
            report.map_or("Copying was stopped.".to_owned(), |mut report| {
                report.failed.splice(..0, job.refused);
                report.told()
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Overlay, on_close_request};
    use crate::bulk::{BUSY, TEMP};
    use crate::follow::Origin;
    use crate::testing::{Fixture, link_dir, sync, until};
    use std::cell::Cell;

    fn finish(f: &mut Fixture) {
        until(&mut f.ide, false, |s| !s.writing());
    }

    /// Pastes and waits for the end.
    fn paste(f: &mut Fixture, from: &[&str], into: &str) {
        let from = from.iter().map(|p| f.path(p)).collect();
        paste_paths(f, from, into);
    }

    fn paste_paths(f: &mut Fixture, from: Vec<PathBuf>, into: &str) {
        f.ide.files.clear_selection();
        f.ide.files.select(into);
        f.ide.notice = None;
        f.ide.paste_entries(from);
        finish(f);
    }

    fn notice(f: &Fixture) -> &str {
        f.ide.notice.as_deref().unwrap()
    }

    fn read(f: &Fixture, id: &str) -> Vec<u8> {
        fs::read(f.path(id)).unwrap()
    }

    /// Everything below the folder, `bulk::TEMP` too.
    fn all(f: &Fixture) -> Vec<String> {
        let walk = ignore::WalkBuilder::new(f.path(""))
            .standard_filters(false)
            .build();
        let mut all: Vec<_> = walk
            .flatten()
            .filter(|e| e.depth() > 0)
            .map(|e| crate::explorer::id_of(e.path().strip_prefix(f.path("")).unwrap()))
            .collect();
        all.sort();
        all
    }

    #[test]
    fn copy_name_cases() {
        for (from, want) in [
            ("a.txt", "a copy.txt"),
            (".env", ".env copy"),
            ("a.tar.gz", "a copy.tar.gz"),
            ("Makefile", "Makefile copy"),
            ("\u{e01}.txt", "\u{e01} copy.txt"),
        ] {
            assert_eq!(copy_name(from, false, |_| false), want);
        }
        assert_eq!(
            copy_name("a.txt", false, |n| n == "a copy.txt"),
            "a copy 2.txt"
        );
        let two = ["a copy.txt", "a copy 2.txt"];
        assert_eq!(
            copy_name("a.txt", false, |n| two.contains(&n)),
            "a copy 3.txt"
        );
    }

    #[test]
    fn pasting_copies_and_never_replaces() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        paste(&mut f, &["a.txt"], "dir");
        assert_eq!(notice(&f), "Copied a.txt.");
        assert!(f.ide.files.contains("dir/a.txt"));
        fs::write(f.path("dir/a.txt"), "other").unwrap();
        // The second time too, and beside the selected file.
        paste(&mut f, &["a.txt"], "dir/b.txt");
        assert_eq!(notice(&f), "Copied a copy.txt.");
        paste(&mut f, &["a.txt"], "dir");
        let names = [
            "a.txt",
            "dir",
            "dir/a copy 2.txt",
            "dir/a copy.txt",
            "dir/a.txt",
            "dir/b.txt",
        ];
        assert_eq!(all(&f), names);
        assert_eq!(read(&f, "dir/a.txt"), b"other");
        assert_eq!(read(&f, "dir/a copy.txt"), b"text\n");
        assert_eq!(read(&f, "a.txt"), b"text\n");
        // A folder is not put into one of its name.
        paste(&mut f, &["dir"], "");
        assert_eq!(notice(&f), "Copied dir copy.");
        assert_eq!(read(&f, "dir copy/a.txt"), b"other");
        assert_eq!(all(&f).len(), 11);
    }

    #[test]
    fn names_that_differ_only_in_case_clash() {
        let mut f = Fixture::new(&["a.txt", "one/B.txt", "two/b.txt", "dir/A.txt"]);
        if cfg!(windows) {
            paste(&mut f, &["a.txt"], "dir");
            assert_eq!(notice(&f), "Copied a copy.txt.");
        }
        paste(&mut f, &["one/B.txt", "two/b.txt"], "");
        assert_eq!(notice(&f), "Copied 2 items.");
        assert!(f.path("B.txt").exists() && f.path("b copy.txt").exists());
    }

    /// The document is all there is of that file.
    #[test]
    fn a_deleted_file_that_is_open_keeps_its_name() {
        let mut f = Fixture::new(&["a.txt", "dir/a.txt", "dir/sub/x", "sub/x"]);
        for name in ["a.txt", "sub/x"] {
            f.open(name);
            f.edit();
        }
        fs::remove_file(f.path("a.txt")).unwrap();
        fs::remove_dir_all(f.path("sub")).unwrap();
        paste(&mut f, &["dir/a.txt", "dir/sub"], "");
        assert!(!f.path("a.txt").exists() && !f.path("sub").exists());
        assert!(f.path("a copy.txt").exists() && f.path("sub copy/x").exists());
    }

    #[test]
    fn a_folder_is_copied_as_bytes_and_without_links() {
        let mut f = Fixture::new(&["to/x", "a/b/c/deep.txt"]);
        let big: Vec<u8> = (0..BLOCK * 2 + 7).map(|i| (i * 31 % 251) as u8).collect();
        fs::write(f.path("a/b/big.bin"), &big).unwrap();
        fs::write(f.path("a/empty"), "").unwrap();
        fs::create_dir(f.path("a/none")).unwrap();
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("secret"), "x").unwrap();
        let linked = link_dir(&out, &f.path("a/link"));
        paste(&mut f, &["a"], "to");
        assert_eq!(read(&f, "to/a/b/big.bin"), big);
        assert_eq!(read(&f, "to/a/b/c/deep.txt"), b"text\n");
        assert_eq!(read(&f, "to/a/empty"), b"");
        assert!(f.path("to/a/none").is_dir());
        assert!(f.path("to/a/link").symlink_metadata().is_err());
        if linked {
            assert_eq!(notice(&f), "Copied a. 1 link was left out.");
            // Nor is a link copied that was chosen itself.
            paste(&mut f, &["a/link"], "to");
            assert!(notice(&f).contains("it is a link"), "{}", notice(&f));
            assert!(f.path("to/link").symlink_metadata().is_err());
            // Nothing is written through one.
            f.ide.open_folder(f.path(""));
            fs::rename(f.path("a/link"), f.path("link")).unwrap();
            f.ide.open_folder(f.path(""));
            paste(&mut f, &["to/x"], "link");
            assert!(notice(&f).contains("outside the open folder"));
            assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
        }
    }

    #[test]
    fn files_from_outside_are_copied_in() {
        let mut f = Fixture::new(&[]);
        let out = f.dir.path().join("out.txt");
        fs::write(&out, "x").unwrap();
        let gone = f.dir.path().join("gone");
        paste_paths(&mut f, vec![out.clone(), gone], "");
        assert_eq!(all(&f), ["out.txt"]);
        assert!(notice(&f).starts_with("Copied out.txt. 1 item could not be copied: gone ("));
        assert!(out.exists());
        paste_paths(&mut f, Vec::new(), "");
        assert_eq!(notice(&f), "There are no files on the clipboard.");
        let drive = f.dir.path().ancestors().last().unwrap().to_owned();
        paste_paths(&mut f, vec![drive], "");
        assert!(notice(&f).contains("neither a file nor a folder"));
        assert_eq!(all(&f), ["out.txt"]);
    }

    #[test]
    fn a_folder_is_not_copied_into_itself() {
        let mut f = Fixture::new(&["dir/sub/a.txt"]);
        f.ide.files.select("dir");
        for into in ["dir", "dir/sub"] {
            f.ide.files.set_expanded("dir", true);
            paste(&mut f, &["dir"], into);
            assert!(notice(&f).contains("into itself"), "{}", notice(&f));
            assert_eq!(all(&f), ["dir", "dir/sub", "dir/sub/a.txt"]);
        }
    }

    fn pair(f: &Fixture, from: &str, to: &str) -> (PathBuf, PathBuf) {
        let root = f.ide.folder.as_ref().unwrap();
        (f.path(from), root.join(to))
    }

    #[test]
    fn a_cancelled_copy_leaves_nothing() {
        let f = Fixture::new(&["dir/1", "dir/2", "dir/3", "z.txt"]);
        let before = all(&f);
        let pairs = [pair(&f, "z.txt", "y.txt"), pair(&f, "dir", "to")];
        let root = f.ide.folder.clone().unwrap();
        let made = root.join(format!("{TEMP}1"));
        let looks = Cell::new(0);
        let cancelled = || {
            let files = fs::read_dir(&made).map_or(0, |all| all.count());
            looks.set(looks.get() + usize::from(files > 0));
            files > 0
        };
        let report = run(&root, &pairs, LIMITS, &cancelled);
        assert_eq!((report.stopped, looks.get()), (true, 1));
        assert_eq!(all(&f), before);
    }

    #[test]
    fn a_large_file_is_left_between_blocks() {
        let f = Fixture::new(&[]);
        fs::write(f.path("big"), vec![1; BLOCK * 3]).unwrap();
        let root = f.ide.folder.clone().unwrap();
        let temp = root.join(format!("{TEMP}0"));
        let cancelled = || fs::metadata(&temp).is_ok_and(|m| m.len() > 0);
        let report = run(&root, &[pair(&f, "big", "to")], LIMITS, &cancelled);
        assert!(report.stopped);
        assert_eq!(all(&f), ["big"]);
    }

    #[test]
    fn too_much_is_removed_again() {
        let f = Fixture::new(&["dir/1", "dir/2", "z.txt"]);
        let before = all(&f);
        let root = f.ide.folder.clone().unwrap();
        let pairs = [pair(&f, "z.txt", "y.txt"), pair(&f, "dir", "to")];
        // Four entries of 15 bytes in all.
        for limits in [(3, 15), (4, 14)] {
            let report = run(&root, &pairs, limits, &|| false);
            assert!(report.too_much && !report.stopped);
            assert_eq!(all(&f), before);
        }
        let report = run(&root, &pairs, (4, 15), &|| false);
        assert!(!report.too_much && report.failed.is_empty());
        assert_eq!(all(&f).len(), before.len() + 4);
    }

    #[test]
    fn a_name_taken_in_the_meantime_is_kept() {
        let f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        let root = f.ide.folder.clone().unwrap();
        fs::write(f.path("b.txt"), "other").unwrap();
        let pairs = [pair(&f, "a.txt", "b.txt"), pair(&f, "a.txt", "d.txt")];
        let report = run(&root, &pairs, LIMITS, &|| false);
        assert_eq!(report.failed.len(), 1);
        assert!(report.failed[0].contains("exists"));
        assert_eq!(read(&f, "b.txt"), b"other");
        assert_eq!(all(&f), ["a.txt", "b.txt", "c.txt", "d.txt"]);
    }

    #[test]
    fn a_folder_that_became_a_link_is_not_written_through() {
        let f = Fixture::new(&["a.txt"]);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        let dir = f.ide.folder.as_ref().unwrap().join("dir");
        if !link_dir(&out, &dir) {
            return println!("skipped: no link could be made");
        }
        let pairs = [pair(&f, "a.txt", "dir/a.txt")];
        // The first look is before anything is written.
        let empty = || {
            assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
            false
        };
        assert_eq!(run(&dir, &pairs, LIMITS, &empty).failed.len(), 1);
        empty();
    }

    /// Nobody gets half a folder; the rest is copied.
    #[cfg(windows)]
    #[test]
    fn a_file_that_cannot_be_read_leaves_out_its_folder() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut f = Fixture::new(&["dir/1", "dir/2", "dir/3", "to/x", "z.txt"]);
        let before = all(&f);
        let lock = File::options()
            .read(true)
            .share_mode(0)
            .open(f.path("dir/2"));
        paste(&mut f, &["dir", "z.txt"], "to");
        drop(lock.unwrap());
        assert!(notice(&f).starts_with("Copied z.txt. 1 item could not be copied: dir ("));
        let mut want = before;
        want.push("to/z.txt".to_owned());
        want.sort();
        assert_eq!(all(&f), want);
    }

    #[test]
    fn follow_mode_leaves_a_paste_and_a_move_alone() {
        // More files than follow mode reads of one batch or remembers.
        let many: Vec<_> = (0..300).map(|i| format!("dir/f{i}.txt")).collect();
        let mut files = vec!["a.txt", "dir/b.txt", "to/x", "other/y"];
        files.extend(many.iter().map(String::as_str));
        let mut f = Fixture::new(&files);
        f.ide.follow.forced = Some(true);
        until(&mut f.ide, false, |s| s.file_list.has("").is_some());
        sync(&mut f.ide, false);
        let listed = |f: &Fixture| {
            let all = f.ide.follow.session().iter();
            all.map(|c| name(&c.path)).collect::<Vec<_>>()
        };
        f.ide.follow.clear_session();
        paste(&mut f, &["a.txt", "dir"], "to");
        sync(&mut f.ide, false);
        assert_eq!(listed(&f), [""; 0]);
        // Not below what was pasted.
        f.ide.ask_move("dir", "other");
        f.answer("openide.move.confirm");
        f.ide.ask_move("a.txt", "other");
        f.answer("openide.move.confirm");
        sync(&mut f.ide, false);
        assert_eq!(listed(&f), [""; 0]);
        assert_eq!(all(&f).iter().filter(|n| n.contains("b.txt")).count(), 2);
    }

    /// Else undoing the agent's change would delete the user's file.
    #[test]
    fn an_agents_change_to_a_pasted_or_moved_file_is_not_a_new_file() {
        for moved in [false, true] {
            let mut f = Fixture::new(&["dir/b.txt", "to/x"]);
            f.ide.follow.forced = Some(true);
            until(&mut f.ide, false, |s| s.file_list.has("").is_some());
            if moved {
                f.ide.ask_move("dir", "to");
                f.answer("openide.move.confirm");
            } else {
                paste(&mut f, &["dir"], "to");
            }
            let id = "to/dir/b.txt";
            until(&mut f.ide, false, |s| s.file_list.has(id) == Some(true));
            sync(&mut f.ide, false);
            // As if some seconds had passed.
            f.ide.follow = f.ide.follow.restarted();
            fs::write(f.path(id), "agent\n").unwrap();
            until(&mut f.ide, false, |s| !s.follow.session().is_empty());
            assert_ne!(f.ide.follow.session()[0].origin, Origin::New);
        }
    }

    #[test]
    fn a_rename_onto_what_just_came_up_is_refused() {
        let f = Fixture::new(&["a.txt", "b.txt", "dir/x"]);
        let root = f.ide.folder.clone().unwrap();
        fs::write(f.path("b.txt"), "other").unwrap();
        fs::create_dir(f.path("empty")).unwrap();
        let before = all(&f);
        for from in ["a.txt", "dir"] {
            for to in ["b.txt", "empty"] {
                let e = rename_new(&root.join(from), &root.join(to)).unwrap_err();
                assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{from} {to}");
                assert_eq!(all(&f), before);
            }
        }
        assert_eq!(
            (read(&f, "a.txt"), read(&f, "b.txt")),
            (b"text\n".into(), b"other".into())
        );
        // Also a path that is too long for Windows' older functions.
        let deep = root.join("d".repeat(200)).join("e".repeat(200));
        fs::create_dir_all(&deep).unwrap();
        rename_new(&root.join("a.txt"), &deep.join("a.txt")).unwrap();
        rename_new(&deep, &root.join("deep")).unwrap();
        assert_eq!(read(&f, "deep/a.txt"), b"text\n");
    }

    /// If each entry tried the names of those before it, this would take 125,000 tries.
    #[test]
    fn many_entries_do_not_wait_for_each_other() {
        let tries = Cell::new(0);
        let dir = tempfile::tempdir().unwrap();
        let mut next = 0;
        for _ in 0..50 {
            let make = |p: &Path| {
                tries.set(tries.get() + 1);
                fs::create_dir(p)
            };
            new_temp(dir.path(), &mut next, make).unwrap();
        }
        assert_eq!(tries.get(), 50);

        let mut f = Fixture::new(&["to/x"]);
        fs::create_dir(f.path("from")).unwrap();
        let from: Vec<_> = (0..500).map(|i| f.path(&format!("from/{i}"))).collect();
        for path in &from {
            fs::write(path, "x").unwrap();
        }
        let tries = || crate::bulk::TRIES.load(std::sync::atomic::Ordering::Relaxed);
        let before = tries();
        paste_paths(&mut f, from, "to");
        assert_eq!(notice(&f), "Copied 500 items.");
        // Other tests that run now have some of them.
        assert!(tries() - before < 50_000);
    }

    #[test]
    fn a_folders_name_has_no_ending() {
        assert_eq!(copy_name("v1.2", true, |_| false), "v1.2 copy");
        let mut f = Fixture::new(&["v1.2/a.txt"]);
        paste(&mut f, &["v1.2"], "");
        paste(&mut f, &["v1.2"], "");
        assert!(f.path("v1.2 copy/a.txt").exists() && f.path("v1.2 copy 2/a.txt").exists());
    }

    #[cfg(windows)]
    #[test]
    fn names_windows_reads_as_others_are_left_out() {
        let mut f = Fixture::new(&["dir/a.txt", "to/x"]);
        // As a program that knows no such rules makes them.
        let dir = format!(r"\\?\{}\dir", f.ide.folder.as_ref().unwrap().display());
        let odd = |name| PathBuf::from(format!(r"{dir}\{name}"));
        fs::write(odd("nul"), "x").unwrap();
        fs::create_dir(odd("x.")).unwrap();
        paste(&mut f, &["dir"], "to");
        assert_eq!(
            notice(&f),
            "Copied dir. Left out, as Windows does not take the name: nul, x.."
        );
        assert_eq!(fs::read_dir(f.path("to/dir")).unwrap().count(), 1);
        // One that was chosen itself does not keep the others from being copied.
        let from = vec![odd("nul"), f.path("dir/a.txt")];
        paste_paths(&mut f, from, "to");
        assert_eq!(
            notice(&f),
            "Copied a.txt. 1 item could not be copied: nul (invalid file name)."
        );
        fs::remove_file(odd("nul")).unwrap();
        fs::remove_dir(odd("x.")).unwrap();
    }

    #[test]
    fn a_cancel_in_the_last_step_keeps_what_is_in_place() {
        let f = Fixture::new(&["a.txt", "b.txt"]);
        let root = f.ide.folder.clone().unwrap();
        let pairs = [pair(&f, "a.txt", "1"), pair(&f, "b.txt", "2")];
        let first = root.join("1");
        let report = run(&root, &pairs, LIMITS, &|| first.exists());
        assert_eq!(report.told(), "Copied 1. Copying was stopped.");
        assert_eq!(all(&f), ["1", "a.txt", "b.txt"]);
    }

    #[test]
    fn a_copy_that_was_done_already_is_not_called_stopped() {
        let mut f = Fixture::new(&["a.txt"]);
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        f.ide.paste_entries(vec![f.path("a.txt")]);
        let start = Instant::now();
        while !f.ide.copying.as_ref().unwrap().thread.is_finished() {
            assert!(start.elapsed().as_secs() < 30);
            std::thread::yield_now();
        }
        f.ide.open_folder(other);
        assert_eq!(notice(&f), "Copied a copy.txt.");
    }

    /// The watcher's news of the deletion comes only after the job.
    #[test]
    fn what_the_user_did_before_a_long_copy_stays_the_users() {
        for own in [true, false] {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            f.ide.follow.forced = Some(true);
            until(&mut f.ide, false, |s| s.file_list.has("").is_some());
            let path = f.ide.folder.as_ref().unwrap().join("a.txt");
            let eol = crate::doc::Eol::Lf;
            f.ide.follow.learn(&path, "text\n", eol, true);
            // One second before the job began, or so long that it is no longer about this.
            let ago = Duration::from_secs(if own { 11 } else { 14 });
            f.ide.follow.own_since(&path, ago);
            f.ide.paste_entries(vec![f.path("b.txt")]);
            f.ide.copying.as_mut().unwrap().began -= Duration::from_secs(10);
            fs::remove_file(&path).unwrap();
            finish(&mut f);
            sync(&mut f.ide, false);
            assert_eq!(f.ide.follow.session().is_empty(), own);
        }
    }

    #[test]
    fn copying_puts_the_selected_path_on_the_clipboard() {
        let mut f = Fixture::new(&["dir/a.txt"]);
        f.run("filesExplorer.copy");
        assert!(f.ide.effects.is_empty());
        f.ide.files.select("dir");
        f.run("filesExplorer.copy");
        f.run("filesExplorer.paste");
        let dir = f.ide.folder.as_ref().unwrap().join("dir");
        assert_eq!(f.ide.effects, [Effect::CopyFile(dir), Effect::PasteFiles]);
    }

    /// A job that does not end before it is told to.
    fn endless(f: &mut Fixture) {
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let (tx, done) = channel();
        let thread = std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            drop(tx);
        });
        f.ide.copying = Some(CopyJob {
            to: Vec::new(),
            refused: Vec::new(),
            began: Instant::now(),
            done,
            cancel,
            thread,
        });
    }

    #[test]
    fn one_job_at_a_time() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        f.ide.files.select("a.txt");
        f.run("deleteFile");
        endless(&mut f);
        f.answer("openide.delete.confirm");
        assert!(f.ide.effects.is_empty() && f.ide.notice.take().unwrap() == BUSY);
        f.ide.copying = None;
        f.ide.ask_move("a.txt", "dir");
        endless(&mut f);
        assert!(f.ide.writing() && !f.ide.unfinished());
        f.answer("openide.move.confirm");
        assert!(f.path("a.txt").exists() && f.ide.notice.take().unwrap() == BUSY);
        for id in ["renameFile", "deleteFile", "explorer.newFolder"] {
            f.run(id);
            assert_eq!(f.ide.notice.take().unwrap(), BUSY, "{id}");
            assert!(!f.asks() && f.ide.files.editing().is_none(), "{id}");
        }
        f.ide.ask_move("a.txt", "dir");
        assert!(!f.asks() && f.ide.notice.take().unwrap() == BUSY);
        f.ide.paste_entries(vec![f.path("a.txt")]);
        assert_eq!(f.ide.notice.take().unwrap(), BUSY);
        f.ide.rename("a.txt", "c.txt");
        assert!(f.path("a.txt").exists());
        // Saving goes on.
        f.open("a.txt");
        f.edit();
        f.ide.save_active();
        assert_eq!(read(&f, "a.txt"), b"new text\n");
    }

    #[test]
    fn nothing_starts_while_a_replace_runs() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        f.ide.search.query = rune::TextEdit::new("text");
        f.ide.search.replace = rune::TextEdit::new("pin");
        f.run("openide.search.run");
        until(&mut f.ide, false, |s| !s.search.running());
        f.ide.ask_move("a.txt", "dir");
        let Overlay::Confirm(question) = std::mem::replace(&mut f.ide.overlay, Overlay::None)
        else {
            panic!("no question")
        };
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        assert!(f.ide.unfinished());
        f.ide.overlay = Overlay::Confirm(question);
        f.answer("openide.move.confirm");
        assert_eq!(f.ide.notice.take().unwrap(), BUSY);
        f.run("explorer.newFolder");
        assert!(f.ide.files.editing().is_none() && f.ide.notice.take().unwrap() == BUSY);
        f.ide.ask_move("a.txt", "dir");
        assert!(!f.asks() && f.ide.notice.take().unwrap() == BUSY);
        f.ide.paste_entries(vec![f.path("a.txt")]);
        assert!(f.ide.copying.is_none() && f.ide.notice.take().unwrap() == BUSY);
        finish(&mut f);
        assert_eq!(all(&f), ["a.txt", "dir", "dir/b.txt"]);
    }

    #[test]
    fn another_folder_and_closing_the_window_end_a_copy() {
        let mut f = Fixture::new(&["a.txt"]);
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        endless(&mut f);
        f.ide.open_folder(f.dir.path().join("missing"));
        assert!(f.ide.writing()); // nothing was opened
        f.ide.open_folder(other);
        assert!(f.ide.copying.is_none() && !f.ide.writing());
        assert!(notice(&f).contains("Copying was stopped"));
        endless(&mut f);
        let answer = on_close_request(&mut f.ide, &mut rune::Tx::default());
        assert!(matches!(answer, rune::CloseResponse::Close) && !f.ide.writing());
    }
}
