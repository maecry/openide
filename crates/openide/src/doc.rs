//! One open file: its text, how it is stored on disk, and whether the two agree.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use rune::{Caret, TextEdit};

use crate::bulk::{SYSTEM, damage, stamp_in, write_doc};
use crate::search::Stamp;

/// Larger files are not opened for editing.
pub const MAX_LEN: u64 = 5 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Eol {
    Lf,
    CrLf,
}

#[allow(clippy::large_enum_variant)] // taken apart as soon as it is returned
pub enum Opened {
    Doc(Doc),
    TooLarge,
    Binary,
    NotUtf8,
}

/// The text to save instead of the one there is, and where the carets go in it, the first one first.
pub type Tidied = (String, Vec<Caret>);

pub struct Doc {
    /// The document's identity: the real path of its file, or `Untitled-1` if it has none.
    pub path: PathBuf,
    /// There is no file yet, and `path` must not reach the disk.
    pub untitled: bool,
    /// The text being edited, always with `\n` line endings (Rune converts pasted ones too).
    pub text: TextEdit,
    /// What the file holds, with `\n` line endings.
    pub saved: String,
    /// Writing the file broke off, so it may hold less than `saved`: the text counts as unsaved.
    pub damaged: bool,
    pub eol: Eol,
    pub disk_mtime: Option<SystemTime>,
    pub disk_len: u64,
    /// The last edit, while auto save has yet to deal with it. A save that failed is not tried
    /// again before the next one.
    pub edited: Option<Instant>,
    /// Opened only to be looked at: see `is_preview`.
    pub preview: bool,
    /// Which editor group it is in, 0 or 1.
    pub group: usize,
    /// What the last saves left beside the file, for `Ide::kept`.
    pub kept: Vec<String>,
}

impl Doc {
    pub fn new_untitled(n: usize) -> Doc {
        Doc {
            path: format!("Untitled-{n}").into(),
            untitled: true,
            text: TextEdit::default(),
            saved: String::new(),
            damaged: false,
            eol: Eol::Lf,
            disk_mtime: None,
            disk_len: 0,
            edited: None,
            preview: false,
            group: 0,
            kept: Vec::new(),
        }
    }

    pub fn open(path: &Path) -> io::Result<Opened> {
        // Read before the content: a write in between then shows as changed, not as seen.
        let meta = fs::metadata(path)?;
        if meta.len() > MAX_LEN {
            return Ok(Opened::TooLarge);
        }
        let bytes = fs::read(path)?;
        if bytes.iter().take(8 * 1024).any(|b| *b == 0) {
            return Ok(Opened::Binary);
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(Opened::NotUtf8);
        };
        let (saved, eol) = normalise(&text);
        let mut text = TextEdit::new(saved.clone());
        text.set_caret(0); // a new one is at the end
        Ok(Opened::Doc(Doc {
            path: path.to_owned(),
            untitled: false,
            text,
            saved,
            damaged: false,
            eol,
            disk_mtime: meta.modified().ok(),
            disk_len: meta.len(),
            edited: None,
            preview: false,
            group: 0,
            kept: Vec::new(),
        }))
    }

    pub fn dirty(&self) -> bool {
        self.damaged || self.text.text != self.saved
    }

    /// Whether the next file that is only looked at may take this one's tab. Never with an edit in
    /// it, whoever made that.
    pub fn is_preview(&self) -> bool {
        self.preview && self.edited.is_none() && !self.dirty()
    }

    fn stamp(&self) -> Stamp {
        (self.disk_mtime, self.disk_len)
    }

    /// Whether the file is as it was last read or saved. `None` if there is none.
    fn agrees(&self) -> Option<bool> {
        let path = (!self.untitled).then_some(&self.path)?;
        let meta = fs::metadata(path).ok()?;
        Some(meta.is_file() && stamp_in(&meta) == self.stamp())
    }

    /// False for a file that is gone: saving puts it back and loses nothing.
    pub fn changed_on_disk(&self) -> bool {
        self.agrees() == Some(false)
    }

    /// There is a file, and it is as it was last read or saved.
    pub fn same_on_disk(&self) -> bool {
        self.agrees() == Some(true)
    }

    fn has_file(&self) -> io::Result<()> {
        match self.untitled {
            true => Err(io::Error::other("it has not been saved as a file yet")),
            false => Ok(()),
        }
    }

    pub fn save(&mut self, tidied: Option<Tidied>) -> io::Result<()> {
        self.has_file()?;
        self.put(self.path.clone(), Some(self.stamp()), tidied)
    }

    /// Writes the text to `path`, which is the document's file from then on, whatever is there.
    pub fn save_to(&mut self, path: PathBuf, tidied: Option<Tidied>) -> io::Result<()> {
        self.put(path, None, tidied)
    }

    /// On an error nothing of the document changed, but it counts as unsaved if its file was damaged:
    /// else what is left of that would be read in its place, and the next save not ask. Makes the
    /// file's folder again if it is gone, so that unsaved text always has a place.
    fn put(
        &mut self,
        path: PathBuf,
        stamp: Option<Stamp>,
        tidied: Option<Tidied>,
    ) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let text = tidied.as_ref().map_or(&self.text.text, |(text, _)| text);
        write_doc(
            &SYSTEM,
            &path,
            denormalise(text, self.eol).as_bytes(),
            stamp,
            &mut self.kept,
        )
        .inspect_err(|e| {
            self.damaged |= damage(e).is_some() && path == self.path;
        })?;
        let meta = fs::metadata(&path)?;
        if let Some((text, carets)) = tidied {
            self.text.replace_text_recorded(text);
            if let Some((first, rest)) = carets.split_first() {
                self.text.set_carets(*first, rest.iter().copied());
            }
        }
        self.path = path;
        self.untitled = false;
        self.saved = self.text.text.clone();
        self.damaged = false;
        self.disk_mtime = meta.modified().ok();
        self.disk_len = meta.len();
        self.edited = None;
        self.preview = false;
        Ok(())
    }

    /// Takes the text on disk, as one undo step. On an error the document is unchanged.
    pub fn reload(&mut self) -> io::Result<()> {
        self.has_file()?;
        let Opened::Doc(new) = Doc::open(&self.path)? else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "it is no longer an editable text file",
            ));
        };
        let preview = self.is_preview();
        self.replace_recorded(new.saved.clone(), self.text.focus);
        *self = Doc {
            preview,
            group: self.group,
            text: std::mem::take(&mut self.text),
            ..new
        };
        Ok(())
    }

    /// Puts in another text, as one undo step. The caret goes to a byte, or to the start of the
    /// character that byte is in.
    pub fn replace_recorded(&mut self, text: String, caret: usize) {
        self.text.replace_text_recorded(text);
        self.text.set_caret(caret);
        self.edited = Some(Instant::now());
    }

    /// A Rune highlighter name, from the file's name.
    pub fn language(&self) -> &'static str {
        rune_kit::syntax::lang_for_path(&self.path.to_string_lossy()).unwrap_or("text")
    }
}

/// The text with `\n` line endings, and the ending to save it with.
pub fn normalise(text: &str) -> (String, Eol) {
    // A file with mixed endings is saved with the first one found.
    let crlf = text.find('\n').is_some_and(|i| text[..i].ends_with('\r'));
    (
        text.replace("\r\n", "\n"),
        if crlf { Eol::CrLf } else { Eol::Lf },
    )
}

pub fn denormalise(text: &str, eol: Eol) -> String {
    match eol {
        Eol::Lf => text.to_owned(),
        Eol::CrLf => text.replace('\n', "\r\n"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    fn open(path: &Path) -> Doc {
        match Doc::open(path).unwrap() {
            Opened::Doc(doc) => doc,
            _ => panic!("expected a document"),
        }
    }

    #[test]
    fn crlf_roundtrip() {
        let (_dir, path) = write(b"a\r\nb\r\n");
        let mut doc = open(&path);
        assert_eq!(doc.text.text, "a\nb\n");
        doc.text.set_caret(3);
        doc.text.insert("c");
        doc.save(None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nbc\r\n");
    }

    #[test]
    fn lf_stays_lf() {
        let (_dir, path) = write(b"a\nb\n");
        let mut doc = open(&path);
        doc.text.insert("x\n");
        doc.save(None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"x\na\nb\n");
    }

    #[test]
    fn pasted_crlf_is_not_doubled() {
        let (_dir, path) = write(b"a\r\n");
        let mut doc = open(&path);
        doc.text.paste("x\r\ny");
        doc.save(None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"x\r\nya\r\n");
        assert!(!doc.dirty());
    }

    #[test]
    fn mixed_endings_take_the_first() {
        assert_eq!(normalise("a\r\nb\nc"), ("a\nb\nc".into(), Eol::CrLf));
        assert_eq!(normalise("a\nb\r\nc"), ("a\nb\nc".into(), Eol::Lf));
        assert_eq!(normalise("no break"), ("no break".into(), Eol::Lf));
    }

    #[test]
    fn dirty_tracks_edits() {
        let (_dir, path) = write(b"ab");
        let mut doc = open(&path);
        assert!(!doc.dirty());
        doc.text.set_caret(2);
        doc.text.insert("c");
        assert!(doc.dirty());
        doc.save(None).unwrap();
        assert!(!doc.dirty());
        doc.text.insert("d");
        assert!(doc.dirty());
        doc.text.set_selection(3, 4);
        doc.text.insert("");
        assert_eq!(doc.text.text, "abc");
        assert!(!doc.dirty());
    }

    #[test]
    fn non_utf8_is_notice() {
        let (_dir, path) = write(&[0xff, 0xfe, 0x41]);
        assert!(matches!(Doc::open(&path).unwrap(), Opened::NotUtf8));
    }

    #[test]
    fn binary_is_notice() {
        let (_dir, path) = write(b"ab\0cd");
        assert!(matches!(Doc::open(&path).unwrap(), Opened::Binary));
    }

    #[test]
    fn too_large_is_notice() {
        let (_dir, path) = write(b"");
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LEN + 1)
            .unwrap();
        assert!(matches!(Doc::open(&path).unwrap(), Opened::TooLarge));
    }

    #[test]
    fn changed_on_disk_detects_external_write() {
        let (_dir, path) = write(b"one");
        let mut doc = open(&path);
        assert!(!doc.changed_on_disk());
        fs::write(&path, "longer").unwrap();
        assert!(doc.changed_on_disk());
        doc.reload().unwrap();
        assert_eq!(doc.text.text, "longer");
        assert!(!doc.dirty() && !doc.changed_on_disk());
        doc.text.insert("x");
        doc.save(None).unwrap();
        assert!(!doc.changed_on_disk());
    }

    #[test]
    fn reload_refuses_binary_and_keeps_text() {
        let (_dir, path) = write(b"one");
        let mut doc = open(&path);
        fs::write(&path, b"\0\0\0\0").unwrap();
        assert!(doc.reload().is_err());
        assert_eq!(doc.text.text, "one");
    }

    #[test]
    fn a_save_puts_a_whole_file_in_place_of_the_old_one() {
        use std::io::Read;
        let (dir, path) = write(b"one");
        let mut doc = open(&path);
        doc.text.insert("x");
        // Who reads the file meanwhile gets the old text and never half of the new one.
        let mut reader = fs::File::open(&path).unwrap();
        doc.save(None).unwrap();
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(
            (old.as_str(), fs::read(&path).unwrap()),
            ("one", b"xone".into())
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(!doc.changed_on_disk());
        // And the same for one that is replaced by Save As.
        let other = path.with_file_name("b.txt");
        fs::write(&other, "other").unwrap();
        doc.save_to(other.clone(), None).unwrap();
        assert_eq!(fs::read(&other).unwrap(), b"xone");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn a_save_keeps_hard_links() {
        let (dir, path) = write(b"one");
        let link = dir.path().join("link");
        fs::hard_link(&path, &link).unwrap();
        let mut doc = open(&path);
        doc.text.insert("x");
        doc.save(None).unwrap();
        assert_eq!(fs::read(&link).unwrap(), b"xone");
    }

    #[cfg(windows)]
    #[test]
    fn a_save_keeps_attributes_and_goes_on_while_a_program_holds_the_file() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const HIDDEN: u32 = 2;
        let (_dir, path) = write(b"one");
        let mut doc = open(&path);
        // Without the right to delete it, which a rename over it needs.
        let held = fs::File::options().read(true).share_mode(3).open(&path);
        doc.text.insert("x");
        doc.save(None).unwrap();
        drop(held);
        assert_eq!(fs::read(&path).unwrap(), b"xone");
        let hide = std::process::Command::new("attrib")
            .arg("+h")
            .arg(&path)
            .status();
        assert!(hide.unwrap().success());
        doc.text.insert("y");
        doc.save(None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"xyone");
        assert!(fs::metadata(&path).unwrap().file_attributes() & HIDDEN != 0);
    }

    /// What `icacls` says of the file, or `None` if it does not work here.
    #[cfg(windows)]
    fn rights(path: &Path, change: &[&str]) -> Option<String> {
        let out = std::process::Command::new("icacls")
            .arg(path)
            .args(change)
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        out.status.success().then_some(text)
    }

    /// Leaves nobody a right but the user, who gets `right`. `None` as with `rights`.
    #[cfg(windows)]
    fn only_user(path: &Path, right: &str) -> Option<String> {
        let user = std::env::var("USERNAME").unwrap_or_default();
        // First, because what a new file has from its folder does not always count as inherited.
        rights(path, &["/reset"])?;
        let grant = format!("{user}:{right}");
        rights(path, &["/inheritance:r", "/grant:r", &grant])
    }

    #[cfg(windows)]
    #[test]
    fn a_save_keeps_rights_streams_and_the_creation_time() {
        use std::io::Read;
        let (dir, path) = write(b"one");
        let stream = PathBuf::from(format!("{}:note", path.display()));
        fs::write(&stream, "kept").unwrap();
        // Tighter than the folder.
        let set = only_user(&path, "F");
        if set.is_none() {
            println!("icacls does not work here: the rights are not checked");
        }
        let before = rights(&path, &[]);
        let made = fs::metadata(&path).unwrap().created().unwrap();
        // Else a new file could have the same time by chance.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let mut doc = open(&path);
        let mut reader = fs::File::open(&path).unwrap();
        for n in 0..2 {
            doc.text.insert("x");
            doc.save(None).unwrap();
            assert_eq!(rights(&path, &[]), before, "save {n}");
            assert_eq!(fs::read_to_string(&stream).unwrap(), "kept");
            assert_eq!(fs::metadata(&path).unwrap().created().unwrap(), made);
        }
        assert_eq!(fs::read(&path).unwrap(), b"xxone");
        // It was replaced, not written in place.
        let mut old = String::new();
        reader.read_to_string(&mut old).unwrap();
        assert_eq!(old, "one");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(set.is_none() || before.is_some_and(|b| !b.contains("(I)")));
        // And one that has those of the folder still has them from there.
        let (_dir, path) = write(b"one");
        let before = rights(&path, &[]);
        let mut doc = open(&path);
        doc.text.insert("x");
        doc.save(None).unwrap();
        assert_eq!(rights(&path, &[]), before);
    }

    /// A file that was moved still has the rights of the folder it comes from.
    #[cfg(windows)]
    #[test]
    fn a_save_does_not_give_a_moved_file_the_rights_of_its_folder() {
        let (_from, path) = write(b"one");
        let to = tempfile::tempdir().unwrap();
        // All users, who have no right to the file.
        if rights(to.path(), &["/grant", "*S-1-5-32-545:(OI)(CI)R"]).is_none() {
            println!("skipped: icacls does not work here");
            return;
        }
        let moved = to.path().join("a.rs");
        fs::rename(&path, &moved).unwrap();
        let before = rights(&moved, &[]);
        let mut doc = open(&moved);
        doc.text.insert("x");
        doc.save(None).unwrap();
        assert_eq!(rights(&moved, &[]), before);
        assert_eq!(fs::read(&moved).unwrap(), b"xone");
    }

    /// Its own rights let nobody delete the file, and the folder does not either.
    #[cfg(windows)]
    #[test]
    fn a_save_leaves_no_copy_where_nothing_can_be_deleted() {
        let (dir, path) = write(b"one");
        let set = only_user(dir.path(), "(OI)(CI)M").and_then(|_| only_user(&path, "(R,W)"));
        if set.is_none() {
            println!("skipped: icacls does not work here");
            return;
        }
        assert!(fs::remove_file(&path).is_err());
        let mut doc = open(&path);
        for n in 0..3 {
            doc.text.insert("x");
            doc.save(None).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), doc.text.text, "{n}");
        }
        let all = fs::read_dir(dir.path()).unwrap().flatten();
        let names: Vec<_> = all.map(|e| e.file_name()).collect();
        // So that the folder can go, whatever is in it.
        rights(dir.path(), &["/reset", "/t"]);
        assert_eq!(names, [path.file_name().unwrap()]);
    }

    #[test]
    fn a_save_does_not_go_over_a_change_unless_told() {
        let (dir, path) = write(b"one");
        let mut doc = open(&path);
        doc.text.insert("x");
        fs::write(&path, "outside").unwrap();
        assert!(doc.save(None).is_err() && doc.dirty());
        assert_eq!(fs::read(&path).unwrap(), b"outside");
        doc.save_to(path.clone(), None).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"xone");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn language_from_name() {
        let (_dir, path) = write(b"");
        assert_eq!(open(&path).language(), "rust");
        let other = path.with_file_name("notes.txt");
        fs::write(&other, "").unwrap();
        assert_eq!(open(&other).language(), "text");
    }

    #[test]
    fn save_puts_back_a_deleted_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "one").unwrap();
        let mut doc = open(&path);
        doc.text.insert("x");
        fs::remove_dir_all(dir.path().join("a")).unwrap();
        doc.save(None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "xone");
        assert!(!doc.dirty() && !doc.changed_on_disk());
    }

    #[test]
    fn an_untitled_document_never_touches_the_disk_by_itself() {
        let mut doc = Doc::new_untitled(1);
        assert!(!doc.dirty() && !doc.changed_on_disk());
        doc.text.insert("a\n");
        assert!(doc.dirty());
        assert!(doc.save(None).is_err() && doc.reload().is_err());
        assert!(!Path::new("Untitled-1").exists());
        let dir = tempfile::tempdir().unwrap();
        assert!(doc.save_to(dir.path().to_owned(), None).is_err());
        assert!(doc.untitled && doc.dirty());
        assert_eq!(doc.path, Path::new("Untitled-1"));
        doc.save_to(dir.path().join("n.rs"), None).unwrap();
        assert!(!doc.untitled && !doc.dirty() && !doc.changed_on_disk());
        assert_eq!(doc.text.text, "a\n");
    }

    #[test]
    fn failed_save_keeps_the_text() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("c.txt"), "one").unwrap();
        let mut doc = open(&folder.join("c.txt"));
        doc.text.insert("x");
        fs::remove_dir_all(&folder).unwrap();
        fs::write(&folder, "").unwrap(); // a file where the folder was
        assert!(doc.save(None).is_err());
        assert!(doc.dirty());
        assert_eq!(doc.text.text, "xone");
    }
}
