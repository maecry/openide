//! Documents that have no file yet, and Save As.

use std::path::Path;

use crate::app::{Effect, Ide, Overlay, canonical_file, entry_path, name};
use crate::doc::Doc;

/// What the user wanted when a document turned out to need a place first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Then {
    Stay,
    CloseTab,
    Quit,
}

/// Whether both name one file, also if it is not there (any more).
pub fn same_file(a: &Path, b: &Path) -> bool {
    let lower = |p: &Path| p.to_string_lossy().to_lowercase();
    a == b || cfg!(windows) && lower(a) == lower(b)
}

/// The text without spaces and tabs at the ends of lines, and with a line break at its end, as far
/// as asked for, and where the caret goes. `None` if nothing changes.
pub fn tidy(text: &str, caret: usize, trim: bool, final_newline: bool) -> Option<(String, usize)> {
    let mut new = String::with_capacity(text.len() + 1);
    let (mut at, mut to) = (0, 0);
    for (n, line) in text.split('\n').enumerate() {
        if n > 0 {
            new.push('\n');
        }
        let kept = match trim {
            true => line.trim_end_matches([' ', '\t']),
            false => line,
        };
        if (at..=at + line.len()).contains(&caret) {
            to = new.len() + (caret - at).min(kept.len());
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
    pub fn tidied(&self, i: usize) -> Option<(String, usize)> {
        let (e, edit) = (&self.cfg.editor, &self.docs[i].text);
        let (trim, end) = (e.trim_trailing_whitespace, e.insert_final_newline);
        // Else each save would go through the whole text for nothing.
        (trim || end)
            .then(|| tidy(&edit.text, edit.focus, trim, end))
            .flatten()
    }

    pub fn new_untitled(&mut self) {
        let taken = |n: &usize| {
            let doc = Doc::new_untitled(*n);
            self.docs.iter().any(|d| d.path == doc.path)
        };
        let n = (1..).find(|n| !taken(n)).unwrap_or(1);
        self.docs.push(Doc::new_untitled(n));
        self.show_tab(self.docs.len() - 1);
        self.effects.push(Effect::Focus("editor/code"));
    }

    /// Lets the user choose where document `i` goes. The answer comes to `save_as`; without one
    /// everything stays as it is.
    pub fn ask_save_as(&mut self, i: usize, then: Then) {
        if self.refuse_unfinished() {
            return;
        }
        let doc = self.docs[i].path.clone();
        // Agents go on while the dialog is open.
        self.following.keep(&doc);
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
        if self.refuse_unfinished() {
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
        if let Err(e) = self.docs[i].save_to(to.clone(), tidied) {
            self.notice = Some(format!("Could not save {}: {e}", name(&to)));
            return;
        }
        self.notice = None;
        self.learn_saved(i);
        self.file_list.stale = true;
        self.mark_stale(&to);
        // Follow mode may have brought another to the front, which must not get the keyboard.
        self.active = Some(i);
        let at = self.effects.len();
        match then {
            Then::Stay => {}
            Then::CloseTab => self.remove_tab(i),
            Then::Quit => self.save_all_and_quit(),
        }
        // The editor is keyed by the path, so this is another one, and the keyboard would go to
        // whatever comes next. Before the next dialog, which may be cancelled.
        if matches!(self.overlay, Overlay::None) {
            self.effects.insert(at, Effect::Focus("editor/code"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::on_focus;
    use crate::testing::{Fixture, link_dir, poll_until};
    use openide_agent::workspace::Workspace;
    use rune::Tx;
    use std::fs;
    use std::path::PathBuf;

    const NEW: &str = "workbench.action.files.newUntitledFile";
    const SAVE: &str = "workbench.action.files.save";

    #[test]
    fn tidy_cases() {
        let both = |text, caret| tidy(text, caret, true, true);
        assert_eq!(both("a  \nb\t", 3), Some(("a\nb\n".into(), 1)));
        for same in ["a\n", "", "\n\n", "  a\n\n b\n"] {
            assert_eq!(both(same, 0), None, "{same:?}");
        }
        // The caret stays beside the same character.
        assert_eq!(both("a \n\t\nไ b \n", 10), Some(("a\n\nไ b\n".into(), 8)));
        assert_eq!(both("a \nb", 4), Some(("a\nb\n".into(), 3)));
        assert_eq!(both(" \t", 2), Some((String::new(), 0)));
        assert_eq!(tidy("a ", 2, true, false), Some(("a".into(), 1)));
        assert_eq!(tidy("a ", 2, false, true), Some(("a \n".into(), 2)));
        assert_eq!(tidy("a ", 2, false, false), None);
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
}
