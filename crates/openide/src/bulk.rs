//! Changes to many files at once, made for the user on a thread of their own.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread::JoinHandle;
use std::time::Instant;

use openide_agent::config::AutoSave;
/// Also for the old file, until the new one is in its place. `Watch` passes over them.
pub use openide_agent::workspace::TEMP;
use openide_agent::workspace::Workspace;

use crate::agent_panel::visible;
use crate::app::{Confirm, EDITOR, Effect, Ide, Overlay, name};
use crate::doc::{Eol, MAX_LEN, normalise};
use crate::ext;
use crate::file_ops::rename_new;
#[cfg(windows)]
use crate::file_ops::wide;
use crate::follow::text_hash;
use crate::lsp::transport::short;
use crate::save::same_file;
use crate::search::{Hit, Matcher, Stamp};
use crate::text_pos::{Change, Unit, apply, apply_exact};

const MAX_FILES: usize = 2_000;
/// What `bulk_edit` is told for a new name of a symbol: all files are changed or none.
pub const RENAME: &str = "Rename";
pub const BUSY: &str = "Still writing files. Try again in a moment.";
pub const COMMITTING: &str = "Git is still committing. Try again in a moment.";

pub struct FileEdit {
    pub path: PathBuf,
    /// What the file must still have.
    pub stamp: Stamp,
    /// What an unsaved document must still hold.
    pub buffer: Option<String>,
    pub changes: Vec<Change>,
    pub unit: Unit,
    /// If set, each change is for a match of this, in bytes, and its `new` is what the user typed.
    /// `$1` in that is filled in as the change is made, and a match that is gone is passed over.
    /// If not, each place must be in the text exactly.
    pub matcher: Option<Matcher>,
}

/// The job that runs, and the one the user is asked about.
#[derive(Default)]
pub struct Bulk {
    /// With how many places.
    pub asked: Option<(Vec<FileEdit>, usize)>,
    /// "Replace": what the last job was started for.
    what: &'static str,
    /// The name that the user typed, for the question of a `RENAME`. A server may put in more.
    pub new_name: String,
    /// A `RENAME` that the user has agreed to, while its files are looked at.
    checking: Option<Receiver<Checked>>,
    job: Option<Job>,
}

/// The edits, and the file that cannot be changed if there is one.
type Checked = (Vec<FileEdit>, Option<(PathBuf, Left)>);

struct Job {
    done: Receiver<(PathBuf, Outcome, Vec<String>)>,
    thread: JoinHandle<()>,
    cancel: Arc<AtomicBool>,
    began: Instant,
    tally: Tally,
}

type Outcome = Result<Written, Left>;

/// A file as it is now, with `\n` line endings.
struct Written {
    /// The real path.
    path: PathBuf,
    text: String,
    hash: u64,
    eol: Eol,
    places: usize,
    skipped: usize,
}

/// Why a file was left as it was.
pub enum Left {
    Changed,
    Failed(String),
    /// It was not: the writing broke off.
    Damaged(String),
}

#[derive(Default)]
struct Tally {
    places: usize,
    files: usize,
    /// How many of `files` were changed in the editor only.
    unsaved: usize,
    /// Places whose text was another by now.
    skipped: usize,
    /// With `follow::text_hash` of what was written.
    written: Vec<(PathBuf, u64)>,
    changed: Vec<String>,
    failed: Vec<String>,
    damaged: Vec<String>,
}

impl Tally {
    fn left(&mut self, file: String, why: Left) {
        match why {
            Left::Changed => self.changed.push(file),
            Left::Failed(why) => self.failed.push(format!("{file} ({})", visible(&why))),
            Left::Damaged(why) => self.damaged.push(format!("{file} ({})", visible(&why))),
        }
    }

    fn report(&self, what: &str) -> String {
        let mut out = if self.places > 0 {
            let (places, files) = (count(self.places, "place"), count(self.files, "file"));
            let unsaved = match self.unsaved {
                0 => String::new(),
                n if n == self.files => ", not saved yet".to_owned(),
                n => format!(", {n} of them not saved yet"),
            };
            format!("{what}d {places} in {files}{unsaved}.")
        } else {
            format!("Nothing was {}d.", what.to_lowercase())
        };
        if !self.damaged.is_empty() {
            let files = count(self.damaged.len(), "file");
            // All of them: there is no other copy of the old text.
            out += &format!(" {files} may be damaged now: {}.", self.damaged.join(", "));
        }
        if self.skipped > 0 {
            let places = were(self.skipped, "place");
            out += &format!(" {places} passed over because the text there changed.");
        }
        if !self.changed.is_empty() {
            let files = were(self.changed.len(), "file");
            let they = if self.changed.len() == 1 {
                "it"
            } else {
                "they"
            };
            let names = list(&self.changed);
            out += &format!(" {files} left alone because {they} changed: {names}.");
        }
        if self.skipped > 0 || !self.changed.is_empty() {
            out += match what {
                RENAME => " The old name is still there.",
                _ => " Search again.",
            };
        }
        if !self.failed.is_empty() {
            let files = count(self.failed.len(), "file");
            out += &format!(" {files} could not be changed: {}.", list(&self.failed));
        }
        out
    }
}

/// "1 file", "2 files".
pub fn count(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

fn were(n: usize, one: &str) -> String {
    format!("{} {}", count(n, one), if n == 1 { "was" } else { "were" })
}

/// The first three.
pub fn list(names: &[String]) -> String {
    let shown = names[..names.len().min(3)].join(", ");
    match names.len() {
        n @ 4.. => format!("{shown} and {} more", n - 3),
        _ => shown,
    }
}

pub fn stamp_of(path: &Path) -> io::Result<Stamp> {
    fs::metadata(path).map(|meta| stamp_in(&meta))
}

pub fn stamp_in(meta: &fs::Metadata) -> Stamp {
    (meta.modified().ok(), meta.len())
}

/// Makes a file or folder in `dir` that does not have its name yet. `next` is the first number to
/// try, and then the one after: whoever makes many must not try all those before each time.
pub fn new_temp<T>(
    dir: &Path,
    next: &mut usize,
    make: impl Fn(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    loop {
        #[cfg(test)]
        TRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = dir.join(format!("{TEMP}{next}"));
        *next += 1;
        match make(&temp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            made => return Ok((temp, made?)),
        }
    }
}

/// How often `new_temp` tried a name, in all tests.
#[cfg(test)]
pub static TRIES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// What `write_whole` asks of the system. Tests stand in for it.
pub struct System {
    /// Gives the empty file `temp` the rights of `path`, and later the new file those of the backup.
    pub copy_rights: fn(path: &Path, temp: &Path) -> io::Result<()>,
    /// Has `temp` take the place of `path`, which becomes `backup`.
    pub replace: fn(path: &Path, temp: &Path, backup: &Path) -> io::Result<()>,
    pub fill: fn(&mut File, &[u8]) -> io::Result<()>,
    pub remove: fn(&Path) -> io::Result<()>,
}

pub const SYSTEM: System = System {
    copy_rights,
    replace,
    fill: |file, bytes| file.write_all(bytes),
    remove: |path| fs::remove_file(path),
};

/// What a file that stays holds.
const ALL: &str = "a copy";
const PART: &str = "an incomplete copy";

impl System {
    /// Again, because a virus scanner may hold the file for a moment.
    fn remove(&self, path: &Path) -> io::Result<()> {
        (self.remove)(path).or_else(|_| (self.remove)(path))
    }

    /// Removes `temp`, which holds `what` of `path`, or adds to `kept` that it stays.
    fn discard(&self, temp: &Path, what: &str, path: &Path, kept: &mut Vec<String>) {
        if self.remove(temp).is_err() && !gone(temp) {
            kept.push(stays(&format!("OpenIDE left {what} of"), path, "at", temp));
        }
    }

    /// Writes over what the file holds. An error is a `Damaged` if some of that may be gone.
    fn write_here(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let mut file = File::create(path)?;
        (self.fill)(&mut file, bytes).map_err(|e| io::Error::other(Damaged(e)))
    }
}

fn stays(what: &str, path: &Path, is: &str, at: &Path) -> String {
    let at = at.display().to_string();
    format!("{what} {} {is} {}.", visible(&name(path)), visible(&at))
}

#[derive(Debug)]
enum Whole {
    Done,
    /// The file no longer has the stamp. Nothing changed.
    Changed,
    /// The system does not let another file take its place. The file is as it was.
    Refused,
}

#[derive(Debug)]
struct Damaged(io::Error);

impl std::error::Error for Damaged {}

impl fmt::Display for Damaged {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}, and it may be damaged now", self.0)
    }
}

/// Why the writing of a file broke off, if that is what the error is about.
pub fn damage(e: &io::Error) -> Option<&io::Error> {
    e.get_ref()?.downcast_ref::<Damaged>().map(|d| &d.0)
}

/// Whether a file with the same rights in the same folder can be deleted, and this one replaced.
#[cfg(windows)]
fn can_go(path: &Path) -> bool {
    const DELETE: u32 = 0x10000;
    let mut options = File::options();
    std::os::windows::fs::OpenOptionsExt::access_mode(&mut options, DELETE);
    options.open(path).is_ok()
}

fn gone(path: &Path) -> bool {
    let meta = path.symlink_metadata();
    meta.is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

/// A name for the old file, made from that of the new one, which nobody else has meanwhile. Not one
/// that is there: what a crash left may be the only copy of a file.
fn free_name(temp: &Path) -> io::Result<PathBuf> {
    for n in 0.. {
        let mut name = temp.as_os_str().to_owned();
        name.push(format!("-old{n}"));
        let name = PathBuf::from(name);
        match name.symlink_metadata() {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(name),
            Err(e) => return Err(e),
        }
    }
    Err(io::ErrorKind::AlreadyExists.into())
}

/// Puts `bytes` in place of what the file holds: all of them, or on any failure none. The file keeps
/// its rights, its creation time and on Windows its alternate data streams.
///
/// What stays beside it and the user must know of goes into `kept`, whatever this returns.
// shortcut: other hard links to the file keep the old text.
fn write_whole(
    system: &System,
    path: &Path,
    bytes: &[u8],
    stamp: Stamp,
    kept: &mut Vec<String>,
) -> io::Result<Whole> {
    // Else a copy with these rights would stay after each save.
    #[cfg(windows)]
    if !can_go(path) {
        return Ok(Whole::Refused);
    }
    let dir = path.parent().unwrap_or(Path::new(""));
    let mut options = File::options();
    options.write(true).create_new(true);
    // Nobody reads it before it is whole.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    let (temp, mut file) = new_temp(dir, &mut 0, |p| options.open(p))?;
    // Before anything is in it: those of the folder may be wider.
    if (system.copy_rights)(path, &temp).is_err() {
        drop(file);
        system.discard(&temp, PART, path, kept);
        return Ok(Whole::Refused);
    }
    // Else a power cut could leave an empty file in the place of a good one.
    let written = (system.fill)(&mut file, bytes).and_then(|()| file.sync_all());
    drop(file);
    let what = if written.is_ok() { ALL } else { PART };
    // As late as can be: what another program writes from here on is lost.
    let ready = written.and_then(|()| match stamp_of(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(io::Error::new(e.kind(), "the file is gone"))
        }
        now => Ok(now? == stamp),
    });
    if !matches!(ready, Ok(true)) {
        // The file was not touched.
        system.discard(&temp, what, path, kept);
        return ready.map(|_| Whole::Changed);
    }
    let Ok(backup) = free_name(&temp) else {
        system.discard(&temp, ALL, path, kept);
        return Ok(Whole::Refused);
    };
    let done = (system.replace)(path, &temp, &backup);
    after_replace(system, path, &temp, &backup, bytes, done, kept)
}

/// Clears up after `System::replace`, by the state it left. Only here is it known whether `temp` and
/// `backup` may go.
fn after_replace(
    system: &System,
    path: &Path,
    temp: &Path,
    backup: &Path,
    bytes: &[u8],
    done: io::Result<()>,
    kept: &mut Vec<String>,
) -> io::Result<Whole> {
    /// The old file has the name of the backup, and the new one still its own.
    const UNABLE_TO_MOVE_REPLACEMENT_2: i32 = 1177;
    // Windows adds what the folder gives now, which a file that was moved there does not have.
    // shortcut: until this is done the wider rights hold for an instant; put the new file in place by
    // another way than `ReplaceFileW` if that ever matters.
    let restore = |kept: &mut Vec<String>| {
        if cfg!(windows)
            && let Err(e) = (system.copy_rights)(backup, path)
        {
            let (name, path) = (visible(&name(path)), visible(&path.display().to_string()));
            kept.push(format!(
                "The rights of {name} could not be kept ({e}): \
                 those of its folder may hold too for {path}."
            ));
        }
    };
    let Err(why) = done else {
        restore(kept);
        // The save is done, and is not to be reported for this.
        system.remove(backup).ok();
        return Ok(Whole::Done);
    };
    let moved = !gone(backup);
    // Never over what another program put there meanwhile.
    if moved && rename_new(backup, path).is_ok() {
        system.discard(temp, ALL, path, kept);
        return Ok(Whole::Refused);
    }
    if moved && fs::read(path).is_ok_and(|now| now == bytes) {
        restore(kept);
        system.remove(backup).ok();
        system.discard(temp, ALL, path, kept);
        return Ok(Whole::Done);
    }
    // After any other error both files have kept their names.
    let halfway = why.raw_os_error() == Some(UNABLE_TO_MOVE_REPLACEMENT_2);
    if !moved && !halfway && path.symlink_metadata().is_ok() {
        system.discard(temp, ALL, path, kept);
        return Ok(Whole::Refused);
    }
    // Not known to be whole under its name: nothing may delete these.
    if moved {
        kept.push(stays("The old text of", path, "is now in", backup));
    }
    if !gone(temp) {
        kept.push(stays("The new text of", path, "is in", temp));
    }
    Err(io::Error::other(format!(
        "it could not be replaced ({why})"
    )))
}

#[cfg(windows)]
fn replace(path: &Path, temp: &Path, backup: &Path) -> io::Result<()> {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    unsafe extern "system" {
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *mut c_void,
            reserved: *mut c_void,
        ) -> i32;
    }
    let (path, temp, backup) = (wide(path), wide(temp), wide(backup));
    // With a backup, or Windows gives the old file a name of its own meanwhile. No flags: those that
    // there are let it go on without keeping the rights.
    // SAFETY: the names end with a zero and outlive the call, and the rest may be null.
    match unsafe {
        let (path, temp, backup) = (path.as_ptr(), temp.as_ptr(), backup.as_ptr());
        ReplaceFileW(path, temp, backup, 0, null_mut(), null_mut())
    } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

// shortcut: only the permissions stay, which `copy_rights` has set; copy the owner and the extended
// attributes when these systems are supported.
#[cfg(not(windows))]
fn replace(path: &Path, temp: &Path, _: &Path) -> io::Result<()> {
    fs::rename(temp, path)
}

#[cfg(windows)]
const DACL: u32 = 4;

/// The security descriptor of a file, with its rights only.
#[cfg(windows)]
fn rights_of(path: &Path) -> io::Result<Vec<u32>> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetFileSecurityW(
            file: *const u16,
            what: u32,
            into: *mut u32,
            len: u32,
            needed: *mut u32,
        ) -> i32;
    }
    let path = wide(path);
    let mut len = 0;
    // SAFETY: the name ends with a zero and outlives the calls. The first call only gives the length;
    // the buffer of the second has at least that, aligned as a security descriptor has to be.
    unsafe {
        GetFileSecurityW(path.as_ptr(), DACL, std::ptr::null_mut(), 0, &mut len);
        let mut rights = vec![0u32; len.div_ceil(4) as usize];
        if len > 0 && GetFileSecurityW(path.as_ptr(), DACL, rights.as_mut_ptr(), len, &mut len) != 0
        {
            return Ok(rights);
        }
    }
    Err(io::Error::last_os_error())
}

#[cfg(windows)]
fn copy_rights(path: &Path, temp: &Path) -> io::Result<()> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn SetFileSecurityW(file: *const u16, what: u32, from: *const u32) -> i32;
    }
    const AUTO_INHERITED: u32 = 0x400 << 16;
    const AUTO_INHERIT_REQ: u32 = 0x100 << 16;
    let mut rights = rights_of(path)?;
    // The marks are the upper half of the first number. Windows drops the one without the other.
    if rights[0] & AUTO_INHERITED != 0 {
        rights[0] |= AUTO_INHERIT_REQ;
    }
    let temp = wide(temp);
    // SAFETY: the name ends with a zero, and it and the descriptor, which is whole, outlive the call.
    match unsafe { SetFileSecurityW(temp.as_ptr(), DACL, rights.as_ptr()) } {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(not(windows))]
fn copy_rights(path: &Path, temp: &Path) -> io::Result<()> {
    fs::set_permissions(temp, fs::metadata(path)?.permissions())
}

/// `write_whole`, or in place if the system does not let another file take this one's. False, and
/// nothing changed, if the file no longer has `stamp`.
fn write_over(
    system: &System,
    path: &Path,
    bytes: &[u8],
    stamp: Stamp,
    kept: &mut Vec<String>,
) -> io::Result<bool> {
    match write_whole(system, path, bytes, stamp, kept) {
        Ok(Whole::Done) => return Ok(true),
        Ok(Whole::Changed) => return Ok(false),
        // A program holds it, or its rights could not be kept.
        Ok(Whole::Refused) => {}
        // The folder takes no new file. Not for other errors: on a full disk this would leave half
        // a file.
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
        Err(e) => return Err(e),
    }
    if stamp_of(path)? != stamp {
        return Ok(false);
    }
    system.write_here(path, bytes).map(|()| true)
}

/// Writes a document. Not over a file that lost `stamp`, if one is given; one that is not there is
/// made. Whole or not at all where that is possible without taking anything from the file. `kept`: see
/// `write_whole`.
pub fn write_doc(
    system: &System,
    path: &Path,
    bytes: &[u8],
    stamp: Option<Stamp>,
    kept: &mut Vec<String>,
) -> io::Result<()> {
    let now = match stamp_of(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return system.write_here(path, bytes),
        now => now?,
    };
    let same = stamp.is_none_or(|s| s == now);
    if same && must_stay(path)? {
        return system.write_here(path, bytes);
    }
    // To replace a file takes no right to write it, so this asks for it.
    if same {
        File::options().write(true).open(path)?;
    }
    match same && write_over(system, path, bytes, now, kept)? {
        true => Ok(()),
        false => Err(io::Error::other("it changed on disk just now")),
    }
}

/// Whether another file in its place would not be the same: a link, one of several hard links, or
/// a file with attributes that a new one does not have.
fn must_stay(path: &Path) -> io::Result<bool> {
    let meta = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        // Archive, normal and not indexed say nothing about the file. All others stay: read-only,
        // hidden, system, compressed, encrypted, links and what cloud drives use.
        const PLAIN: u32 = 0x20 | 0x80 | 0x2000;
        if meta.file_attributes() & !PLAIN != 0 {
            return Ok(true);
        }
        unsafe extern "system" {
            fn GetFileInformationByHandle(file: *mut std::ffi::c_void, info: *mut [u32; 13])
            -> i32;
        }
        let file = File::open(path)?;
        let mut info = [0; 13];
        // SAFETY: the handle is open during the call, and `BY_HANDLE_FILE_INFORMATION` is 13 `u32`.
        let known = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0;
        let links = info[10];
        Ok(!known || links > 1)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(meta.is_symlink() || meta.nlink() > 1 || meta.permissions().readonly())
    }
}

/// The text with the changes made, how many those are, and how many were passed over.
pub fn change(text: &str, edit: &FileEdit) -> Result<(String, usize, usize), Left> {
    let made: Vec<Change>;
    let changes = match &edit.matcher {
        None => &edit.changes,
        Some(matcher) => {
            let lines: Vec<_> = text.split('\n').collect();
            let filled = edit.changes.iter().filter_map(|c| {
                let hit = Hit {
                    line: c.start.line,
                    start: c.start.col,
                    end: c.end.col,
                };
                let new = matcher.replacement(lines.get(hit.line)?, &hit, &c.new)?;
                Some(Change { new, ..*c })
            });
            made = filled.collect();
            &made
        }
    };
    if changes.is_empty() {
        return Err(Left::Changed);
    }
    let make = if edit.matcher.is_some() {
        apply
    } else {
        apply_exact
    };
    let new = make(text, changes, edit.unit).map_err(|e| Left::Failed(e.to_owned()))?;
    if new.len() as u64 > MAX_LEN {
        return Err(Left::Failed("it would be larger than 5 MB".to_owned()));
    }
    Ok((new, changes.len(), edit.changes.len() - changes.len()))
}

fn failed(e: io::Error) -> Left {
    match damage(&e) {
        Some(why) => Left::Damaged(why.to_string()),
        None => Left::Failed(e.to_string()),
    }
}

/// The real path of a file, and what `change` makes of it. Fails if the file may not be written.
fn change_read(ws: &Workspace, edit: &FileEdit) -> Result<(PathBuf, (String, usize, usize)), Left> {
    let path = ws.resolve(&edit.path.to_string_lossy()).map_err(|e| {
        let entry = edit.path.symlink_metadata();
        match entry.is_err_and(|e| e.kind() == io::ErrorKind::NotFound) {
            true => Left::Changed,
            false => Left::Failed(e),
        }
    })?;
    if stamp_of(&path).map_err(failed)? != edit.stamp {
        return Err(Left::Changed);
    }
    if (fs::metadata(&path).map_err(failed)?.permissions()).readonly() {
        return Err(Left::Failed("it is read-only".to_owned()));
    }
    // The replacing below needs no right to write the file itself, so this asks for it.
    File::options().write(true).open(&path).map_err(failed)?;
    let bytes = fs::read(&path).map_err(failed)?;
    let text = String::from_utf8(bytes).map_err(|_| Left::Changed)?;
    // A server that reads the file itself may take the mark off, and count that line without it.
    let on_first = |c: &Change| c.start.line == 0;
    let by_server = edit.matcher.is_none() && edit.buffer.is_none();
    if by_server && text.starts_with('\u{feff}') && edit.changes.iter().any(on_first) {
        let why =
            "it begins with a byte order mark, so the places in its first line are not certain";
        return Err(Left::Failed(why.to_owned()));
    }
    Ok((path, change(&text, edit)?))
}

fn change_file(
    system: &System,
    ws: &Workspace,
    edit: &FileEdit,
    kept: &mut Vec<String>,
) -> Outcome {
    let (path, (new, places, skipped)) = change_read(ws, edit)?;
    if !write_over(system, &path, new.as_bytes(), edit.stamp, kept).map_err(failed)? {
        return Err(Left::Changed);
    }
    let (text, eol) = normalise(&new);
    Ok(Written {
        path,
        hash: text_hash(&text),
        text,
        eol,
        places,
        skipped,
    })
}

/// Whether a part of `path` below `root` is a link. Goes down from the root, so that nothing is
/// looked at that lies behind one: that may be on another computer.
pub fn is_behind_link(root: &Path, path: &Path) -> bool {
    let mut at = root.to_owned();
    path.strip_prefix(root).is_ok_and(|rest| {
        for part in rest {
            at.push(part);
            match at.symlink_metadata() {
                Ok(meta) if meta.is_symlink() => return true,
                // Nothing is below what is not there.
                Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
                _ => {}
            }
        }
        false
    })
}

/// Whether this file on disk can be changed as the edit says. Changes nothing.
fn check(root: &Path, edit: &FileEdit) -> Result<(), Left> {
    if is_behind_link(root, &edit.path) {
        return Err(Left::Failed("it is behind a link".to_owned()));
    }
    let ws = Workspace::new(root).map_err(failed)?;
    let (real, _) = change_read(&ws, edit)?;
    match same_file(&real, &edit.path) {
        true => Ok(()),
        // Such as `GIT~1`, which was not taken for `.git`.
        false => Err(Left::Failed("it has another name on disk".to_owned())),
    }
}

/// Changes the files one by one. Stops only between two of them.
fn run(
    root: &Path,
    edits: Vec<FileEdit>,
    cancel: &AtomicBool,
    mut done: impl FnMut(PathBuf, Outcome, Vec<String>),
) {
    let ws = Workspace::new(root).map_err(|e| e.to_string());
    for edit in edits {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let mut kept = Vec::new();
        let outcome = match &ws {
            Ok(ws) => change_file(&SYSTEM, ws, &edit, &mut kept),
            Err(e) => Err(Left::Failed(e.clone())),
        };
        done(edit.path, outcome, kept);
    }
}

impl Bulk {
    /// With a job that does not end.
    #[cfg(test)]
    pub fn busy() -> Bulk {
        let (tx, done) = channel();
        std::mem::forget(tx);
        let job = Job {
            done,
            thread: std::thread::spawn(|| {}),
            cancel: Arc::default(),
            began: Instant::now(),
            tally: Tally::default(),
        };
        Bulk {
            job: Some(job),
            ..Bulk::default()
        }
    }

    pub fn running(&self) -> bool {
        self.job.is_some() || self.checking.is_some()
    }

    /// For when the window goes: ends the job after the file it is at, and waits for that.
    pub fn stop(&mut self) {
        self.checking = None;
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Relaxed);
            job.thread.join().ok();
        }
    }
}

impl Ide {
    /// Changes the files for the user, after a question or at once. `what` is a verb that ends in
    /// "e": "Replace". A document with unsaved edits is changed and not saved. What is no longer as
    /// the edit says is left alone, and a notice says so.
    pub fn bulk_edit(&mut self, what: &'static str, edits: Vec<FileEdit>, ask: bool) {
        if self.refuse_writing() {
            return;
        }
        if edits.len() > MAX_FILES {
            self.notice = Some("Too many files to change at once.".to_owned());
            return;
        }
        let Some(first) = edits.iter().find_map(|e| e.changes.first()) else {
            return;
        };
        self.bulk.what = what;
        if !ask {
            return self.start_bulk(edits);
        }
        let mut new = visible(match what {
            RENAME => &self.bulk.new_name,
            _ => &first.new,
        });
        if let Some((cut, _)) = new.char_indices().nth(60) {
            new.truncate(cut);
            new += "...";
        }
        let (mut places, mut files, mut unsaved) = (0, 0, 0);
        let (mut changed, mut named) = (Vec::new(), Vec::new());
        for edit in &edits {
            match self.find_target(edit) {
                Ok(target) => {
                    named.push(visible(&self.tab_id(&edit.path)));
                    places += edit.changes.len();
                    files += 1;
                    unsaved += usize::from(target.is_some());
                }
                Err(_) => changed.push(visible(&self.tab_id(&edit.path))),
            }
        }
        if files == 0 {
            // Nothing to ask about: this only says why.
            return self.start_bulk(edits);
        }
        let (n, files) = (count(places, "place"), count(files, "file"));
        let (with, focus) = match what {
            RENAME => ("to", EDITOR),
            _ => ("with", "search/replace"),
        };
        let mut message = format!("{what} {n} in {files} {with} \"{new}\"?");
        if what == RENAME {
            message += &format!(" Files: {}.", list(&named));
        }
        if !changed.is_empty() {
            let are = if changed.len() == 1 { "is" } else { "are" };
            message += &format!(
                " {} changed since the search and {are} skipped: {}.",
                count(changed.len(), "file"),
                list(&changed)
            );
        }
        let saved = match self.cfg.editor.auto_save {
            AutoSave::Off => "changed but not saved",
            _ => "changed, and saving is left to auto save",
        };
        message += &match unsaved {
            0 => String::new(),
            1 => format!(" 1 open file has unsaved edits: it is {saved}."),
            n => format!(" {n} open files have unsaved edits: they are {saved}."),
        };
        self.overlay = Overlay::Confirm(Confirm {
            message,
            buttons: vec![
                (what, "openide.bulk.confirm"),
                ("Cancel", "openide.confirm.cancel"),
            ],
            focus,
        });
        // On the answer that changes nothing; Rune would take the cross in the corner.
        self.effects
            .push(Effect::Focus("confirm/openide.confirm.cancel"));
        self.bulk.asked = Some((edits, places));
    }

    pub fn confirm_bulk(&mut self) {
        if self.refuse_writing() {
            return;
        }
        if let Some((edits, _)) = self.bulk.asked.take() {
            match self.bulk.what {
                RENAME => self.check_bulk(edits),
                _ => self.start_bulk(edits),
            }
        }
    }

    /// Looks at all the files on a thread before the first is changed.
    fn check_bulk(&mut self, edits: Vec<FileEdit>) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let on_disk = |edit| !matches!(self.find_target(edit), Ok(Some(_)));
        let on_disk: Vec<_> = edits.iter().map(on_disk).collect();
        let (tx, checked) = channel();
        self.bulk.checking = Some(checked);
        let wake = self.wake_handle();
        std::thread::spawn(move || {
            let mut on_disk = edits.iter().zip(on_disk).filter(|(_, on_disk)| *on_disk);
            let bad =
                on_disk.find_map(|(edit, _)| Some((edit.path.clone(), check(&root, edit).err()?)));
            tx.send((edits, bad)).ok();
            wake();
        });
    }

    /// Changes the files if all of them can be, and those in the editor are still as they were.
    fn take_checked(&mut self, (edits, bad): Checked) {
        let gone = |edit: &FileEdit| Some((edit.path.clone(), self.find_target(edit).err()?));
        let Some((path, why)) = bad.or_else(|| edits.iter().find_map(gone)) else {
            return self.start_bulk(edits);
        };
        let why = match why {
            Left::Changed => "it changed".to_owned(),
            Left::Failed(why) | Left::Damaged(why) => short(&why),
        };
        let file = visible(&self.tab_id(&path));
        self.notice = Some(format!("Nothing was renamed because of {file}: {why}."));
    }

    /// The unsaved document to change, or `None` to change the file on disk.
    fn find_target(&self, edit: &FileEdit) -> Result<Option<usize>, Left> {
        let at = self.docs.iter().position(|d| d.path == edit.path);
        let doc = at.map(|i| &self.docs[i]);
        // An edit for unsaved text that is gone does not fit what is on disk.
        if edit.buffer.is_some() && edit.buffer.as_ref() != doc.map(|d| &d.text.text) {
            return Err(Left::Changed);
        }
        match doc {
            Some(doc) if doc.dirty() => match edit.buffer {
                Some(_) => Ok(at),
                None => Err(Left::Changed),
            },
            Some(doc) if (doc.disk_mtime, doc.disk_len) != edit.stamp => Err(Left::Changed),
            _ => Ok(None),
        }
    }

    fn start_bulk(&mut self, edits: Vec<FileEdit>) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let mut tally = Tally::default();
        let mut on_disk = Vec::new();
        for edit in edits {
            let changed = match self.find_target(&edit) {
                Ok(None) => {
                    on_disk.push(edit);
                    continue;
                }
                Ok(Some(i)) => change(&self.docs[i].text.text, &edit).map(|new| (i, new)),
                Err(why) => Err(why),
            };
            match changed {
                Ok((i, (text, places, skipped))) => {
                    let caret = self.docs[i].text.focus;
                    self.docs[i].replace_recorded(text, caret);
                    tally.places += places;
                    tally.files += 1;
                    tally.unsaved += 1;
                    tally.skipped += skipped;
                }
                Err(why) => tally.left(visible(&self.tab_id(&edit.path)), why),
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (stop, wake) = (cancel.clone(), self.wake_handle());
        let (tx, done) = channel();
        let thread = std::thread::spawn(move || {
            run(&root, on_disk, &stop, |path, outcome, kept| {
                tx.send((path, outcome, kept)).ok();
                wake();
            });
            // Closed before the last wake, so that the end is seen.
            drop(tx);
            wake();
        });
        self.bulk.job = Some(Job {
            done,
            thread,
            cancel,
            began: Instant::now(),
            tally,
        });
        let verb = self.bulk.what.trim_end_matches('e');
        self.notice = Some(format!("{verb}ing..."));
    }

    pub fn pump_bulk(&mut self) -> bool {
        if let Some(checked) = &self.bulk.checking {
            let got = checked.try_recv();
            if let Err(TryRecvError::Empty) = got {
                return false;
            }
            self.bulk.checking = None;
            match got {
                Ok(got) => self.take_checked(got),
                Err(_) => {
                    self.notice = Some("Nothing was renamed: an error in OpenIDE.".to_owned());
                }
            }
            return true;
        }
        let Some(mut job) = self.bulk.job.take() else {
            return false;
        };
        loop {
            let got = job.done.try_recv().map(|(path, outcome, mut kept)| {
                self.kept.append(&mut kept);
                (path, outcome)
            });
            match got {
                Ok((_, Ok(file))) => {
                    self.follow.learn(&file.path, &file.text, file.eol, true);
                    job.tally.places += file.places;
                    job.tally.files += 1;
                    job.tally.skipped += file.skipped;
                    job.tally.written.push((file.path, file.hash));
                }
                Ok((path, Err(why))) => {
                    let doc = self.docs.iter_mut().find(|d| same_file(&d.path, &path));
                    if let (Left::Damaged(_), Some(doc)) = (&why, doc) {
                        // Else what is left of the file would be read in place of its text.
                        doc.damaged = true;
                    }
                    job.tally.left(visible(&self.tab_id(&path)), why);
                }
                Err(TryRecvError::Empty) => {
                    self.bulk.job = Some(job);
                    return false;
                }
                Err(TryRecvError::Disconnected) => break,
            }
        }
        self.follow.waited_since(job.began);
        for (path, hash) in &job.tally.written {
            self.follow.own_text(path, Some(*hash));
        }
        self.reload_clean_docs();
        let mut notice = job.tally.report(self.bulk.what);
        if job.thread.join().is_err() {
            notice += " An error in OpenIDE ended this early.";
        }
        self.notice = Some(notice);
        // What it found has moved.
        if self.search.is_current() {
            self.run_search();
        }
        true
    }

    /// Whether a job writes files that were there before, so that a save meanwhile could be lost.
    pub(crate) fn rewriting(&self) -> bool {
        self.bulk.running() || self.scm.writing()
    }

    /// `rewriting`, and says so. For a save.
    pub fn refuse_saving(&mut self) -> bool {
        let busy = self.rewriting();
        if busy {
            self.notice = Some(BUSY.to_owned());
        }
        busy
    }

    /// Whether the app writes files for the user. What the watcher tells waits until it has ended.
    pub fn writing(&self) -> bool {
        self.rewriting() || self.copying.is_some()
    }

    /// `writing`, and says so. For what must not get in the way of a job, or must be known to
    /// follow mode as the user's work before the job has ended.
    pub fn refuse_writing(&mut self) -> bool {
        let busy = self.writing();
        if busy {
            self.notice = Some(BUSY.to_owned());
        }
        busy
    }

    /// Whether a job runs that must not be broken off by closing the window or the folder.
    pub fn unfinished(&self) -> bool {
        self.rewriting() || self.scm.busy.is_some() || self.ext.is_changing()
    }

    /// `unfinished`, and says so.
    pub fn refuse_unfinished(&mut self) -> bool {
        let busy = self.unfinished();
        if busy {
            let what = match self.scm.busy {
                _ if self.rewriting() => BUSY,
                Some(_) => COMMITTING,
                None => ext::view::CHANGING,
            };
            self.notice = Some(what.to_owned());
        }
        busy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, link_dir, sync, until};
    use crate::text_pos::Spot;
    use rune::TextEdit;
    use std::time::Duration;

    /// The folder with these files in it from before it was opened, and follow mode on.
    fn fixture(files: &[(&str, &[u8])]) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        for (name, bytes) in files {
            fs::write(work.join(name), bytes).unwrap();
        }
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        ide.open_folder(work);
        ide.follow.forced = Some(true);
        until(&mut ide, false, |s| s.file_list.has("").is_some());
        Fixture { dir, ide }
    }

    fn search(f: &mut Fixture, query: &str, with: &str) {
        f.ide.search.query = TextEdit::new(query);
        f.ide.search.replace = TextEdit::new(with);
        f.run("openide.search.run");
        until(&mut f.ide, false, |s| !s.search.running());
    }

    fn finish(f: &mut Fixture) {
        until(&mut f.ide, false, |s| !s.writing());
    }

    /// Replace All, and its question answered with yes.
    fn replace_all(f: &mut Fixture) {
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        finish(f);
    }

    fn bytes(f: &Fixture, name: &str) -> Vec<u8> {
        fs::read(f.path(name)).unwrap()
    }

    fn notice(f: &Fixture) -> &str {
        f.ide.notice.as_deref().unwrap()
    }

    /// During the job a file may not open for an instant.
    fn replaced(f: &Fixture, name: &str) -> bool {
        fs::read(f.path(name)).is_ok_and(|b| b == b"pin\n")
    }

    /// Waits until the job has written all of them. Each goes to the disk by itself, which takes a
    /// slow one many seconds.
    fn until_replaced(f: &Fixture, names: &[String]) {
        let start = Instant::now();
        for (n, name) in names.iter().enumerate() {
            while !replaced(f, name) {
                assert!(start.elapsed().as_secs() < 120, "only {n} are replaced");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn no_temp_file(f: &Fixture) {
        let all = fs::read_dir(f.path("")).unwrap().flatten();
        let mut names = all.map(|e| e.file_name().to_string_lossy().into_owned());
        assert_eq!(names.find(|n| n.starts_with(TEMP)), None);
    }

    fn message(f: &Fixture) -> &str {
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question")
        };
        &c.message
    }

    /// Another program has the file open so that no other may take its place, and a lock on it: the
    /// writing in place then breaks off after the old text went.
    #[cfg(windows)]
    #[test]
    fn a_text_whose_file_a_replace_damaged_is_kept() {
        use std::os::windows::fs::OpenOptionsExt;
        let mut f = fixture(&[("a.txt", b"needle\n"), ("b.txt", b"needle\n")]);
        f.open("a.txt");
        search(&mut f, "needle", "pin");
        // Reading and writing are shared, deleting is not.
        let mut shared = File::options();
        shared.read(true).share_mode(3);
        let other = shared.open(f.path("a.txt")).unwrap();
        other.lock_shared().unwrap();
        replace_all(&mut f);
        drop(other);
        assert!(notice(&f).contains("1 file may be damaged now: a.txt"));
        assert_eq!(
            (bytes(&f, "a.txt"), bytes(&f, "b.txt")),
            (vec![], b"pin\n".to_vec())
        );
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.docs[0].text.text, "needle\n");
        assert!(f.ide.docs[0].dirty());
        f.run("workbench.action.files.save");
        f.answer("openide.save.overwrite");
        assert_eq!(bytes(&f, "a.txt"), b"needle\n");
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn replace_all_asks_then_writes() {
        let mut f = fixture(&[("a.txt", b"one needle\n"), ("b.txt", b"needle needle\n")]);
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        assert_eq!(message(&f), "Replace 3 places in 2 files with \"pin\"?");
        assert!(!f.ide.writing());
        f.answer("openide.confirm.cancel");
        assert!(f.ide.bulk.asked.is_none() && !f.ide.writing());
        assert_eq!(bytes(&f, "a.txt"), b"one needle\n");
        assert_eq!(bytes(&f, "b.txt"), b"needle needle\n");

        replace_all(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"one pin\n");
        assert_eq!(bytes(&f, "b.txt"), b"pin pin\n");
        assert_eq!(notice(&f), "Replaced 3 places in 2 files.");
        no_temp_file(&f);
        // The search runs again.
        until(&mut f.ide, false, |s| !s.search.running());
        assert!(f.ide.search.ran.is_some() && f.ide.search.files.is_empty());
    }

    #[test]
    fn each_line_keeps_its_ending() {
        for (text, query, with, want) in [
            ("a x\r\nb x\nc\r\n", "x", "yy", "a yy\r\nb yy\nc\r\n"),
            ("a x\nb x\r\nc x", "x", "yy", "a yy\nb yy\r\nc yy"),
            ("x\r\nx\r\n", "x", "", "\r\n\r\n"),
            ("x\n\nx\n", "x", "yy", "yy\n\nyy\n"),
            ("\u{feff}x a\r\nx", "x", "yy", "\u{feff}yy a\r\nyy"),
            // Several in one line, longer and shorter than what they replace.
            ("x-xx x\u{e9}x\n", "x", "ab", "ab-abab ab\u{e9}ab\n"),
            ("long long,long\r\n", "long", "s", "s s,s\r\n"),
            ("x\ry\rx\n", "x", "z", "z\ry\rz\n"),
        ] {
            for open in [false, true] {
                let mut f = fixture(&[("a.txt", text.as_bytes())]);
                if open {
                    f.open("a.txt");
                }
                search(&mut f, query, with);
                replace_all(&mut f);
                let got = String::from_utf8(bytes(&f, "a.txt")).unwrap();
                assert_eq!(got, want, "{text:?}, open: {open}");
                if open {
                    let doc = &f.ide.docs[0];
                    assert_eq!(doc.text.text, normalise(want).0);
                    assert!(!doc.dirty() && !doc.changed_on_disk());
                }
            }
        }
    }

    #[test]
    fn an_expression_puts_its_groups_in() {
        // Past what is kept of a line to be shown.
        let far = format!("{} k=7\r\n", "\u{e01}".repeat(200));
        let text = format!("n=1, mm=22\r\n{far}");
        let mut f = fixture(&[("a.txt", text.as_bytes()), ("b.txt", text.as_bytes())]);
        f.open("b.txt");
        f.edit();
        f.ide.search.options.regex = true;
        search(&mut f, r"(\w+)=(\d+)", "$2:$1");
        replace_all(&mut f);
        let want = format!("1:n, 22:mm\r\n{}", far.replace("k=7", "7:k"));
        assert_eq!(bytes(&f, "a.txt"), want.as_bytes());
        assert_eq!(bytes(&f, "b.txt"), text.as_bytes());
        let buffer = format!("new {}", normalise(&want).0);
        assert_eq!(f.ide.docs[0].text.text, buffer);
    }

    #[test]
    fn typing_after_the_search_changes_nothing() {
        for unsaved in [false, true] {
            let mut f = fixture(&[("a.txt", b"needle\n"), ("b.txt", b"needle\n")]);
            f.open("a.txt");
            if unsaved {
                f.edit();
            }
            search(&mut f, "needle", "pin");
            f.ide.docs[0].text.set_caret(0);
            f.ide.docs[0].text.insert("needle\n");
            let typed = f.ide.docs[0].text.text.clone();
            f.run("search.action.replaceAll");
            assert_eq!(
                message(&f),
                "Replace 1 place in 1 file with \"pin\"? 1 file changed since the search and is \
                 skipped: a.txt."
            );
            f.answer("openide.bulk.confirm");
            assert_eq!(notice(&f), "Replacing...");
            finish(&mut f);
            assert_eq!(f.ide.docs[0].text.text, typed);
            assert_eq!(bytes(&f, "a.txt"), b"needle\n");
            assert_eq!(bytes(&f, "b.txt"), b"pin\n");
            assert_eq!(
                notice(&f),
                "Replaced 1 place in 1 file. 1 file was left alone because it changed: a.txt. \
                 Search again."
            );
        }
    }

    #[test]
    fn unsaved_text_that_was_searched_is_not_looked_for_on_disk() {
        let mut f = fixture(&[("a.txt", b"needle\nneedle\n")]);
        f.open("a.txt");
        f.edit();
        search(&mut f, "needle", "pin");
        // Closed without saving: what was found is not what the file holds.
        f.ide.remove_tab(0);
        f.run("search.action.replaceAll");
        // There is nothing to ask about.
        assert!(!f.asks());
        finish(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"needle\nneedle\n");
        assert!(notice(&f).starts_with("Nothing was replaced. 1 file was left alone"));
    }

    #[test]
    fn a_file_that_changed_since_is_left_alone() {
        let mut f = fixture(&[
            ("a.txt", b"needle\n"),
            ("b.txt", b"needle\n"),
            ("c.txt", b"needle\n"),
        ]);
        f.open("c.txt");
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        // Of the same length, and one of them open.
        for name in ["b.txt", "c.txt"] {
            fs::write(f.path(name), "NEEDLE\n").unwrap();
        }
        f.answer("openide.bulk.confirm");
        finish(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"pin\n");
        assert_eq!(bytes(&f, "b.txt"), b"NEEDLE\n");
        assert_eq!(bytes(&f, "c.txt"), b"NEEDLE\n");
        assert!(
            notice(&f).ends_with(
                "2 files were left alone because they changed: b.txt, c.txt. Search again."
            ),
            "{}",
            notice(&f)
        );
    }

    /// A program can put a file's time back.
    #[test]
    fn a_place_that_no_longer_matches_is_passed_over() {
        let mut f = fixture(&[("a.txt", b"needle needle\n"), ("b.txt", b"needle\n")]);
        search(&mut f, "needle", "pin");
        for (name, text) in [("a.txt", "noodle needle\n"), ("b.txt", "noodle\n")] {
            let time = fs::metadata(f.path(name)).unwrap().modified().unwrap();
            fs::write(f.path(name), text).unwrap();
            let file = File::options().write(true).open(f.path(name)).unwrap();
            file.set_modified(time).unwrap();
        }
        replace_all(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"noodle pin\n");
        assert_eq!(bytes(&f, "b.txt"), b"noodle\n");
        assert_eq!(
            notice(&f),
            "Replaced 1 place in 1 file. 1 place was passed over because the text there changed. \
             1 file was left alone because it changed: b.txt. Search again."
        );
    }

    #[test]
    fn the_question_says_what_auto_save_does() {
        let mut f = fixture(&[("a.txt", b"one needle\n")]);
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        f.open("a.txt");
        f.edit();
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        let said = "it is changed, and saving is left to auto save.";
        assert!(message(&f).ends_with(said), "{}", message(&f));
        f.answer("openide.bulk.confirm");
        finish(&mut f);
        assert_eq!(notice(&f), "Replaced 1 place in 1 file, not saved yet.");
        assert!(f.ide.tick(Instant::now() + Duration::from_secs(1)).0);
        assert_eq!(bytes(&f, "a.txt"), b"new one pin\n");
    }

    #[test]
    fn unsaved_edits_are_changed_and_not_saved() {
        let mut f = fixture(&[("a.txt", b"one needle\r\n"), ("b.txt", b"needle\n")]);
        f.open("a.txt");
        f.ide.docs[0].text.insert("mine ");
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        assert_eq!(
            message(&f),
            "Replace 2 places in 2 files with \"pin\"? 1 open file has unsaved edits: it is \
             changed but not saved."
        );
        f.answer("openide.bulk.confirm");
        finish(&mut f);
        let doc = &mut f.ide.docs[0];
        assert_eq!(doc.text.text, "mine one pin\n");
        assert_eq!(
            f.ide.notice.as_deref().unwrap(),
            "Replaced 2 places in 2 files, 1 of them not saved yet."
        );
        assert!(doc.dirty() && !doc.changed_on_disk());
        doc.text.undo();
        assert_eq!(doc.text.text, "mine one needle\n");
        assert_eq!(bytes(&f, "a.txt"), b"one needle\r\n");
        assert_eq!(bytes(&f, "b.txt"), b"pin\n");
    }

    #[test]
    fn an_open_clean_file_can_be_undone() {
        let mut f = fixture(&[("a.txt", b"one needle\n")]);
        f.open("a.txt");
        search(&mut f, "needle", "pin");
        replace_all(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"one pin\n");
        let doc = &mut f.ide.docs[0];
        assert_eq!(doc.text.text, "one pin\n");
        assert!(!doc.dirty() && !doc.changed_on_disk());
        doc.text.undo();
        assert_eq!(doc.text.text, "one needle\n");
        assert!(doc.dirty());
    }

    #[test]
    fn what_is_typed_during_a_job_stays_and_is_not_saved_over_it() {
        let mut f = fixture(&[("a.txt", b"one needle\n")]);
        f.open("a.txt");
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        f.edit();
        // A save could land between the job's last look and its write.
        f.run("workbench.action.files.save");
        assert_eq!(notice(&f), BUSY);
        assert!(f.ide.docs[0].dirty());
        finish(&mut f);
        assert_eq!(f.ide.docs[0].text.text, "new one needle\n");
        assert_eq!(bytes(&f, "a.txt"), b"one pin\n");
        f.run("workbench.action.files.save");
        assert!(f.asks());
    }

    #[test]
    fn follow_mode_does_not_show_the_users_replacement() {
        let names: Vec<_> = (0..100).map(|i| format!("f{i}.txt")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), &b"needle\n"[..]))
            .collect();
        let mut f = fixture(&files);
        search(&mut f, "needle", "pin");
        replace_all(&mut f);
        assert_eq!(notice(&f), "Replaced 100 places in 100 files.");
        sync(&mut f.ide, false);
        let listed = f.ide.follow.session();
        assert!(listed.is_empty(), "{}", listed.len());
        assert!(f.names().iter().all(|n| n == "sync.txt"));
        assert!(names.iter().all(|n| bytes(&f, n) == b"pin\n"));
        no_temp_file(&f);
    }

    #[test]
    fn an_agents_change_during_a_job_is_still_recorded() {
        let mut f = fixture(&[("a.txt", b"needle\n"), ("c.txt", b"c\n")]);
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        assert!(f.ide.writing());
        fs::write(f.path("c.txt"), "agent\n").unwrap();
        finish(&mut f);
        sync(&mut f.ide, false);
        let listed: Vec<_> = f.ide.follow.session().iter().map(|c| &c.path).collect();
        assert_eq!(listed, [&f.ide.folder.clone().unwrap().join("c.txt")]);
    }

    #[test]
    fn an_agents_change_to_a_file_just_replaced_is_recorded() {
        use crate::follow::Origin;
        // More files than follow mode has baselines, and than it reads from one batch.
        let names: Vec<_> = (0..100).map(|i| format!("f{i:03}.txt")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), &b"needle\n"[..]))
            .collect();
        for (n, open, origin, before) in [
            (1, false, Origin::Known, "pin\n"),
            (1, true, Origin::Known, "pin\n"),
            // The job's text for the first of them is forgotten by the end: no way back over it.
            (100, false, Origin::Unknown, ""),
            (100, true, Origin::Unknown, ""),
        ] {
            let mut f = fixture(&files[..n]);
            if open {
                f.open("f000.txt");
            }
            search(&mut f, "needle", "pin");
            f.run("search.action.replaceAll");
            f.answer("openide.bulk.confirm");
            until_replaced(&f, &names[..n]);
            fs::write(f.path("f000.txt"), "agent\n").unwrap();
            finish(&mut f);
            sync(&mut f.ide, false);
            let [change] = f.ide.follow.session() else {
                panic!("{n} {open}: {}", f.ide.follow.session().len())
            };
            assert_eq!(crate::app::name(&change.path), "f000.txt");
            let got = (&*change.before, &*change.after, change.origin);
            assert_eq!(got, (before, "agent\n", origin), "{n} {open}");
        }
    }

    #[test]
    fn an_agents_deletion_of_a_file_just_replaced_is_recorded() {
        use crate::follow::Origin;
        // More files than follow mode has baselines: the job's text for the first is forgotten.
        let names: Vec<_> = (0..100).map(|i| format!("f{i:03}.txt")).collect();
        let files: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), &b"needle\n"[..]))
            .collect();
        let mut f = fixture(&files);
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        until_replaced(&f, &names);
        fs::remove_file(f.path("f000.txt")).unwrap();
        finish(&mut f);
        sync(&mut f.ide, false);
        let path = f.ide.folder.clone().unwrap().join("f000.txt");
        let listed = |f: &Fixture| {
            let [change] = f.ide.follow.session() else {
                panic!("{}", f.ide.follow.session().len())
            };
            assert_eq!(change.path, path);
            (change.gone, change.origin, change.after.clone())
        };
        assert_eq!(listed(&f), (true, Origin::Unknown, String::new()));
        assert!(!f.ide.follow.knows(&path));

        // `sync` writes its file again: only after the tab for the first time has read it.
        until(&mut f.ide, false, |s| !s.docs.is_empty());
        // It comes back: undoing that must not empty it.
        fs::write(&path, "back\n").unwrap();
        sync(&mut f.ide, false);
        assert_eq!(listed(&f), (false, Origin::Unknown, "back\n".to_owned()));
        f.ide.target = Some(path.clone());
        f.run("openide.follow.revert");
        assert!(f.ide.following.refused().unwrap().contains("not known"));
        f.run("openide.follow.confirmRevert");
        assert_eq!(bytes(&f, "f000.txt"), b"back\n");
    }

    #[test]
    fn what_the_user_did_before_a_long_job_stays_the_users() {
        let mut f = fixture(&[("a.txt", b"needle\n"), ("b.txt", b"b\n")]);
        let path = f.ide.folder.as_ref().unwrap().join("b.txt");
        f.ide.follow.learn(&path, "b\n", Eol::Lf, true);
        f.ide.follow.own_since(&path, Duration::from_secs(11));
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        f.ide.bulk.job.as_mut().unwrap().began -= Duration::from_secs(10);
        fs::remove_file(&path).unwrap();
        finish(&mut f);
        sync(&mut f.ide, false);
        assert!(f.ide.follow.session().is_empty());
    }

    #[test]
    fn save_as_waits_for_the_job() {
        use crate::save::Then;
        let mut f = fixture(&[("a.txt", b"needle\n")]);
        f.run("workbench.action.files.newUntitledFile");
        f.edit();
        let doc = f.ide.docs[0].path.clone();
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        f.ide.effects.clear();
        // A window that waits to close hears of the wish all the same.
        f.ide.settings.closing = Some((Instant::now(), true));
        f.run("workbench.action.files.save");
        assert!(f.ide.effects.is_empty());
        assert_eq!(notice(&f), BUSY);
        assert!(matches!(f.ide.settings.closing.take(), Some((_, false))));
        f.ide.notice = None;
        f.ide.save_as(&doc, &f.path("a.txt"), Then::CloseTab);
        assert_eq!(notice(&f), BUSY);
        assert!(f.ide.docs[0].untitled && f.ide.docs[0].dirty());
        finish(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"pin\n");
    }

    #[test]
    fn renaming_and_deleting_wait_for_the_job() {
        let mut f = fixture(&[("a.txt", b"needle\n"), ("c.txt", b"c\n")]);
        search(&mut f, "needle", "pin");
        f.ide.files.select("c.txt");
        f.run("renameFile"); // the name is being typed as the job starts
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        assert!(f.ide.writing());
        f.ide.files.take_edit();
        f.ide.rename("c.txt", "d.txt");
        assert_eq!(notice(&f), BUSY);
        assert!(f.path("c.txt").exists() && f.ide.files.contains("c.txt"));
        for id in ["renameFile", "deleteFile"] {
            f.ide.notice = None;
            f.run(id);
            assert_eq!(notice(&f), BUSY, "{id}");
            assert!(!f.asks() && f.ide.files.editing().is_none(), "{id}");
        }
        finish(&mut f);
        f.ide.rename("c.txt", "d.txt");
        assert!(f.path("d.txt").exists());
        f.run("deleteFile");
        assert!(f.asks());
    }

    #[test]
    fn a_revert_waits_for_the_job() {
        let mut f = fixture(&[("a.txt", b"needle\n"), ("c.txt", b"c\n")]);
        f.open("c.txt");
        fs::write(f.path("c.txt"), "agent\n").unwrap();
        until(&mut f.ide, false, |s| !s.follow.session().is_empty());
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        f.ide.target = Some(f.ide.docs[0].path.clone());
        f.run("openide.follow.revert");
        f.run("openide.follow.confirmRevert");
        assert_eq!(f.ide.following.refused(), Some(BUSY));
        assert_eq!(bytes(&f, "c.txt"), b"agent\n");
        finish(&mut f);
        f.ide.target = Some(f.ide.docs[0].path.clone());
        f.run("openide.follow.revert");
        f.run("openide.follow.confirmRevert");
        assert_eq!(bytes(&f, "c.txt"), b"c\n");
    }

    #[cfg(windows)]
    #[test]
    fn a_file_another_program_holds_is_named_and_the_job_goes_on() {
        use std::os::windows::fs::OpenOptionsExt;
        let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
        let mut f = fixture(&names.map(|n| (n, &b"needle\n"[..])));
        search(&mut f, "needle", "pin");
        let hold = |name, share| {
            let file = File::options()
                .read(true)
                .share_mode(share)
                .open(f.path(name));
            file.unwrap()
        };
        // Nobody else may open the one; the other may be written, but not replaced.
        let held = [hold("b.txt", 0), hold("c.txt", 3)];
        replace_all(&mut f);
        drop(held);
        for (name, want) in names.iter().zip(["pin\n", "needle\n", "pin\n", "pin\n"]) {
            assert_eq!(bytes(&f, name), want.as_bytes(), "{name}");
        }
        no_temp_file(&f);
        let said = "Replaced 3 places in 3 files. 1 file could not be changed: b.txt (";
        assert!(notice(&f).starts_with(said), "{}", notice(&f));
    }

    #[test]
    fn the_watchers_news_waits_for_the_job() {
        let mut f = fixture(&[("a.txt", b"needle\n"), ("c.txt", b"c\n")]);
        f.open("c.txt");
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        fs::write(f.path("c.txt"), "agent\n").unwrap();
        let start = Instant::now();
        while start.elapsed().as_millis() < 500 {
            assert!(!f.ide.pump_watch());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(f.ide.docs[0].text.text, "c\n");
        until(&mut f.ide, false, |s| s.docs[0].text.text == "agent\n");
    }

    #[test]
    fn nothing_closes_during_a_job() {
        let mut f = fixture(&[("a.txt", b"needle\n")]);
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        let folder = f.ide.folder.clone();
        search(&mut f, "needle", "pin");
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        assert!(f.ide.writing() && f.ide.unfinished());
        f.ide.effects.clear();
        f.run("workbench.action.closeWindow");
        assert!(!f.asks() && !f.ide.effects.contains(&Effect::CloseWindow));
        assert_eq!(f.ide.notice.take().unwrap(), BUSY);
        // The window's own close button.
        let mut tx = rune::Tx::default();
        let answer = crate::app::on_close_request(&mut f.ide, &mut tx);
        assert!(matches!(answer, rune::CloseResponse::Defer));
        assert!(f.ide.writing() && f.ide.notice.take().unwrap() == BUSY);
        f.ide.open_folder(other.clone());
        assert_eq!(f.ide.folder, folder);
        assert_eq!(f.ide.notice.take().unwrap(), BUSY);
        finish(&mut f);
        f.ide.open_folder(other);
        assert_ne!(f.ide.folder, folder);
    }

    #[test]
    fn a_file_that_cannot_be_replaced_leaves_no_temp_file() {
        let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
        let mut f = fixture(&names.map(|n| (n, &b"needle\n"[..])));
        search(&mut f, "needle", "pin");
        let read_only = |on| {
            let mut rights = fs::metadata(f.path("b.txt")).unwrap().permissions();
            rights.set_readonly(on);
            fs::set_permissions(f.path("b.txt"), rights).unwrap();
        };
        read_only(true);
        fs::remove_file(f.path("c.txt")).unwrap();
        replace_all(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"pin\n");
        assert_eq!(bytes(&f, "b.txt"), b"needle\n");
        assert!(!f.path("c.txt").exists());
        assert_eq!(bytes(&f, "d.txt"), b"pin\n");
        no_temp_file(&f);
        assert_eq!(
            notice(&f),
            "Replaced 2 places in 2 files. 1 file was left alone because it changed: c.txt. \
             Search again. 1 file could not be changed: b.txt (it is read-only)."
        );
        // Else the folder cannot be removed.
        let mut rights = fs::metadata(f.path("b.txt")).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        rights.set_readonly(false);
        fs::set_permissions(f.path("b.txt"), rights).unwrap();
    }

    #[test]
    fn whole_or_not_at_all() {
        let f = fixture(&[("a.txt", b"old")]);
        let (path, stamp) = (f.path("a.txt"), stamp_of(&f.path("a.txt")).unwrap());
        // What a crash left behind is not written over.
        let left = f.path(&format!("{TEMP}0"));
        fs::write(&left, "left").unwrap();
        let changed = write_whole(&SYSTEM, &path, b"new", (stamp.0, 99), &mut Vec::new());
        assert!(matches!(changed, Ok(Whole::Changed)));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        let done = write_whole(&SYSTEM, &path, b"new", stamp, &mut Vec::new());
        assert!(matches!(done, Ok(Whole::Done)));
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(&left).unwrap(), b"left");
        fs::remove_file(&left).unwrap();
        no_temp_file(&f);
        // A folder cannot be replaced by a file.
        fs::create_dir(f.path("dir")).unwrap();
        fs::write(f.path("dir/in"), "").unwrap();
        let stamp = stamp_of(&f.path("dir")).unwrap();
        let refused = write_whole(&SYSTEM, &f.path("dir"), b"new", stamp, &mut Vec::new());
        assert!(!matches!(refused, Ok(Whole::Done)));
        assert!(f.path("dir/in").exists());
        no_temp_file(&f);
    }

    fn temps(f: &Fixture) -> Vec<String> {
        let all = fs::read_dir(f.path("")).unwrap().flatten();
        let names = all.map(|e| e.file_name().to_string_lossy().into_owned());
        let mut names: Vec<_> = names.filter(|n| n.starts_with(TEMP)).collect();
        names.sort();
        names
    }

    fn with(replace: fn(&Path, &Path, &Path) -> io::Result<()>) -> System {
        System { replace, ..SYSTEM }
    }

    fn code(n: i32) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(n))
    }

    /// `write_whole` over `a.txt`, which holds "old", with this in place of the system's call.
    /// With what the user is told of files that stay.
    fn whole(
        f: &Fixture,
        replace: fn(&Path, &Path, &Path) -> io::Result<()>,
    ) -> (io::Result<Whole>, String) {
        let (path, mut kept) = (f.path("a.txt"), Vec::new());
        fs::write(&path, "old").unwrap();
        let stamp = stamp_of(&path).unwrap();
        let done = write_whole(&with(replace), &path, b"new", stamp, &mut kept);
        (done, kept.join("\n"))
    }

    #[test]
    fn a_refused_replacement_leaves_the_old_file_and_nothing_else() {
        let f = fixture(&[]);
        for refuse in [
            (|_, _, _| code(1175)) as fn(&Path, &Path, &Path) -> io::Result<()>,
            |_, _, _| code(1176),
            |_, _, _| code(50),
            // Halfway, with the name free: the old file goes back to it.
            |path, _, backup| {
                fs::rename(path, backup)?;
                code(1177)
            },
        ] {
            assert!(matches!(whole(&f, refuse), (Ok(Whole::Refused), said) if said.is_empty()));
            assert_eq!(bytes(&f, "a.txt"), b"old");
            assert!(temps(&f).is_empty());
            // What a document's save and Replace All do then.
            let (path, system) = (f.path("a.txt"), with(refuse));
            let mut kept = Vec::new();
            write_doc(&system, &path, b"doc", None, &mut kept).unwrap();
            assert_eq!(bytes(&f, "a.txt"), b"doc");
            let ws = Workspace::new(&f.path("")).unwrap();
            assert!(change_file(&system, &ws, &edit(path, "D"), &mut kept).is_ok());
            assert!(kept.is_empty());
            assert_eq!(bytes(&f, "a.txt"), b"Doc");
            assert!(temps(&f).is_empty());
        }
    }

    #[test]
    fn a_replacement_that_is_there_after_all_counts() {
        let f = fixture(&[]);
        let done = whole(&f, |path, temp, backup| {
            fs::rename(path, backup)?;
            fs::copy(temp, path)?;
            code(1177)
        });
        assert!(matches!(done, (Ok(Whole::Done), said) if said.is_empty()));
        assert_eq!(bytes(&f, "a.txt"), b"new");
        assert!(temps(&f).is_empty());
    }

    /// False if `icacls` does not work here.
    #[cfg(windows)]
    fn icacls(path: &Path, change: &[&str]) -> bool {
        let mut icacls = std::process::Command::new("icacls");
        let out = icacls.arg(path).args(change).output();
        let done = out.is_ok_and(|o| o.status.success());
        if !done {
            println!("skipped: icacls does not work here");
        }
        done
    }

    /// As `ReplaceFileW` may do: an error, and the new file is there, with the rights of the folder.
    #[cfg(windows)]
    fn there_after_all(path: &Path, temp: &Path, backup: &Path) -> io::Result<()> {
        fs::rename(path, backup)?;
        fs::write(path, fs::read(temp)?)?;
        code(1177)
    }

    #[cfg(windows)]
    #[test]
    fn a_replacement_has_exactly_the_rights_of_the_old_file() {
        const PROTECTED: u32 = 0x1000 << 16;
        const AUTO_INHERITED: u32 = 0x400 << 16;
        let f = fixture(&[("a.txt", b"old")]);
        let path = f.path("a.txt");
        // Those of the folder, then the same as rights of its own.
        for (change, protected) in [("/reset", 0), ("/inheritance:d", PROTECTED)] {
            if !icacls(&path, &[change]) {
                return;
            }
            let before = rights_of(&path).unwrap();
            // `icacls` does not show these marks. They are in the upper half of the first number.
            let marks = before[0] & (PROTECTED | AUTO_INHERITED);
            assert_eq!(marks, protected | AUTO_INHERITED);
            for replace in [replace, there_after_all] {
                let mut kept = Vec::new();
                write_doc(&with(replace), &path, b"new", None, &mut kept).unwrap();
                assert_eq!(rights_of(&path).unwrap(), before, "{change}");
                assert!(kept.is_empty() && temps(&f).is_empty());
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn rights_that_could_not_be_kept_are_told() {
        for replace in [replace, there_after_all] {
            let system = System {
                copy_rights: |from, to| match crate::app::name(to) == "a.txt" {
                    true => code(5),
                    false => copy_rights(from, to),
                },
                ..with(replace)
            };
            let f = fixture(&[("a.txt", b"old")]);
            let (path, mut kept) = (f.path("a.txt"), Vec::new());
            write_doc(&system, &path, b"new", None, &mut kept).unwrap();
            // The save is done all the same.
            assert_eq!(bytes(&f, "a.txt"), b"new");
            assert!(temps(&f).is_empty());
            let [said] = &kept[..] else {
                panic!("{kept:?}")
            };
            assert!(said.starts_with("The rights of a.txt could not be kept ("));
            assert!(said.contains(&path.display().to_string()), "{said}");
        }
    }

    #[test]
    fn what_may_be_the_only_copy_stays_and_is_named() {
        // Another program took the name meanwhile.
        let taken = |path: &Path, _: &Path, backup: &Path| {
            fs::rename(path, backup)?;
            fs::write(path, "theirs")?;
            code(1177)
        };
        let f = fixture(&[]);
        let (done, said) = whole(&f, taken);
        assert!(done.is_err());
        let left = temps(&f);
        assert_eq!(left.len(), 2);
        for name in &left {
            let path = f.path(name).display().to_string();
            assert!(said.contains(&path), "{said}");
        }
        let mut texts: Vec<_> = left.iter().map(|n| bytes(&f, n)).collect();
        texts.sort();
        assert_eq!(texts, [b"new", b"old"]);
        assert_eq!(bytes(&f, "a.txt"), b"theirs");

        // The old file is nowhere to be seen.
        let f2 = fixture(&[]);
        let (done, said) = whole(&f2, |path, _, _| {
            fs::remove_file(path)?;
            code(1177)
        });
        let left = temps(&f2);
        assert_eq!(left.len(), 1);
        assert!(done.is_err() && said.contains(&left[0]));
        assert_eq!(bytes(&f2, &left[0]), b"new");

        // Nor does a save write over what is there then.
        for go in [
            |system: &System, f: &Fixture, kept: &mut Vec<String>| {
                write_doc(system, &f.path("a.txt"), b"new", None, kept).is_err()
            },
            |system: &System, f: &Fixture, kept: &mut Vec<String>| {
                let ws = Workspace::new(&f.path("")).unwrap();
                change_file(system, &ws, &edit(f.path("a.txt"), "O"), kept).is_err()
            },
        ] {
            fs::write(f.path("a.txt"), "old").unwrap();
            let mut kept = Vec::new();
            assert!(go(&with(taken), &f, &mut kept));
            assert_eq!(kept.len(), 2);
            assert_eq!(bytes(&f, "a.txt"), b"theirs");
        }
    }

    #[test]
    fn a_copy_that_cannot_be_removed_is_named() {
        let full = |file: &mut File, bytes: &[u8]| {
            file.write_all(&bytes[..1])?;
            Err(io::ErrorKind::StorageFull.into())
        };
        let refused = System {
            replace: |_, _, _| code(5),
            remove: |_| code(5),
            ..SYSTEM
        };
        let cut = System {
            fill: full,
            ..refused
        };
        for (system, what, saved, left) in [
            (refused, "a copy", true, &b"new"[..]),
            (cut, "an incomplete copy", false, b"n"),
        ] {
            let f = fixture(&[("a.txt", b"old")]);
            let path = f.path("a.txt");
            let mut kept = Vec::new();
            let done = write_doc(&system, &path, b"new", None, &mut kept);
            assert_eq!(done.is_ok(), saved);
            assert_eq!(bytes(&f, "a.txt"), if saved { b"new" } else { b"old" });
            let temp = f.path(&format!("{TEMP}0"));
            assert_eq!(fs::read(&temp).unwrap(), left);
            let said = format!("OpenIDE left {what} of a.txt at {}.", temp.display());
            assert_eq!(kept, [said]);
            // Replace All.
            let ws = Workspace::new(&f.path("")).unwrap();
            let done = change_file(&system, &ws, &edit(path, "N"), &mut kept);
            assert_eq!(done.is_ok(), saved);
            assert!(kept.len() == 2 && kept[1].contains(&format!("{TEMP}1")));
        }
    }

    #[test]
    fn a_write_that_breaks_off_says_that_the_file_may_be_damaged() {
        // The new file is whole, and the old one is not: the network went in between.
        let system = System {
            copy_rights: |_, _| code(5),
            fill: |file, bytes| {
                file.write_all(&bytes[..1])?;
                code(59)
            },
            ..SYSTEM
        };
        let f = fixture(&[("a.txt", b"old")]);
        let path = f.path("a.txt");
        let e = write_doc(&system, &path, b"new", None, &mut Vec::new()).unwrap_err();
        assert!(e.to_string().ends_with(", and it may be damaged now"));
        assert_eq!(bytes(&f, "a.txt"), b"n");
        // It was not touched if it could not even be opened.
        let gone = f.path("none/b.txt");
        let e = write_doc(&system, &gone, b"new", None, &mut Vec::new()).unwrap_err();
        assert!(damage(&e).is_none());

        let ws = Workspace::new(&f.path("")).unwrap();
        let Err(why) = change_file(&system, &ws, &edit(path, "O"), &mut Vec::new()) else {
            panic!("changed")
        };
        let mut tally = Tally::default();
        tally.left("b.txt".to_owned(), Left::Changed);
        tally.left("a.txt".to_owned(), why);
        let said = tally.report("Replace");
        let first = "Nothing was replaced. 1 file may be damaged now: a.txt (";
        assert!(said.starts_with(first), "{said}");
    }

    #[test]
    fn a_file_deleted_meanwhile_leaves_nothing_behind() {
        let f = fixture(&[("a.txt", b"old")]);
        let path = f.path("a.txt");
        let stamp = stamp_of(&path).unwrap();
        let system = System {
            copy_rights: |path, _| fs::remove_file(path),
            ..SYSTEM
        };
        let e = write_whole(&system, &path, b"new", stamp, &mut Vec::new()).unwrap_err();
        assert_eq!(e.to_string(), "the file is gone");
        assert!(temps(&f).is_empty() && !path.exists());
    }

    #[test]
    fn a_file_whose_rights_cannot_be_copied_is_written_in_place() {
        let f = fixture(&[("a.txt", b"old")]);
        let system = System {
            copy_rights: |_, temp| {
                assert_eq!(fs::metadata(temp)?.len(), 0);
                Err(io::ErrorKind::PermissionDenied.into())
            },
            replace: |_, _, _| panic!("replaced"),
            ..SYSTEM
        };
        write_doc(&system, &f.path("a.txt"), b"new", None, &mut Vec::new()).unwrap();
        assert_eq!(bytes(&f, "a.txt"), b"new");
        assert!(temps(&f).is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn the_new_file_has_the_rights_before_the_text() {
        fn rights(path: &Path) -> String {
            let out = std::process::Command::new("icacls").arg(path).output();
            let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
            // Without the name, which is in front of the first entry.
            out.replace(&path.display().to_string(), "")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        }
        let f = fixture(&[("a.txt", b"old")]);
        let path = f.path("a.txt");
        let grant = format!("{}:F", std::env::var("USERNAME").unwrap_or_default());
        // First, because what a new file has from its folder does not always count as inherited.
        if !(icacls(&path, &["/reset"]) && icacls(&path, &["/inheritance:r", "/grant:r", &grant])) {
            return;
        }
        let system = System {
            copy_rights: |path, temp| {
                // Again after the replacing.
                if crate::app::name(temp) == "a.txt" {
                    return copy_rights(path, temp);
                }
                assert_ne!(rights(temp), rights(path));
                copy_rights(path, temp)?;
                assert_eq!(fs::metadata(temp)?.len(), 0);
                assert_eq!(rights(temp), rights(path));
                Ok(())
            },
            ..SYSTEM
        };
        write_doc(&system, &path, b"new", None, &mut Vec::new()).unwrap();
        assert_eq!(bytes(&f, "a.txt"), b"new");
    }

    #[test]
    fn saves_use_no_names_but_ours_and_leave_none() {
        use rune_fs_watch::{RecursiveMode, Watcher};
        let f = fixture(&[("a.txt", b"old")]);
        let path = f.path("a.txt");
        // From a crash, and maybe the only copy of something.
        let old = ["0", "1-old0", "2"].map(|n| format!("{TEMP}{n}"));
        for name in &old {
            fs::write(f.path(name), "left").unwrap();
        }
        let (tx, events) = channel();
        let mut watcher = Watcher::new(move |ev| {
            tx.send(ev).ok();
        })
        .unwrap();
        watcher
            .watch(&f.path(""), RecursiveMode::Recursive)
            .unwrap();
        for n in 0..50 {
            write_doc(
                &SYSTEM,
                &path,
                format!("{n}").as_bytes(),
                None,
                &mut Vec::new(),
            )
            .unwrap();
        }
        fs::write(f.path("end.txt"), "").unwrap();
        let mut seen = std::collections::BTreeSet::new();
        while !seen.contains("end.txt") {
            let ev = events.recv_timeout(Duration::from_secs(5)).unwrap();
            let paths = ev.unwrap().paths;
            seen.extend(paths.iter().map(|p| crate::app::name(p)));
        }
        assert!(seen.contains("a.txt"));
        let ours = |n: &String| n.starts_with(TEMP) || n == "a.txt" || n == "end.txt";
        assert!(seen.iter().all(ours), "{seen:?}");
        assert_eq!(temps(&f), old);
        for left in temps(&f) {
            assert_eq!(bytes(&f, &left), b"left");
        }
        assert_eq!(fs::read_dir(f.path("")).unwrap().count(), 5);
    }

    #[cfg(windows)]
    #[test]
    fn a_replacement_keeps_what_belongs_to_the_file() {
        let mut f = fixture(&[("a.txt", b"needle\n")]);
        let stream = PathBuf::from(format!("{}:note", f.path("a.txt").display()));
        fs::write(&stream, "kept").unwrap();
        let made = |f: &Fixture| fs::metadata(f.path("a.txt")).unwrap().created().unwrap();
        let before = made(&f);
        let hide = std::process::Command::new("attrib")
            .arg("+h")
            .arg(f.path("a.txt"))
            .status();
        assert!(hide.unwrap().success());
        search(&mut f, "needle", "pin");
        replace_all(&mut f);
        assert_eq!(notice(&f), "Replaced 1 place in 1 file.");
        assert_eq!(bytes(&f, "a.txt"), b"pin\n");
        assert_eq!(fs::read_to_string(&stream).unwrap(), "kept");
        assert_eq!(made(&f), before);
        let now = fs::metadata(f.path("a.txt")).unwrap();
        let now = std::os::windows::fs::MetadataExt::file_attributes(&now);
        assert!(now & 2 != 0, "no longer hidden");
        no_temp_file(&f);
    }

    fn edit(path: PathBuf, new: &str) -> FileEdit {
        let at = |col| Spot { line: 0, col };
        FileEdit {
            stamp: stamp_of(&path).unwrap(),
            path,
            buffer: None,
            changes: vec![Change {
                start: at(0),
                end: at(1),
                new: new.to_owned(),
            }],
            unit: Unit::Bytes,
            matcher: None,
        }
    }

    #[test]
    fn a_link_out_of_the_folder_is_not_written() {
        let mut f = fixture(&[("a.txt", b"x")]);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("s.txt"), "x").unwrap();
        if !link_dir(&out, &f.path("link")) {
            println!("skipped: no link could be made");
            return;
        }
        let edits = vec![
            edit(f.path("link/s.txt"), "y"),
            edit(out.join("s.txt"), "y"),
        ];
        f.ide.bulk_edit("Replace", edits, false);
        finish(&mut f);
        assert_eq!(fs::read(out.join("s.txt")).unwrap(), b"x");
        assert!(notice(&f).contains("2 files could not be changed"));
        assert!(notice(&f).contains("outside the open folder"));
    }

    #[test]
    fn a_cancelled_job_stops_between_files() {
        let f = fixture(&[("a.txt", b"x1"), ("b.txt", b"x2"), ("c.txt", b"x3")]);
        let edits = ["a.txt", "b.txt", "c.txt"].map(|n| edit(f.path(n), "y"));
        let cancel = AtomicBool::new(false);
        let mut done = Vec::new();
        run(&f.path(""), edits.into(), &cancel, |path, _, _| {
            done.push(path);
            cancel.store(done.len() == 2, Ordering::Relaxed);
        });
        assert_eq!(done, [f.path("a.txt"), f.path("b.txt")]);
        assert_eq!(bytes(&f, "a.txt"), b"y1");
        assert_eq!(bytes(&f, "b.txt"), b"y2");
        assert_eq!(bytes(&f, "c.txt"), b"x3");
    }

    #[test]
    fn a_window_that_goes_all_the_same_waits_for_the_file_being_written() {
        let names: Vec<_> = (0..100).map(|i| format!("f{i}.txt")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), &b"x"[..])).collect();
        let mut f = fixture(&files);
        let edits = names.iter().map(|n| edit(f.path(n), "whole")).collect();
        f.ide.bulk_edit("Replace", edits, false);
        f.ide.bulk.stop();
        assert!(!f.ide.writing());
        let now: Vec<_> = names.iter().map(|n| bytes(&f, n)).collect();
        assert!(now.iter().all(|b| b == b"x" || b == b"whole"));
        no_temp_file(&f);
        std::thread::sleep(Duration::from_millis(50));
        let later: Vec<_> = names.iter().map(|n| bytes(&f, n)).collect();
        assert_eq!(now, later);
    }

    #[test]
    fn too_many_files_are_refused() {
        let mut f = fixture(&[("a.txt", b"x")]);
        let edits = (0..=MAX_FILES).map(|_| edit(f.path("a.txt"), "y"));
        let edits = edits.collect();
        f.ide.bulk_edit("Replace", edits, false);
        assert!(!f.ide.writing() && !f.asks());
        assert_eq!(notice(&f), "Too many files to change at once.");
    }

    #[test]
    fn one_place_and_one_file_are_replaced_without_a_question() {
        let mut f = fixture(&[("a.txt", b"x x\n"), ("b.txt", b"x x\n")]);
        search(&mut f, "x", "y");
        f.ide.search.tree.select("a.txt:0:2");
        // A place has no file command and the reverse, so nothing happens by mistake.
        f.run("search.action.replaceAllInFile");
        assert!(!f.ide.writing());
        f.run("search.action.replace");
        assert!(!f.asks());
        finish(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"x y\n");
        until(&mut f.ide, false, |s| !s.search.running());
        f.ide.search.tree.select("b.txt");
        f.run("search.action.replace");
        assert!(!f.ide.writing());
        f.run("search.action.replaceAllInFile");
        assert!(!f.asks());
        finish(&mut f);
        assert_eq!(bytes(&f, "a.txt"), b"x y\n");
        assert_eq!(bytes(&f, "b.txt"), b"y y\n");
    }

    #[test]
    fn long_lists_and_texts_are_cut_short() {
        let names = ["a", "b", "c", "d", "e"].map(str::to_owned);
        assert_eq!(list(&names[..3]), "a, b, c");
        assert_eq!(list(&names), "a, b, c and 2 more");
        let mut f = fixture(&[("a.txt", b"x")]);
        search(&mut f, "x", &"\u{e01}\u{202e}".repeat(100));
        f.run("search.action.replaceAll");
        assert!(message(&f).contains("<U+202E>") && message(&f).len() < 300);
    }
}
