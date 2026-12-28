//! Documents that have no file yet, Save As, tidying on save, and auto save.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use openide_agent::config::AutoSave;
use rune::Caret;

use crate::app::{EDITOR, Effect, Ide, Overlay, canonical_file, entry_path, name, not_saved};
use crate::doc::{Doc, Tidied};

/// What the user wanted when a document turned out to need a place first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Then {
    Stay,
    CloseTab,
    /// Go on with the other unsaved documents, and close them.
    All {
        close: bool,
    },
    Quit,
}

/// The same for all names of one file, also if it is not there (any more).
pub fn folded(path: &Path) -> PathBuf {
    #[cfg(test)]
    FOLDED.set(FOLDED.get() + 1);
    match cfg!(windows) {
        true => path.to_string_lossy().to_lowercase().into(),
        false => path.to_owned(),
    }
}

#[cfg(test)]
thread_local! {
    /// How often `folded` ran.
    pub static FOLDED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether both name one file.
pub fn same_file(a: &Path, b: &Path) -> bool {
    a == b || cfg!(windows) && folded(a) == folded(b)
}

/// Whether `real`, a real path, is the file that `path` names or leads to.
fn is_really(path: &Path, real: &Path) -> bool {
    let found = canonical_file(path).or_else(|_| entry_path(path));
    found.is_ok_and(|found| same_file(&found, real))
}

/// The text without spaces and tabs at the ends of lines, and with a line break at its end, as far
/// as asked for, and where the `carets` go, which are bytes of the text. `None` if nothing changes.
pub fn tidy(
    text: &str,
    carets: &[usize],
    trim: bool,
    final_newline: bool,
) -> Option<(String, Vec<usize>)> {
    let mut new = String::with_capacity(text.len() + 1);
    let (mut at, mut to) = (0, vec![0; carets.len()]);
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            new.push('\n');
        }
        let kept = match trim {
            true => line.trim_end_matches([' ', '\t']),
            false => line,
        };
        for (caret, to) in carets.iter().zip(&mut to) {
            if (at..=at + line.len()).contains(caret) {
                *to = new.len() + (caret - at).min(kept.len());
            }
        }
        new += kept;
        at += line.len() + 1;
    }
    if final_newline && !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    (new != text).then_some((new, to))
}

impl Ide {
    /// What a save by the user makes of document `i`. Nothing else that writes files may ask.
    pub fn tidied(&self, i: usize) -> Option<Tidied> {
        let (e, edit) = (&self.cfg.editor, &self.docs[i].text);
        let (trim, end) = (e.trim_trailing_whitespace, e.insert_final_newline);
        // Else each save would go through the whole text for nothing.
        if !trim && !end {
            return None;
        }
        let ends = |c: Caret| [c.anchor, c.focus];
        let at: Vec<_> = edit.carets().into_iter().flat_map(ends).collect();
        let (text, at) = tidy(&edit.text, &at, trim, end)?;
        let carets = at.chunks(2).map(|c| Caret::selection(c[0], c[1]));
        Some((text, carets.collect()))
    }

    /// Saves what was last edited longer ago than the delay, as it is: tidying would move the caret
    /// while the user types. Whether it did anything, and when the next one is due. What is passed
    /// over needs no time: whatever is in the way polls when it ends.
    pub fn auto_save(&mut self, now: Instant) -> (bool, Option<Instant>) {
        if self.cfg.editor.auto_save != AutoSave::AfterDelay || !self.may_auto_save() {
            return (false, None);
        }
        let delay = Duration::from_millis(self.cfg.editor.auto_save_delay_ms);
        let (mut due, mut next) = (Vec::new(), None::<Instant>);
        for i in 0..self.docs.len() {
            let Some(at) = self.docs[i].edited.map(|t| t + delay) else {
                continue;
            };
            if at > now {
                next = Some(next.map_or(at, |n| n.min(at)));
            } else if self.may_save_unasked(i) {
                due.push(i);
            }
        }
        self.write_docs(&due, false, false);
        (!due.is_empty(), next)
    }

    /// The editor or the window lost the keyboard: saves every document, not only the one in front,
    /// since one may have been passed over the last time.
    pub fn left_editor(&mut self) {
        if self.cfg.editor.auto_save == AutoSave::OnFocusChange && self.may_auto_save() {
            let all = 0..self.docs.len();
            let due: Vec<_> = all.filter(|i| self.may_save_unasked(*i)).collect();
            self.write_docs(&due, true, false);
        }
    }

    /// Not under a question or review, which may be about a document, nor beside a job that writes.
    fn may_auto_save(&self) -> bool {
        matches!(self.overlay, Overlay::None) && !self.writing()
    }

    /// Whether document `i` is to be saved and the user's own save would have nothing to ask. Not if
    /// the file is gone either: one that was deleted must not come back unasked. Nor one of the
    /// app's own files: half a line in one would count at once.
    fn may_save_unasked(&self, i: usize) -> bool {
        let doc = &self.docs[i];
        doc.edited.is_some() && doc.dirty() && doc.same_on_disk() && !self.is_settings_file(i)
    }

    /// Whether document `i` is one of the app's own files, which count as soon as they are saved.
    fn is_settings_file(&self, i: usize) -> bool {
        let path = &self.docs[i].path;
        let own = [
            self.cfg_path.clone(),
            self.keys_path(),
            self.extension_settings_path(),
        ];
        own.iter().any(|own| is_really(own, path))
    }

    /// `path` was saved by the user: if it is one of the app's own files, it counts from now on.
    pub fn saved(&mut self, path: &Path) {
        if is_really(&self.keys_path(), path) {
            self.load_keys();
        } else if is_really(&self.cfg_path, path) {
            self.load_cfg();
        } else if is_really(&self.extension_settings_path(), path) {
            self.tell_extension_settings();
        }
    }

    /// Saves every document, and closes them with `close`. Asks about the first that needs it: for an
    /// untitled one its answer goes on with the rest.
    pub fn save_all(&mut self, close: bool) {
        self.wants_saved();
        if self.refuse_saving() {
            return;
        }
        let dirty = |i: &usize| self.docs[*i].dirty();
        let dirty: Vec<_> = (0..self.docs.len()).filter(dirty).collect();
        let asks = |i: &usize| self.docs[*i].untitled || self.docs[*i].changed_on_disk();
        let (ask, ready): (Vec<_>, Vec<_>) = dirty.into_iter().partition(asks);
        let next = ask.first().map(|i| self.docs[*i].path.clone());
        self.notice = None;
        self.write_docs(&ready, true, false);
        if close {
            self.close_tabs(|d| !d.dirty());
        }
        let next = next.and_then(|path| self.docs.iter().position(|d| d.path == path));
        if let Some(i) = next {
            self.bring_to_front(i);
            self.scm.shown = None;
            if self.docs[i].untitled && self.keyboard == EDITOR {
                self.effects.push(Effect::Focus(EDITOR));
            }
            self.save(i, Then::All { close });
        }
    }

    pub fn new_untitled(&mut self) {
        let taken = |n: &usize| {
            let doc = Doc::new_untitled(*n);
            self.docs.iter().any(|d| d.path == doc.path)
        };
        let n = (1..).find(|n| !taken(n)).unwrap_or(1);
        self.docs.push(Doc {
            group: self.groups.focused,
            ..Doc::new_untitled(n)
        });
        self.show_tab(self.docs.len() - 1);
        self.effects.push(Effect::Focus("editor/code"));
    }

    /// Lets the user choose where document `i` goes. The answer comes to `save_as`; without one
    /// everything stays as it is.
    pub fn ask_save_as(&mut self, i: usize, then: Then) {
        // Also if it is refused now.
        self.wants_saved();
        if self.refuse_saving() {
            return;
        }
        // The window must not close, or ask, under the dialog.
        self.settings.closing = None;
        let doc = self.docs[i].path.clone();
        // Agents go on while the dialog is open.
        self.following.keep(&doc);
        self.docs[i].preview = false;
        self.effects.push(Effect::PickSavePath { doc, then });
    }

    /// Saves the document with path `doc` as the file `to`, which is its file from then on. Whether
    /// to replace a file that is there has been asked by the dialog.
    pub fn save_as(&mut self, doc: &Path, to: &Path, then: Then) {
        let Some(i) = self.docs.iter().position(|d| d.path == doc) else {
            let file = name(doc);
            self.notice = Some(format!("{file} is no longer open, so it was not saved."));
            return;
        };
        // Also for a job that began since: see `write`.
        if self.refuse_saving() {
            return;
        }
        // Through a link to its target, as `open_file` does. What is not there yet has no real path.
        let to = match canonical_file(to).or_else(|_| entry_path(to)) {
            Ok(to) => to,
            Err(e) => {
                self.notice = Some(format!("Could not save {}: {e}", name(to)));
                return;
            }
        };
        let mut others = self.docs.iter().enumerate().filter(|(j, _)| *j != i);
        if others.any(|(_, d)| same_file(&d.path, &to)) {
            self.notice = Some(format!(
                "{} is open in another tab. Close that tab first.",
                name(&to)
            ));
            return;
        }
        let tidied = self.tidied(i);
        let saved = self.docs[i].save_to(to.clone(), tidied);
        self.kept.append(&mut self.docs[i].kept);
        if let Err(e) = saved {
            self.notice = Some(not_saved(&name(&to), &e));
            return;
        }
        self.notice = None;
        self.learn_saved(i);
        self.tell_saved(std::slice::from_ref(&to));
        self.saved(&to);
        self.file_list.stale = true;
        self.mark_stale(&to);
        // Follow mode may have brought another to the front, which must not get the keyboard.
        self.bring_to_front(i);
        self.scm.shown = None;
        let at = self.effects.len();
        match then {
            Then::Stay => {}
            Then::CloseTab => self.close_asked(i),
            Then::All { close } => self.save_all(close),
            Then::Quit => self.go_on_quitting(),
        }
        // Not where the next question follows.
        if matches!(then, Then::Stay | Then::CloseTab) {
            self.next_wants_server();
        }
        // The editor is keyed by the path, so this is another one, and the keyboard would go to
        // whatever comes next. Before the next dialog, which may be cancelled.
        if matches!(self.overlay, Overlay::None) && self.keyboard == EDITOR {
            self.effects.insert(at, Effect::Focus("editor/code"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::on_focus;
    use crate::testing::{Fixture, link_dir, poll_until, sync, until};
    use openide_agent::config::EditorConfig;
    use openide_agent::workspace::Workspace;
    use rune::Tx;
    use std::fs;
    use std::path::PathBuf;

    const NEW: &str = "workbench.action.files.newUntitledFile";
    const SAVE: &str = "workbench.action.files.save";

    #[test]
    fn tidy_cases() {
        let with = |text, caret, trim, end| {
            tidy(text, &[caret], trim, end).map(|(text, at)| (text, at[0]))
        };
        let both = |text, caret| with(text, caret, true, true);
        assert_eq!(both("a  \nb\t", 3), Some(("a\nb\n".into(), 1)));
        for same in ["a\n", "", "\n\n", "  a\n\n b\n"] {
            assert_eq!(both(same, 0), None, "{same:?}");
        }
        // The caret stays beside the same character.
        assert_eq!(both("a \n\t\nไ b \n", 10), Some(("a\n\nไ b\n".into(), 8)));
        assert_eq!(both("a \nb", 4), Some(("a\nb\n".into(), 3)));
        assert_eq!(both(" \t", 2), Some((String::new(), 0)));
        assert_eq!(with("a ", 2, true, false), Some(("a".into(), 1)));
        assert_eq!(with("a ", 2, false, true), Some(("a \n".into(), 2)));
        assert_eq!(with("a ", 2, false, false), None);
    }

    #[test]
    fn saving_keeps_the_selection_and_every_caret() {
        for save_as in [false, true] {
            let mut f = tidying(b"a  \nb  c  \nd");
            let doc = f.ide.docs[0].path.clone();
            // "b  c" from its end, and a caret after "d".
            let text = &mut f.ide.docs[0].text;
            text.set_carets(Caret::selection(8, 4), [Caret::caret(12)]);
            match save_as {
                true => f.ide.save_as(&doc, &doc, Then::Stay),
                false => f.run(SAVE),
            }
            let text = &f.ide.docs[0].text;
            assert_eq!(text.text, "a\nb  c\nd\n");
            assert_eq!(text.carets(), [Caret::selection(6, 2), Caret::caret(8)]);
            assert!(!f.ide.docs[0].dirty() && f.ide.docs[0].edited.is_none());
        }
    }

    /// `a.txt` is open, and saving it broke off. A file with two names is written in place, and
    /// another program's lock stops that after the old text went.
    #[cfg(windows)]
    fn damaged(follow: bool) -> Fixture {
        let mut f = Fixture::new(&["a.txt"]);
        let path = f.path("a.txt");
        fs::hard_link(&path, f.path("b.txt")).unwrap();
        if follow {
            f.ide.follow.forced = Some(true);
            sync(&mut f.ide, false);
        }
        f.open("a.txt");
        let other = fs::File::open(&path).unwrap();
        other.lock().unwrap();
        f.run(SAVE);
        f
    }

    #[cfg(windows)]
    #[test]
    fn no_text_is_the_same_as_that_of_a_damaged_file() {
        let mut f = damaged(false);
        f.ide.docs[0].text.replace_text_recorded(String::new());
        assert!(f.ide.docs[0].dirty());
        f.run(SAVE);
        f.answer("openide.save.overwrite");
        assert!(!f.ide.docs[0].dirty());
    }

    #[cfg(windows)]
    #[test]
    fn follow_mode_knows_the_text_from_before_the_damage() {
        let mut f = damaged(true);
        let path = f.ide.docs[0].path.clone();
        until(&mut f.ide, false, |s| {
            let mut all = s.follow.session().iter();
            all.any(|c| c.path == path && c.before == "text\n" && c.after.is_empty())
        });
    }

    #[cfg(windows)]
    #[test]
    fn a_text_whose_file_was_damaged_is_kept_and_asked_about() {
        let mut f = damaged(false);
        let path = f.path("a.txt");
        let said = f.ide.notice.clone().unwrap();
        assert!(said.contains("may be damaged now"), "{said}");
        assert_eq!(fs::read(&path).unwrap(), b"");
        // As after any news of a change on the disk.
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.docs[0].text.text, "text\n");
        assert!(f.ide.docs[0].dirty());
        f.run(SAVE);
        assert!(f.asks());
        f.answer("openide.save.overwrite");
        assert_eq!(fs::read(&path).unwrap(), b"text\n");
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn save_all_on_quit_tidies() {
        let mut f = tidying(b"a ");
        f.edit();
        f.run("workbench.action.closeWindow");
        f.answer("openide.quit.saveAll");
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"new a\n");
    }

    /// `a.txt` with these bytes, open, and both settings on.
    fn tidying(bytes: &[u8]) -> Fixture {
        let mut f = Fixture::new(&["a.txt"]);
        fs::write(f.path("a.txt"), bytes).unwrap();
        f.open("a.txt");
        f.ide.cfg.editor.trim_trailing_whitespace = true;
        f.ide.cfg.editor.insert_final_newline = true;
        f
    }

    #[test]
    fn saving_tidies_and_undo_gives_it_back() {
        let mut f = tidying(b"a  \nb");
        f.ide.docs[0].text.set_caret(5);
        f.edit();
        f.run(SAVE);
        let read = |f: &Fixture| fs::read_to_string(f.path("a.txt")).unwrap();
        assert_eq!(read(&f), "a\nbnew\n");
        let doc = &mut f.ide.docs[0];
        assert_eq!((doc.text.text.as_str(), doc.text.focus), ("a\nbnew\n", 6));
        assert!(!doc.dirty() && !doc.changed_on_disk());
        doc.text.undo();
        assert_eq!(doc.text.text, "a  \nbnew ");
        assert!(doc.dirty());
        doc.text.undo();
        assert_eq!(doc.text.text, "a  \nb");
        assert_eq!(read(&f), "a\nbnew\n");
        // Follow mode knows it for the user's work.
        assert!(f.ide.follow.knows(&f.ide.docs[0].path));
    }

    #[test]
    fn crlf_files_stay_crlf_when_tidied() {
        let mut f = tidying(b"a \r\nb");
        assert!(!f.ide.docs[0].dirty());
        f.run(SAVE);
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"a\r\nb\r\n");
    }

    #[test]
    fn with_both_off_the_bytes_are_untouched() {
        let mut f = tidying(b"a \r\nb\t");
        f.ide.cfg.editor = Default::default();
        f.run(SAVE);
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"a \r\nb\t");
        assert!(!f.ide.docs[0].text.has_history());
    }

    #[test]
    fn save_as_tidies_too() {
        let mut f = tidying(b"a ");
        let doc = f.ide.docs[0].path.clone();
        f.ide.save_as(&doc, &f.path("b.txt"), Then::Stay);
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"a ");
        assert_eq!(fs::read(f.path("b.txt")).unwrap(), b"a\n");
    }

    #[test]
    fn a_save_that_fails_leaves_the_text() {
        let mut f = tidying(b"a ");
        let doc = f.ide.docs[0].path.clone();
        fs::create_dir(f.path("dir")).unwrap();
        f.ide.save_as(&doc, &f.path("dir"), Then::Stay);
        assert!(f.ide.notice.is_some());
        assert_eq!(f.ide.docs[0].text.text, "a ");
        assert!(!f.ide.docs[0].text.has_history());
    }

    #[test]
    fn only_a_save_tidies() {
        let mut f = tidying(b"a ");
        // What another program or an agent writes is read as it is.
        fs::write(f.path("a.txt"), "ab ").unwrap();
        poll_until(&mut f.ide, |s| s.docs[0].text.text == "ab ");
        // Search and replace over files changes the matches and nothing else.
        f.run("workbench.action.replaceInFiles");
        f.ide.search.query = rune::TextEdit::new("ab");
        f.ide.search.replace = rune::TextEdit::new("cd");
        f.ide.run_search();
        poll_until(&mut f.ide, |s| !s.search.running());
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        poll_until(&mut f.ide, |s| !s.bulk.running());
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"cd ");
        assert_eq!(f.ide.docs[0].text.text, "cd ");
        assert!(!f.ide.docs[0].dirty());
    }

    /// Files with `text\n`, open and edited at the time that comes back, with this auto save.
    fn auto(how: AutoSave, files: &[&str]) -> (Fixture, Instant) {
        let mut f = Fixture::new(files);
        f.ide.cfg.editor.auto_save = how;
        let t = Instant::now();
        for file in files {
            f.open(file);
            f.edit();
            f.ide.docs.last_mut().unwrap().edited = Some(t);
        }
        (f, t)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn disk(f: &Fixture, name: &str) -> String {
        fs::read_to_string(f.path(name)).unwrap()
    }

    const NOTHING: (bool, Option<Instant>) = (false, None);

    #[test]
    fn off_saves_nothing() {
        assert_eq!(EditorConfig::default().auto_save, AutoSave::Off);
        let (mut f, t) = auto(AutoSave::Off, &["a.txt"]);
        assert_eq!(f.ide.tick(t + ms(90_000)), NOTHING);
        f.ide.left_editor();
        assert_eq!(disk(&f, "a.txt"), "text\n");
        assert!(f.ide.docs[0].dirty());
        // Each of the two ways does only its own.
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        f.ide.left_editor();
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        assert_eq!(f.ide.tick(t + ms(90_000)), NOTHING);
        assert!(f.ide.docs[0].dirty());
    }

    #[test]
    fn after_a_delay_it_saves_once() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt"]);
        f.ide.notice = Some("Replaced 3 places in 1 file.".into());
        let next = t + ms(1000);
        assert_eq!(f.ide.tick(t + ms(500)), (false, Some(next)));
        assert!(f.ide.docs[0].dirty());
        assert_eq!(f.ide.tick(next), (true, None));
        assert_eq!(disk(&f, "a.txt"), "new text\n");
        assert!(!f.ide.docs[0].dirty() && !f.ide.docs[0].changed_on_disk());
        assert_eq!(f.ide.tick(t + ms(5000)), NOTHING);
        // What another part of the app had to say is not for this to take away.
        assert!(f.ide.notice.is_some());
        f.ide.docs[0].text.undo();
        assert_eq!(f.ide.docs[0].text.text, "text\n");
    }

    #[test]
    fn typing_puts_the_save_off() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt", "b.txt"]);
        f.ide.docs[0].edited = Some(t + ms(900));
        assert_eq!(f.ide.tick(t + ms(1000)), (true, Some(t + ms(1900))));
        assert!(f.ide.docs[0].dirty() && !f.ide.docs[1].dirty());
        f.ide.docs[0].edited = Some(t + ms(1800));
        assert_eq!(f.ide.tick(t + ms(1900)), (false, Some(t + ms(2800))));
        assert_eq!(f.ide.tick(t + ms(2800)), (true, None));
        // Typed back to what is saved: nothing is written.
        f.edit();
        f.ide.docs[1].text.undo();
        fs::remove_file(f.path("b.txt")).unwrap();
        assert_eq!(f.ide.tick(t + ms(90_000)), NOTHING);
        assert!(!f.path("b.txt").exists());
    }

    #[test]
    fn it_never_overwrites_a_file_that_changed() {
        for how in [AutoSave::AfterDelay, AutoSave::OnFocusChange] {
            let (mut f, t) = auto(how, &["a.txt"]);
            f.ide.tick(t + ms(999));
            fs::write(f.path("a.txt"), "outside").unwrap();
            assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
            f.ide.left_editor();
            assert_eq!(disk(&f, "a.txt"), "outside");
            assert_eq!(f.ide.docs[0].text.text, "new text\n");
            assert!(f.ide.docs[0].dirty() && !f.asks());
            // The user's own save asks, as ever.
            f.run(SAVE);
            assert!(f.asks());
            assert_eq!(f.ide.tick(t + ms(3000)), NOTHING);
            f.answer("openide.confirm.cancel");
            assert_eq!(f.ide.tick(t + ms(4000)), NOTHING);
            assert_eq!(disk(&f, "a.txt"), "outside");
        }
    }

    #[test]
    fn it_does_not_bring_back_a_deleted_file() {
        for how in [AutoSave::AfterDelay, AutoSave::OnFocusChange] {
            let (mut f, t) = auto(how, &["a.txt", "dir/b.txt"]);
            fs::remove_file(f.path("a.txt")).unwrap();
            fs::remove_dir_all(f.path("dir")).unwrap();
            assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
            f.ide.left_editor();
            assert!(!f.path("a.txt").exists() && !f.path("dir").exists());
            assert!(f.ide.docs.iter().all(Doc::dirty) && f.ide.notice.is_none());
            // A folder in its place is no file to write either.
            fs::create_dir(f.path("a.txt")).unwrap();
            f.ide.tick(t + ms(3000));
            f.ide.left_editor();
            assert!(f.ide.docs[0].dirty() && f.ide.notice.is_none());
        }
    }

    #[test]
    fn settings_files_are_not_saved_while_typing() {
        let mut f = Fixture::new(&[]);
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        let cfg = f.dir.path().join("cfg");
        const OWN: [&str; 3] = [
            "config.json",
            "keybindings.json",
            "extensions-data/User/settings.json",
        ];
        fs::create_dir_all(cfg.join("extensions-data/User")).unwrap();
        for name in OWN {
            fs::write(cfg.join(name), "{}").unwrap();
            f.ide.open_file(&cfg.join(name));
            f.edit();
        }
        let later = Instant::now() + ms(2000);
        assert_eq!(f.ide.tick(later), NOTHING);
        assert_eq!(fs::read_to_string(cfg.join("config.json")).unwrap(), "{}");
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        f.ide.left_editor();
        on_focus(&mut f.ide, false, &mut Tx::default());
        assert!(f.ide.docs.iter().all(Doc::dirty));
        for name in OWN {
            assert_eq!(fs::read_to_string(cfg.join(name)).unwrap(), "{}");
        }
    }

    #[test]
    fn leaving_the_editor_saves_every_document() {
        let (mut f, _) = auto(AutoSave::OnFocusChange, &["a.txt", "b.txt"]);
        let out = outside(&mut f);
        f.edit();
        // Quick open has the keyboard: made up for the next time.
        f.run("workbench.action.quickOpen");
        f.ide.left_editor();
        assert!(f.ide.docs.iter().all(Doc::dirty));
        f.ide.overlay = Overlay::None;
        on_focus(&mut f.ide, false, &mut Tx::default());
        assert!(!f.ide.docs.iter().any(Doc::dirty));
        assert_eq!(disk(&f, "a.txt"), "new text\n");
        assert_eq!(disk(&f, "b.txt"), "new text\n");
        assert_eq!(fs::read_to_string(out).unwrap(), "new one\n");
    }

    #[test]
    fn it_leaves_untitled_documents_alone() {
        for how in [AutoSave::AfterDelay, AutoSave::OnFocusChange] {
            let (mut f, _) = auto(how, &[]);
            untitled(&mut f);
            assert_eq!(f.ide.tick(Instant::now() + ms(2000)), NOTHING);
            f.ide.left_editor();
            assert!(f.ide.docs[0].untitled && f.ide.docs[0].dirty());
            assert!(!Path::new("Untitled-1").exists() && !f.path("Untitled-1").exists());
            assert!(effects(&mut f).is_empty() && f.ide.notice.is_none());
        }
    }

    #[test]
    fn leaving_the_editor_saves_and_tidies() {
        let mut f = tidying(b"a  \nb  c  ");
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        f.edit();
        // "b  c", from its end: what is selected can go to the agent, also after this.
        f.ide.docs[0].text.set_selection(12, 8);
        f.ide.left_editor();
        assert_eq!(disk(&f, "a.txt"), "new a\nb  c\n");
        let text = &f.ide.docs[0].text;
        assert_eq!((text.anchor, text.focus), (10, 6));
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn after_a_delay_nothing_is_trimmed() {
        let mut f = tidying(b"a  \nb");
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        f.edit();
        f.ide.docs[0].text.set_selection(5, 7);
        assert!(f.ide.tick(Instant::now() + ms(1000)).0);
        assert_eq!(disk(&f, "a.txt"), "new a  \nb");
        let text = &f.ide.docs[0].text;
        assert_eq!((text.anchor, text.focus), (5, 7));
    }

    #[test]
    fn a_failure_is_said_once() {
        for how in [AutoSave::AfterDelay, AutoSave::OnFocusChange] {
            let (mut f, t) = auto(how, &["a.txt"]);
            let read_only = |on| {
                let mut rights = fs::metadata(f.dir.path().join("work/a.txt"))
                    .unwrap()
                    .permissions();
                rights.set_readonly(on);
                fs::set_permissions(f.dir.path().join("work/a.txt"), rights).unwrap();
            };
            read_only(true);
            let go = |s: &mut Ide, at| {
                let got = s.tick(at);
                s.left_editor();
                got
            };
            go(&mut f.ide, t + ms(1000));
            let said = f.ide.notice.take().unwrap();
            assert!(said.starts_with("Could not save a.txt: "), "{said}");
            assert!(f.ide.docs[0].dirty());
            assert_eq!(f.ide.docs[0].text.text, "new text\n");
            for later in [1001, 2000, 90_000] {
                assert_eq!(go(&mut f.ide, t + ms(later)), NOTHING);
                assert!(f.ide.notice.is_none());
            }
            // The next edit has it tried again.
            f.ide.docs[0].edited = Some(t);
            go(&mut f.ide, t + ms(1000));
            assert!(f.ide.notice.is_some());
            read_only(false);
            f.ide.docs[0].edited = Some(t);
            go(&mut f.ide, t + ms(1000));
            assert!(!f.ide.docs[0].dirty() && f.ide.notice.is_none());
        }
    }

    #[test]
    fn files_that_fail_together_are_all_named() {
        let names = ["a.txt", "b.txt", "c.txt", "d.txt"];
        let (mut f, t) = auto(AutoSave::AfterDelay, &names);
        let lock = |file: &str, on| {
            let path = f.dir.path().join("work").join(file);
            let mut rights = fs::metadata(&path).unwrap().permissions();
            rights.set_readonly(on);
            fs::set_permissions(path, rights).unwrap();
        };
        names.iter().for_each(|n| lock(n, true));
        f.ide.tick(t + ms(1000));
        let said = "Could not save 4 files: a.txt, b.txt, c.txt and 1 more.";
        assert_eq!(f.ide.notice.as_deref(), Some(said));
        names.iter().for_each(|n| lock(n, false));
        // It stays until the last of them is saved.
        for i in 0..4 {
            assert_eq!(f.ide.notice.as_deref(), Some(said));
            f.ide.docs[i].edited = Some(t);
            f.ide.tick(t + ms(1000));
        }
        assert_eq!(f.ide.notice, None);
    }

    #[test]
    fn a_save_follows_its_document() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt", "b.txt"]);
        f.ide.docs[1].edited = Some(t + ms(500));
        f.ide.rename("a.txt", "c.txt");
        f.ide.move_tab(0, 0, 1);
        assert_eq!(f.names(), ["b.txt", "c.txt"]);
        assert_eq!(f.ide.tick(t + ms(1000)), (true, Some(t + ms(1500))));
        assert_eq!(disk(&f, "c.txt"), "new text\n");
        assert!(!f.path("a.txt").exists());
        assert_eq!(disk(&f, "b.txt"), "text\n");
        assert_eq!(f.ide.tick(t + ms(1500)), (true, None));
        assert_eq!(disk(&f, "b.txt"), "new text\n");
    }

    #[test]
    fn it_waits_for_a_copy() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt"]);
        let from = f.path("a.txt");
        f.ide.paste_entries(vec![from]);
        assert!(f.ide.writing());
        assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
        assert!(f.ide.docs[0].dirty());
        poll_until(&mut f.ide, |s| !s.writing());
        assert_eq!(f.ide.tick(t + ms(2000)), (true, None));
    }

    #[test]
    fn the_users_save_tidies_after_one_that_did_not() {
        let mut f = tidying(b"a  \nb");
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        f.edit();
        assert!(f.ide.tick(Instant::now() + ms(1000)).0);
        assert_eq!(disk(&f, "a.txt"), "new a  \nb");
        f.run(SAVE);
        assert_eq!(disk(&f, "a.txt"), "new a\nb\n");
        assert!(!f.ide.docs[0].dirty());
    }

    #[test]
    fn a_change_of_the_setting_counts_for_what_waits() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt"]);
        assert_eq!(f.ide.tick(t), (false, Some(t + ms(1000))));
        f.ide.cfg.editor.auto_save = AutoSave::Off;
        assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
        assert!(f.ide.docs[0].dirty());
        f.ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        f.ide.cfg.editor.auto_save_delay_ms = 5000;
        assert_eq!(f.ide.tick(t + ms(2000)), (false, Some(t + ms(5000))));
        assert_eq!(f.ide.tick(t + ms(5000)), (true, None));
    }

    #[test]
    fn the_window_wakes_for_the_next_save_and_no_other_time() {
        let (f, t) = auto(AutoSave::AfterDelay, &["a.txt"]);
        let mut rt = crate::testing::window(f.ide);
        rt.poll = Some(|s: &mut Ide, _, tx| crate::app::timers(s, tx));
        rt.state.cfg.editor.auto_save_delay_ms = 60_000;
        rt.frame(0.01);
        let wake = |rt: &rune::Runtime<Ide>| rt.wake_deadline().map(|at| at - rt.clock);
        let first = wake(&rt).unwrap();
        assert!((50.0..=60.0).contains(&first), "{first}");
        // Another edit puts it off.
        rt.state.docs[0].edited = Some(t + ms(20_000));
        rt.frame(0.01);
        assert!(wake(&rt).unwrap() > first + 15.0);
        // Nothing is left to do.
        rt.state.docs[0].edited = None;
        rt.frame(0.01);
        assert_eq!(wake(&rt), None);
    }

    #[test]
    fn it_waits_for_questions_and_jobs() {
        let (mut f, t) = auto(AutoSave::AfterDelay, &["a.txt", "b.txt"]);
        f.ide.close_tab(0);
        assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
        assert!(f.asks() && f.ide.docs[0].dirty());
        f.answer("openide.confirm.cancel");
        // A replace job over another file.
        fs::write(f.path("c.txt"), "needle\n").unwrap();
        f.run("workbench.action.replaceInFiles");
        f.ide.search.query = rune::TextEdit::new("needle");
        f.ide.run_search();
        poll_until(&mut f.ide, |s| !s.search.running());
        f.run("search.action.replaceAll");
        f.answer("openide.bulk.confirm");
        assert!(f.ide.writing());
        let notice = f.ide.notice.clone();
        assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
        assert!(f.ide.docs[0].dirty() && f.ide.notice == notice);
        poll_until(&mut f.ide, |s| !s.writing());
        assert_eq!(f.ide.tick(t + ms(2000)), (true, None));
        assert!(!f.ide.docs.iter().any(Doc::dirty));
    }

    #[test]
    fn what_was_not_to_be_saved_is_not_saved_as_the_window_goes() {
        for how in [AutoSave::AfterDelay, AutoSave::OnFocusChange] {
            let (mut f, t) = auto(how, &["a.txt"]);
            f.run("workbench.action.closeWindow");
            f.answer("openide.quit.discard");
            f.ide.run_effects(&mut Tx::default());
            // The window polls once more, and loses the keyboard.
            assert_eq!(f.ide.tick(t + ms(2000)), NOTHING);
            on_focus(&mut f.ide, false, &mut Tx::default());
            assert_eq!(disk(&f, "a.txt"), "text\n");
        }
    }

    #[test]
    fn follow_mode_does_not_show_auto_saves() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("a.txt"), "text\n").unwrap();
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        ide.open_folder(work);
        ide.follow.forced = Some(true);
        ide.cfg.editor.auto_save = AutoSave::AfterDelay;
        until(&mut ide, false, |s| s.file_list.has("").is_some());
        let mut f = Fixture { dir, ide };
        f.open("a.txt");
        // `true`: the keyboard is in the editor, so nothing comes to the front.
        for n in 1..=5 {
            f.edit();
            f.ide.docs[0].text.set_selection(1, 3);
            assert!(f.ide.tick(Instant::now() + ms(1000)).0);
            // Some of the news comes only after the next save.
            if n % 2 == 0 {
                sync(&mut f.ide, true);
            }
        }
        sync(&mut f.ide, true);
        assert!(f.ide.follow.session().is_empty());
        // Nor was it read again, which would be an undo step and move the selection.
        let text = &mut f.ide.docs[0].text;
        assert_eq!((text.anchor, text.focus), (1, 3));
        assert_eq!(disk(&f, "a.txt"), f.ide.docs[0].text.text);
        // An agent's change of the same file still shows.
        fs::write(f.path("a.txt"), "agent\n").unwrap();
        sync(&mut f.ide, true);
        assert_eq!(f.ide.follow.session().len(), 1);
    }

    #[test]
    fn typing_and_leaving_in_the_window() {
        use crate::testing::click;
        use rune::{Key, KeyEvent, Mods};
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        f.open("b.txt");
        f.ide.open_for_user(&f.path("a.txt"));
        let path = f.path("a.txt");
        let read = || fs::read_to_string(&path).unwrap();
        let mut rt = crate::testing::window(f.ide);
        rt.poll = Some(|s: &mut Ide, _, tx| crate::app::timers(s, tx));
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.1);
        let press = |rt: &mut rune::Runtime<Ide>, key| {
            let mods = Mods::NONE;
            rt.key(KeyEvent { key, mods });
            rt.frame(0.05);
        };
        press(&mut rt, Key::Text("x".into()));
        let i = rt.state.active.unwrap();
        assert!(rt.state.docs[i].edited.is_some() && read() == "text\n");
        rt.update(|_, tx| tx.focus("agent/input", false));
        settle(&mut rt);
        assert_eq!(read(), "xtext\n");
        // Another tab comes to the front.
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.1);
        press(&mut rt, Key::Text("y".into()));
        assert!(rt.state.docs[i].dirty());
        click(&mut rt, "t-b.txt");
        rt.frame(0.1);
        rt.update(|_, tx| tx.focus("agent/input", false));
        settle(&mut rt);
        assert!(!rt.state.docs[i].dirty() && read().contains('y'));
    }

    /// The window with `a.txt` ("text") in front and the keyboard in it, both kinds of tidying on,
    /// and auto save on leaving the editor.
    fn leaving(f: Fixture) -> rune::Runtime<Ide> {
        let mut f = f;
        f.ide.cfg.editor.auto_save = AutoSave::OnFocusChange;
        f.ide.cfg.editor.trim_trailing_whitespace = true;
        f.ide.cfg.editor.insert_final_newline = true;
        f.ide.open_for_user(&f.path("a.txt"));
        let mut rt = crate::testing::window(f.ide);
        rt.poll = Some(|s: &mut Ide, _, tx| {
            let hit = crate::app::timers(s, tx);
            s.run_effects(tx);
            hit
        });
        std::mem::forget(f.dir); // it outlives the window; the system clears it
        settle(&mut rt);
        rt
    }

    #[test]
    fn moving_between_groups_is_not_leaving_the_editor() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("b.txt");
        let path = f.path("a.txt");
        let read = || std::fs::read_to_string(&path).unwrap();
        let mut rt = leaving(f);
        command(&mut rt, "workbench.action.splitEditor");
        press(&mut rt, rune::Key::Text("x".into()));
        let at = [
            "workbench.action.focusFirstEditorGroup",
            "workbench.action.focusSecondEditorGroup",
            "workbench.action.moveEditorToPreviousGroup",
            "workbench.action.splitEditor",
        ];
        for id in at {
            command(&mut rt, id);
            assert!(!rt.state.left, "{id}");
            assert_eq!(read(), "text\n", "{id}");
        }
        for key in ["editor/code", "editor2/code"] {
            crate::testing::click(&mut rt, key);
            settle(&mut rt);
            assert_eq!(read(), "text\n", "{key}");
        }
        rt.update(|_, tx| tx.focus("agent/input", false));
        settle(&mut rt);
        assert_eq!(read(), "xtext\n");
    }

    fn settle(rt: &mut rune::Runtime<Ide>) {
        for _ in 0..5 {
            rt.frame(0.1);
            // Here no window says that the frame was shown.
            for id in rt.core_mut().take_after_presented() {
                let shown = rune::PresentedOutcome::Presented(None);
                rt.core_mut().answer_after_presented(id, shown);
            }
        }
    }

    fn press(rt: &mut rune::Runtime<Ide>, key: rune::Key) {
        let mods = rune::Mods::NONE;
        rt.key(rune::KeyEvent { key, mods });
        rt.frame(0.05);
    }

    fn command(rt: &mut rune::Runtime<Ide>, id: &str) {
        rt.update(|s, tx| crate::app::run_command(s, id, tx));
        settle(rt);
    }

    #[test]
    fn the_find_bar_is_no_leaving() {
        use rune::Key;
        let mut rt = leaving(Fixture::new(&["a.txt"]));
        let path = rt.state.docs[0].path.clone();
        let read = || fs::read_to_string(&path).unwrap();
        press(&mut rt, Key::Text("foo ".into()));
        press(&mut rt, Key::Enter);
        command(&mut rt, "actions.find");
        assert!(rt.state.find.is_some());
        press(&mut rt, Key::Text("t".into()));
        let find = rt.state.find.as_ref().unwrap();
        assert_eq!(find.query.text, "t", "the bar has no keyboard");
        assert_eq!(rt.state.docs[0].text.text, "foo \ntext\n");
        assert_eq!(read(), "text\n");
        command(&mut rt, "closeFindWidget");
        assert_eq!(read(), "text\n");
        // From the bar out of the pane it is one.
        command(&mut rt, "editor.action.startFindReplaceAction");
        let find = rt.state.find.as_mut().unwrap();
        // Not new ones, which would not have the keyboard.
        find.query.replace_text("text");
        find.replace.as_mut().unwrap().replace_text("word");
        command(&mut rt, "editor.action.replaceAll");
        assert_eq!(read(), "text\n");
        rt.update(|_, tx| tx.focus("agent/input", false));
        settle(&mut rt);
        assert_eq!(read(), "foo\nword\n");
        assert!(!rt.state.docs[0].dirty());
    }

    #[test]
    fn overlays_and_tabs_are_no_leaving() {
        use rune::Key;
        let f = Fixture::new(&["a.txt", "b.txt"]);
        let mut f = f;
        f.open("b.txt");
        let mut rt = leaving(f);
        let i = rt.state.active.unwrap();
        let path = rt.state.docs[i].path.clone();
        let read = || fs::read_to_string(&path).unwrap();
        press(&mut rt, Key::Text("foo ".into()));
        press(&mut rt, Key::Enter);
        for (open, close) in [
            ("workbench.action.quickOpen", None),
            ("workbench.action.showCommands", None),
            (
                "openide.inlineEdit.start",
                Some("openide.inlineEdit.reject"),
            ),
        ] {
            rt.state.docs[i].text.set_selection(0, 3);
            command(&mut rt, open);
            assert!(!matches!(rt.state.overlay, Overlay::None), "{open}");
            match close {
                Some(id) => command(&mut rt, id),
                None => press(&mut rt, Key::Escape),
            }
            settle(&mut rt);
            assert!(matches!(rt.state.overlay, Overlay::None), "{open}");
            assert_eq!(
                crate::testing::place(&mut rt),
                crate::commands::Place::Editor
            );
            assert_eq!(read(), "text\n", "{open}");
        }
        // Rune's own menu.
        let (x, y) = rt.find("editor/code").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        settle(&mut rt);
        press(&mut rt, Key::Escape);
        settle(&mut rt);
        assert_eq!(read(), "text\n");
        crate::testing::click(&mut rt, "t-b.txt");
        settle(&mut rt);
        assert_eq!(rt.state.active, Some(0));
        assert_eq!(read(), "text\n");
        assert_eq!(rt.state.docs[i].text.text, "foo \ntext\n");
        rt.update(|_, tx| tx.focus("agent/input", false));
        settle(&mut rt);
        assert_eq!(read(), "foo\ntext\n");
    }

    #[test]
    fn opening_a_menu_is_not_leaving_the_editor() {
        use rune::Key;
        let mut rt = leaving(Fixture::new(&["a.txt"]));
        let path = rt.state.docs[0].path.clone();
        let read = || fs::read_to_string(&path).unwrap();
        press(&mut rt, Key::Text("foo ".into()));
        press(&mut rt, Key::Enter);
        // By the mouse, and by F10, which first goes to the bar without a menu.
        for by_key in [false, true] {
            if by_key {
                press(&mut rt, Key::Function(10));
                settle(&mut rt);
                assert_eq!(read(), "text\n");
                press(&mut rt, Key::Down);
            } else {
                crate::testing::click(&mut rt, "menu/view");
            }
            settle(&mut rt);
            assert!(matches!(rt.state.overlay, Overlay::Menu(_)), "{by_key}");
            assert_eq!(read(), "text\n");
            press(&mut rt, Key::Escape);
            settle(&mut rt);
            assert_eq!(
                crate::testing::place(&mut rt),
                crate::commands::Place::Editor
            );
            assert_eq!(read(), "text\n");
        }
        assert!(!rt.state.left && !rt.state.settling);
        // A row that goes elsewhere is a leaving.
        crate::testing::click(&mut rt, "menu/view");
        settle(&mut rt);
        crate::testing::click(&mut rt, "menu/workbench.view.explorer");
        settle(&mut rt);
        assert_eq!(read(), "foo\ntext\n");
    }

    #[test]
    fn leaving_through_an_overlay_saves_once_it_is_closed() {
        for (open, to) in [
            ("workbench.action.showCommands", "agent/input"),
            ("workbench.action.quickOpen", "explorer/tree"),
        ] {
            let mut rt = leaving(Fixture::new(&["a.txt"]));
            let path = rt.state.docs[0].path.clone();
            let read = || fs::read_to_string(&path).unwrap();
            press(&mut rt, rune::Key::Text("foo ".into()));
            press(&mut rt, rune::Key::Enter);
            // Back to the editor, which is none.
            command(&mut rt, open);
            press(&mut rt, rune::Key::Escape);
            settle(&mut rt);
            assert_eq!(read(), "text\n", "{open}");
            assert!(!rt.state.left && !rt.state.settling);
            command(&mut rt, open);
            assert_eq!(read(), "text\n", "{open}");
            rt.update(|s, tx| {
                s.overlay = Overlay::None;
                tx.focus(to, false);
            });
            settle(&mut rt);
            assert_eq!(read(), "foo\ntext\n", "{open}");
        }
    }

    #[test]
    fn a_refused_overwrite_forgets_its_document() {
        let (mut f, _) = auto(AutoSave::Off, &["a.txt", "b.txt"]);
        f.edit();
        let a = f.path("a.txt");
        fs::write(&a, "from elsewhere").unwrap();
        let i = f.ide.docs.iter().position(|d| name(&d.path) == "a.txt");
        let i = i.unwrap();
        f.ide.active = Some(i);
        f.run("workbench.action.files.save");
        assert!(matches!(f.ide.overlay, Overlay::Confirm(_)));
        f.ide.bulk = crate::bulk::Bulk::busy();
        f.ide.overlay = Overlay::None;
        f.ide.overwrite();
        assert_eq!(disk(&f, "a.txt"), "from elsewhere");
        f.ide.bulk = Default::default();
        f.ide.active = Some(1 - i);
        f.ide.docs[1 - i].text.replace_text("other");
        f.ide.revert();
        assert_eq!(f.ide.docs[1 - i].text.text, "text\n");
        assert_eq!(f.ide.docs[i].text.text, "new text\n");
    }

    #[test]
    fn a_failed_overwrite_knows_no_more_of_the_disk() {
        let (mut f, _) = auto(AutoSave::Off, &["a.txt"]);
        let a = f.path("a.txt");
        fs::write(&a, "from elsewhere").unwrap();
        f.run("workbench.action.files.save");
        let read_only = |on| {
            let mut rights = fs::metadata(&a).unwrap().permissions();
            rights.set_readonly(on);
            fs::set_permissions(&a, rights).unwrap();
        };
        read_only(true);
        f.ide.overwrite();
        read_only(false);
        assert!(f.ide.notice.take().unwrap().starts_with("Could not save"));
        // Back at the text the disk had when it was read: that is not what is there.
        f.ide.docs[0].text.replace_text("text\n");
        assert!(f.ide.docs[0].changed_on_disk());
        f.ide.overlay = Overlay::None;
        f.run("workbench.action.files.save");
        assert_eq!(disk(&f, "a.txt"), "from elsewhere");
    }

    #[test]
    fn a_notice_of_a_kept_file_stays_until_it_is_dismissed() {
        let (mut f, _) = auto(AutoSave::Off, &["a.txt", "b.txt"]);
        let said = "OpenIDE left a copy of a.txt at x.";
        f.ide.docs[0].kept.push(said.to_owned());
        f.edit();
        f.run("workbench.action.files.save");
        f.ide.docs[1].kept.push("later".to_owned());
        f.ide.active = Some(0);
        f.edit();
        f.run("workbench.action.files.save");
        f.ide.show_tab(1);
        f.edit();
        f.run("workbench.action.files.save");
        f.run("notifications.clearAll");
        assert_eq!(f.ide.kept.len(), 2);
        assert!(f.ide.kept.contains(&said.to_owned()) && f.ide.notice.is_none());
        let mut rt = crate::testing::window(f.ide);
        rt.frame(0.1);
        assert!(rt.find("notice/kept").is_some());
        crate::testing::click(&mut rt, "notice/kept-close");
        rt.frame(0.1);
        assert!(rt.state.kept.is_empty() && rt.find("notice/kept").is_none());
    }

    #[test]
    fn the_window_stays_to_tell_of_a_kept_file() {
        let (mut f, _) = auto(AutoSave::Off, &["a.txt"]);
        f.ide.docs[0].kept.push("left".to_owned());
        f.ide.save_all_and_quit();
        assert!(!f.ide.docs[0].dirty() && !effects(&mut f).contains(&Effect::CloseWindow));
        f.ide.save_all_and_quit();
        assert!(effects(&mut f).contains(&Effect::CloseWindow));
    }

    #[test]
    fn it_stays_also_if_a_dialog_came_between() {
        let (mut f, _) = auto(AutoSave::Off, &["a.txt"]);
        f.ide.docs[0].kept.push("left".to_owned());
        let doc = untitled(&mut f);
        f.run("openide.quit.saveAll");
        assert_eq!(effects(&mut f), [asked("Untitled-1", Then::Quit)]);
        f.ide.save_as(&doc, &f.path("n.txt"), Then::Quit);
        assert!(f.ide.docs.iter().all(|d| !d.dirty()) && f.ide.kept == ["left"]);
        assert!(!effects(&mut f).contains(&Effect::CloseWindow));
    }

    fn effects(f: &mut Fixture) -> Vec<Effect> {
        std::mem::take(&mut f.ide.effects)
    }

    fn asked(doc: &str, then: Then) -> Effect {
        let doc = PathBuf::from(doc);
        Effect::PickSavePath { doc, then }
    }

    /// An untitled document with "new " in it.
    fn untitled(f: &mut Fixture) -> PathBuf {
        f.run(NEW);
        f.edit();
        effects(f);
        f.ide.active_doc().unwrap().path.clone()
    }

    /// `out.txt` beside the open folder, open in a tab.
    fn outside(f: &mut Fixture) -> PathBuf {
        let path = f.ide.folder.as_ref().unwrap().with_file_name("out.txt");
        fs::write(&path, "one\n").unwrap();
        f.ide.open_for_user(&path);
        path
    }

    #[test]
    fn untitled_documents_have_their_own_names() {
        let mut f = Fixture::new(&[]);
        f.run(NEW);
        assert_eq!(effects(&mut f), [Effect::Focus("editor/code")]);
        f.run(NEW);
        assert_eq!(f.names(), ["Untitled-1", "Untitled-2"]);
        assert_eq!(f.ide.active, Some(1));
        f.ide.close_tab(0);
        f.run(NEW);
        assert_eq!(f.names(), ["Untitled-2", "Untitled-1"]);
    }

    #[test]
    fn an_untitled_document_is_not_a_file_of_that_name() {
        let mut f = Fixture::new(&["Untitled-1"]);
        f.run(NEW);
        f.open("Untitled-1");
        assert_eq!(f.names().len(), 2);
        let i = f.ide.tab_index("untitled:Untitled-1").unwrap();
        assert!(f.ide.docs[i].untitled);
        f.ide.close_tab(i);
        assert_eq!(f.ide.tab_index("Untitled-1"), Some(0));
        assert_eq!(f.ide.tab_index("untitled:Untitled-1"), None);
        assert!(!f.ide.docs[0].untitled);
        // Nor does what happens to that file touch the document.
        let doc = untitled(&mut f);
        f.ide.trashed(&f.path("Untitled-1"));
        fs::write(f.path("Untitled-1"), "other").unwrap();
        f.ide.reload_clean_docs();
        assert_eq!(f.ide.active_doc().unwrap().path, doc);
        assert_eq!(f.ide.active_doc().unwrap().text.text, "new ");
    }

    #[test]
    fn saving_an_untitled_document_asks_where() {
        let mut f = Fixture::new(&[]);
        let doc = untitled(&mut f);
        f.run(SAVE);
        assert_eq!(effects(&mut f), [asked("Untitled-1", Then::Stay)]);
        assert!(!Path::new("Untitled-1").exists() && !f.path("Untitled-1").exists());
        assert!(f.ide.docs[0].dirty());

        f.ide.save_as(&doc, &f.path("n.rs"), Then::Stay);
        assert_eq!(fs::read_to_string(f.path("n.rs")).unwrap(), "new ");
        assert!(!f.ide.docs[0].dirty() && !f.ide.docs[0].untitled);
        assert!(!f.ide.docs[0].changed_on_disk());
        assert_eq!(f.ide.tab_index("n.rs"), Some(0));
        assert_eq!(f.ide.docs[0].language(), "rust");
        assert_eq!(effects(&mut f), [Effect::Focus("editor/code")]);
        crate::app::poll(&mut f.ide);
        assert!(f.ide.files.contains("n.rs"));
        // From here on it is a file like others.
        f.edit();
        f.run(SAVE);
        assert!(!f.ide.docs[0].dirty() && effects(&mut f).is_empty());
    }

    #[test]
    fn closing_an_untitled_document_loses_nothing() {
        let mut f = Fixture::new(&[]);
        let doc = untitled(&mut f);
        f.ide.close_tab(0);
        assert!(f.asks());
        f.answer("openide.close.save");
        assert_eq!(f.names(), ["Untitled-1"]);
        assert_eq!(effects(&mut f), [asked("Untitled-1", Then::CloseTab)]);
        // The dialog was cancelled: it is asked again.
        f.ide.close_tab(0);
        f.answer("openide.close.save");
        f.ide.save_as(&doc, &f.path("n.txt"), Then::CloseTab);
        assert!(f.names().is_empty());
        assert_eq!(fs::read_to_string(f.path("n.txt")).unwrap(), "new ");

        f.run(NEW);
        f.ide.close_tab(0);
        assert!(!f.asks() && f.names().is_empty());
    }

    #[test]
    fn another_folder_and_closing_the_window_keep_an_untitled_document() {
        let mut f = Fixture::new(&[]);
        untitled(&mut f);
        let other = f.dir.path().join("other");
        fs::create_dir(&other).unwrap();
        f.ide.open_folder(other);
        assert_eq!(f.ide.docs[0].text.text, "new ");
        f.run("workbench.action.closeWindow");
        assert!(f.asks() && effects(&mut f).is_empty());
    }

    #[test]
    fn save_all_goes_on_after_the_dialog() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.edit();
        let doc = untitled(&mut f);
        f.open("b.txt");
        f.edit();
        f.run("workbench.action.closeWindow");
        f.answer("openide.quit.saveAll");
        assert_eq!(fs::read_to_string(f.path("a.txt")).unwrap(), "new text\n");
        assert_eq!(effects(&mut f), [asked("Untitled-1", Then::Quit)]);
        let next = untitled(&mut f);
        f.ide.save_as(&doc, &f.path("n.txt"), Then::Quit);
        assert_eq!(fs::read_to_string(f.path("b.txt")).unwrap(), "new text\n");
        // That dialog may be cancelled: what is typed then is for the document.
        let focus = Effect::Focus("editor/code");
        assert_eq!(effects(&mut f), [focus, asked("Untitled-2", Then::Quit)]);
        f.ide.save_as(&next, &f.path("m.txt"), Then::Quit);
        assert_eq!(effects(&mut f).last(), Some(&Effect::CloseWindow));
    }

    #[test]
    fn a_question_after_the_dialog_keeps_the_keyboard() {
        let mut f = Fixture::new(&["b.txt"]);
        let doc = untitled(&mut f);
        f.open("b.txt");
        f.edit();
        fs::write(f.path("b.txt"), "outside").unwrap();
        f.run("openide.quit.saveAll");
        effects(&mut f);
        f.ide.save_as(&doc, &f.path("n.txt"), Then::Quit);
        assert!(f.asks() && effects(&mut f).is_empty());
        assert_eq!(fs::read_to_string(f.path("b.txt")).unwrap(), "outside");
    }

    #[test]
    fn save_as_never_takes_another_tabs_file() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let doc = untitled(&mut f);
        let mut names = vec!["a.txt"];
        if cfg!(windows) {
            names.push("A.TXT");
        }
        for gone in [false, true] {
            if gone {
                fs::remove_file(f.path("a.txt")).unwrap();
            }
            for name in &names {
                f.ide.save_as(&doc, &f.path(name), Then::Quit);
                let notice = f.ide.notice.take().unwrap();
                assert!(notice.ends_with("is open in another tab. Close that tab first."));
                assert!(f.ide.docs[1].untitled && f.ide.docs[1].dirty());
                assert!(effects(&mut f).is_empty());
                assert_eq!(f.path("a.txt").exists(), !gone);
            }
        }
    }

    #[test]
    fn save_as_of_a_file_leaves_the_old_one() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        fs::write(f.path("a.txt"), "one\r\ntwo\r\n").unwrap();
        f.open("a.txt");
        f.edit();
        effects(&mut f);
        f.run("workbench.action.files.saveAs");
        let doc = f.ide.docs[0].path.clone();
        assert_eq!(effects(&mut f), [asked(&doc.to_string_lossy(), Then::Stay)]);
        // The dialog has asked whether to replace it.
        f.ide.save_as(&doc, &f.path("b.txt"), Then::Stay);
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"one\r\ntwo\r\n");
        assert_eq!(fs::read(f.path("b.txt")).unwrap(), b"new one\r\ntwo\r\n");
        assert_eq!(f.names(), ["b.txt"]);
        // Onto itself it is a plain save.
        f.edit();
        let doc = f.ide.docs[0].path.clone();
        f.ide.save_as(&doc, &doc, Then::Stay);
        assert!(f.ide.notice.is_none() && !f.ide.docs[0].dirty());
    }

    #[test]
    fn save_as_of_a_tab_that_is_gone_says_so() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let doc = f.ide.docs[0].path.clone();
        f.ide.remove_tab(0);
        f.ide.save_as(&doc, &f.path("n.txt"), Then::Stay);
        assert!(f.ide.notice.as_ref().unwrap().contains("not saved"));
        assert!(!f.path("n.txt").exists() && effects(&mut f).is_empty());
    }

    #[test]
    fn follow_mode_learns_a_save_as_inside_the_folder_only() {
        let mut f = Fixture::new(&[]);
        let doc = untitled(&mut f);
        let root = f.ide.folder.clone().unwrap();
        let (inside, out) = (root.join("n.txt"), root.with_file_name("n.txt"));
        f.ide.save_as(&doc, &inside, Then::Stay);
        assert!(f.ide.follow.knows(&inside));
        f.ide.save_as(&inside, &out, Then::Stay);
        assert_eq!(f.ide.docs[0].path, out);
        assert!(!f.ide.follow.knows(&out));
    }

    /// Else opening it under its real name would make a second document of it.
    #[cfg(windows)]
    #[test]
    fn save_as_onto_a_file_takes_its_name_as_the_disk_has_it() {
        let mut f = Fixture::new(&["a.txt"]);
        let doc = untitled(&mut f);
        f.ide.save_as(&doc, &f.path("A.TXT"), Then::Stay);
        f.open("a.txt");
        assert_eq!(f.names(), ["a.txt"]);
    }

    #[test]
    fn save_as_through_a_link_is_the_file_it_leads_to() {
        let mut f = Fixture::new(&["a.txt"]);
        let root = f.ide.folder.clone().unwrap();
        fs::create_dir(root.join("real")).unwrap();
        if link_dir(&root.join("real"), &root.join("link")) {
            let doc = untitled(&mut f);
            f.ide
                .save_as(&doc, &root.join("link/n.txt"), Then::CloseTab);
            assert!(root.join("real/n.txt").exists());
            f.ide.open_file(&root.join("real/n.txt"));
            let doc = untitled(&mut f);
            f.ide.save_as(&doc, &root.join("link/n.txt"), Then::Stay);
            assert!(f.ide.notice.take().unwrap().contains("another tab"));
            f.ide.docs.clear();
        }
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file("a.txt", root.join("l.txt"));
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink("a.txt", root.join("l.txt"));
        if let Err(e) = made {
            println!("skipped, no link could be made: {e}");
            return;
        }
        let doc = untitled(&mut f);
        f.ide.save_as(&doc, &root.join("l.txt"), Then::Stay);
        let docs: Vec<_> = f.ide.docs.iter().map(|d| d.path.clone()).collect();
        assert_eq!(docs, [root.join("a.txt")]);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "new ");
        assert!(root.join("l.txt").symlink_metadata().unwrap().is_symlink());
    }

    #[test]
    fn a_file_from_outside_saved_inside_belongs_to_the_folder() {
        let mut f = Fixture::new(&[]);
        let out = outside(&mut f);
        let to = f.ide.folder.as_ref().unwrap().join("n.txt");
        f.ide.save_as(&out, &to, Then::Stay);
        assert_eq!(f.ide.tab_index("n.txt"), Some(0));
        assert!(f.ide.is_inside(&to) && f.ide.follow.knows(&to));
        assert_eq!(f.ide.agent_context(), "Open file: n.txt\n\n");
        fs::write(&to, "from elsewhere\n").unwrap();
        poll_until(&mut f.ide, |s| s.docs[0].text.text == "from elsewhere\n");
        assert_eq!(fs::read_to_string(&out).unwrap(), "one\n");
    }

    #[test]
    fn opening_an_open_file_from_outside_shows_its_tab() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = outside(&mut f);
        f.edit();
        f.open("a.txt");
        effects(&mut f);
        // As the dialog may name it.
        f.ide.open_for_user(&f.path("../out.txt"));
        assert_eq!((f.names().len(), f.ide.active), (2, Some(0)));
        assert_eq!(f.ide.docs[0].path, path);
        assert!(f.ide.docs[0].dirty());
        assert_eq!(effects(&mut f), [Effect::Focus("editor/code")]);
    }

    #[test]
    fn a_selection_goes_to_the_agent_only_if_ticked_for_that_document() {
        const TICK: &str = "openide.agent.toggleSelection";
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.docs[0].text.set_selection(0, 4);
        f.run(TICK);
        assert!(f.ide.agent_context().contains("text"));
        let path = outside(&mut f);
        f.ide.docs[1].text.set_selection(0, 3);
        let named = "Open file: out.txt (outside the open folder)\n\n";
        assert_eq!(f.ide.agent_context(), named);
        crate::app::poll(&mut f.ide);
        f.open("a.txt");
        assert_eq!(f.ide.agent_context(), "Open file: a.txt\n\n");

        f.open("../out.txt");
        f.run(TICK);
        let sent = f.ide.agent_context();
        assert_eq!(
            sent,
            format!("{named}Selected text:\n```text\none\n```\n\n")
        );
        assert!(!sent.contains(&*path.parent().unwrap().to_string_lossy()));
        f.run(TICK);
        assert_eq!(f.ide.agent_context(), named);
    }

    #[test]
    fn a_failed_save_as_keeps_the_document() {
        let mut f = Fixture::new(&["a.txt"]);
        let doc = untitled(&mut f);
        fs::create_dir(f.path("dir")).unwrap();
        for to in ["a.txt/n.txt", "dir"] {
            f.ide.save_as(&doc, &f.path(to), Then::CloseTab);
            assert!(f.ide.notice.take().unwrap().contains("Could not save"));
            assert_eq!(f.names(), ["Untitled-1"]);
            assert!(f.ide.docs[0].untitled && f.ide.docs[0].dirty());
            assert!(effects(&mut f).is_empty());
        }
    }

    #[test]
    fn a_file_outside_is_edited_in_place_and_hidden_from_the_agent() {
        let mut f = Fixture::new(&["a.txt"]);
        let path = outside(&mut f);
        assert!(f.ide.notice.is_none());
        f.edit();
        f.run(SAVE);
        assert_eq!(fs::read_to_string(&path).unwrap(), "new one\n");
        assert!(!f.ide.is_inside(&path));
        assert_eq!(
            f.ide.tab_id(&path),
            path.to_string_lossy().replace('\\', "/")
        );
        let ws = Workspace::new(&f.path("")).unwrap();
        assert!(ws.resolve("../out.txt").is_err());
        assert!(ws.resolve(&path.to_string_lossy()).is_err());
        let line = |f: &Fixture| f.ide.agent_context().trim_end().to_owned();
        assert_eq!(line(&f), "Open file: out.txt (outside the open folder)");
        f.open("a.txt");
        assert!(f.ide.is_inside(&f.ide.docs[1].path));
        assert_eq!(line(&f), "Open file: a.txt");
        let doc = untitled(&mut f);
        assert!(!f.ide.is_inside(&doc));
        assert_eq!(line(&f), "Open file: Untitled-1 (not saved)");
    }

    #[test]
    fn coming_back_to_the_window_reads_outside_files_again() {
        let mut f = Fixture::new(&[]);
        let path = outside(&mut f);
        f.edit();
        f.run(SAVE);
        fs::write(&path, "from elsewhere\n").unwrap();
        on_focus(&mut f.ide, false, &mut Tx::default());
        assert_eq!(f.ide.docs[0].text.text, "new one\n");
        on_focus(&mut f.ide, true, &mut Tx::default());
        assert_eq!(f.ide.docs[0].text.text, "from elsewhere\n");
        f.edit();
        // Follow mode does not see such files, so it has nothing to say about them.
        assert_eq!(f.ide.follow_conflict(), None);
        fs::write(&path, "again\n").unwrap();
        on_focus(&mut f.ide, true, &mut Tx::default());
        let doc = &f.ide.docs[0];
        assert!(doc.dirty() && doc.text.text.contains("new "));
    }
    #[test]
    fn save_all_saves_and_asks_for_the_rest() {
        const ALL: &str = "workbench.action.files.saveAll";
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.edit();
        let first = untitled(&mut f);
        let second = untitled(&mut f);
        f.open("b.txt");
        f.edit();
        effects(&mut f);
        f.run(ALL);
        for name in ["a.txt", "b.txt"] {
            assert_eq!(disk(&f, name), "new text\n");
        }
        let all = Then::All { close: false };
        let focus = || Effect::Focus(EDITOR);
        assert_eq!(effects(&mut f), [focus(), asked("Untitled-1", all)]);
        f.ide.save_as(&first, &f.path("m.txt"), all);
        assert_eq!(effects(&mut f).last(), Some(&asked("Untitled-2", all)));
        f.ide.save_as(&second, &f.path("n.txt"), all);
        assert_eq!(effects(&mut f), [focus()]);
        assert_eq!(f.names(), ["a.txt", "m.txt", "n.txt", "b.txt"]);
        // One that changed on disk is asked about and not written over.
        f.open("b.txt");
        f.edit();
        fs::write(f.path("b.txt"), "outside").unwrap();
        f.run(ALL);
        assert!(f.asks());
        assert_eq!(disk(&f, "b.txt"), "outside");
        assert!(f.ide.docs[3].dirty());
    }

    #[test]
    fn close_all_asks_once_and_loses_nothing() {
        const ALL: &str = "workbench.action.closeAllEditors";
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            f.open(name);
        }
        f.run(ALL);
        assert!(!f.asks() && f.ide.docs.is_empty() && f.ide.active.is_none());

        let mut open = || {
            f.open("a.txt");
            f.edit();
            f.open("b.txt");
            f.run(ALL);
            assert!(f.asks() && f.ide.docs.len() == 2);
        };
        open();
        f.answer("openide.confirm.cancel");
        assert!(f.ide.docs[0].dirty() && f.ide.docs.len() == 2);
        // Only the saved ones go.
        f.run("workbench.action.closeUnmodifiedEditors");
        assert_eq!(f.names(), ["a.txt"]);
        f.run(ALL);
        f.answer("openide.closeAll.save");
        assert!(f.ide.docs.is_empty());
        assert_eq!(disk(&f, "a.txt"), "new text\n");

        f.open("a.txt");
        f.edit();
        f.run(ALL);
        f.answer("openide.closeAll.discard");
        assert!(f.ide.docs.is_empty());
        assert_eq!(disk(&f, "a.txt"), "new text\n");

        // An untitled one stays until it has a place.
        let doc = untitled(&mut f);
        f.open("b.txt");
        f.run(ALL);
        f.answer("openide.closeAll.save");
        assert_eq!(f.names(), ["Untitled-1"]);
        let all = Then::All { close: true };
        assert_eq!(effects(&mut f).last(), Some(&asked("Untitled-1", all)));
        f.ide.save_as(&doc, &f.path("n.txt"), all);
        assert!(f.ide.docs.is_empty());
        assert_eq!(disk(&f, "n.txt"), "new ");
    }
    #[test]
    fn save_all_is_over_once_closing_the_window_asks() {
        for close in [false, true] {
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            untitled(&mut f);
            f.open("a.txt");
            f.edit();
            fs::write(f.path("a.txt"), "outside").unwrap();
            f.ide.save(1, Then::All { close });
            assert!(f.asks());
            // The question about the window takes the place of that one.
            f.run("workbench.action.closeWindow");
            f.answer("openide.quit.saveAll");
            // And the dialog for the untitled document is cancelled.
            assert_eq!(effects(&mut f), [asked("Untitled-1", Then::Quit)]);
            f.open("b.txt");
            f.edit();
            f.open("a.txt");
            f.run("workbench.action.files.revert");
            assert_eq!(disk(&f, "b.txt"), "text\n");
            assert_eq!(f.names(), ["Untitled-1", "a.txt", "b.txt"]);
        }
    }

    #[test]
    fn save_all_goes_on_after_a_conflict() {
        const NAMES: [&str; 3] = ["a.txt", "b.txt", "c.txt"];
        let open = |f: &mut Fixture| {
            for name in NAMES {
                f.open(name);
                f.edit();
                fs::write(f.path(name), "outside").unwrap();
            }
        };
        let mut f = Fixture::new(&NAMES);
        open(&mut f);
        f.run("workbench.action.files.saveAll");
        for answer in [
            "openide.save.overwrite",
            "workbench.action.files.revert",
            "openide.save.overwrite",
        ] {
            assert!(f.asks());
            f.answer(answer);
        }
        assert!(!f.asks() && f.ide.docs.iter().all(|d| !d.dirty()));
        assert_eq!(
            NAMES.map(|n| disk(&f, n) == "outside"),
            [false, true, false]
        );
        assert_eq!(f.names(), NAMES);

        // Cancel ends it, also for an answer to another question later.
        open(&mut f);
        f.run("workbench.action.closeAllEditors");
        f.answer("openide.closeAll.save");
        f.answer("openide.save.overwrite");
        assert_eq!(f.names(), ["b.txt", "c.txt"]);
        f.answer("openide.confirm.cancel");
        assert!(!f.asks());
        f.ide.active = Some(0);
        f.run("workbench.action.files.revert");
        assert!(!f.asks() && f.names().len() == 2);
        f.edit();
        fs::write(f.path("b.txt"), "outside").unwrap();
        f.run("workbench.action.files.save");
        f.answer("openide.save.overwrite");
        assert!(!f.asks());
        assert_eq!(
            (f.names().len(), disk(&f, "c.txt").as_str()),
            (2, "outside")
        );
        // The untitled one is asked about too.
        untitled(&mut f);
        f.run("workbench.action.closeAllEditors");
        f.answer("openide.closeAll.save");
        effects(&mut f);
        f.answer("openide.save.overwrite");
        let all = Then::All { close: true };
        assert_eq!(effects(&mut f).last(), Some(&asked("Untitled-1", all)));
        assert_eq!(f.names(), ["Untitled-1"]);
    }
}
