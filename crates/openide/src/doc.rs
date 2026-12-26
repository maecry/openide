//! One open file: its text, how it is stored on disk, and whether the two agree.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use rune::{Caret, TextEdit};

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
    pub eol: Eol,
    pub disk_mtime: Option<SystemTime>,
    pub disk_len: u64,
    /// The last edit, while auto save has yet to deal with it. A save that failed is not tried
    /// again before the next one.
    pub edited: Option<Instant>,
}

impl Doc {
    pub fn new_untitled(n: usize) -> Doc {
        Doc {
            path: format!("Untitled-{n}").into(),
            untitled: true,
            text: TextEdit::default(),
            saved: String::new(),
            eol: Eol::Lf,
            disk_mtime: None,
            disk_len: 0,
            edited: None,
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
            eol,
            disk_mtime: meta.modified().ok(),
            disk_len: meta.len(),
            edited: None,
        }))
    }

    pub fn dirty(&self) -> bool {
        self.text.text != self.saved
    }

    /// False for a file that is gone: saving puts it back and loses nothing.
    pub fn changed_on_disk(&self) -> bool {
        !self.untitled
            && fs::metadata(&self.path)
                .is_ok_and(|m| (m.modified().ok(), m.len()) != (self.disk_mtime, self.disk_len))
    }

    /// There is a file, and it is as it was last read or saved.
    pub fn same_on_disk(&self) -> bool {
        !self.untitled
            && fs::metadata(&self.path).is_ok_and(|m| {
                m.is_file() && (m.modified().ok(), m.len()) == (self.disk_mtime, self.disk_len)
            })
    }

    fn has_file(&self) -> io::Result<()> {
        match self.untitled {
            true => Err(io::Error::other("it has not been saved as a file yet")),
            false => Ok(()),
        }
    }

    pub fn save(&mut self, tidied: Option<Tidied>) -> io::Result<()> {
        self.has_file()?;
        self.save_to(self.path.clone(), tidied)
    }

    /// Writes the text to `path`, which is the document's file from then on. On an error nothing of
    /// the document changed. Makes the file's folder again if it is gone, so that unsaved text
    /// always has a place.
    pub fn save_to(&mut self, path: PathBuf, tidied: Option<Tidied>) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let text = tidied.as_ref().map_or(&self.text.text, |(text, _)| text);
        fs::write(&path, denormalise(text, self.eol))?;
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
        self.disk_mtime = meta.modified().ok();
        self.disk_len = meta.len();
        self.edited = None;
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
        self.replace_recorded(new.saved.clone(), self.text.focus);
        *self = Doc {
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
