//! Two editors side by side. `Ide::docs` holds the tabs of both; `Ide::active` is the one in front of
//! the group that has the focus, and `Groups::other_front` that of the other.

use std::path::{Path, PathBuf};

use rune_kit::shell::TabDragState;

use crate::app::{Effect, Ide, Overlay};
use crate::doc::Doc;
use crate::editor;

pub struct Groups {
    /// 0 or 1. If the keyboard is in an editor, it is in the one of this group.
    pub focused: usize,
    /// Whether there are two. Else every document is in the first, which has the focus.
    pub split: bool,
    /// What is in front in the group without the focus. `None` if that has no tab.
    pub other_front: Option<PathBuf>,
    /// The first group's share of the width.
    pub ratio: f32,
    pub drags: [TabDragState; 2],
}

impl Groups {
    pub fn new() -> Groups {
        Groups {
            focused: 0,
            split: false,
            other_front: None,
            ratio: 0.5,
            drags: [TabDragState::new(), TabDragState::new()],
        }
    }
}

/// The key that an element of the first group has in this one. A key that is not named here is there
/// once, for both groups or for the one with the focus.
pub fn key(group: usize, key: &'static str) -> &'static str {
    match (group, key) {
        (0, _) => key,
        (_, "editor/group") => "editor2/group",
        (_, "editor/code") => "editor2/code",
        (_, "editor/body") => "editor2/body",
        (_, "editor/top") => "editor2/top",
        (_, "editor/doc") => "editor2/doc",
        (_, "editor/breadcrumbs") => "editor2/breadcrumbs",
        (_, "tabs") => "tabs2",
        (_, "tabs-scroll") => "tabs2-scroll",
        _ => key,
    }
}

/// Where a tab lands that was pulled out of its strip and let go.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Landing {
    /// In the other group, as its tab number `at` or its last.
    Group { group: usize, at: Option<usize> },
    /// In a second group, which there is not yet.
    Split,
    /// Where it was.
    Back,
}

/// Whether a point is in a rectangle: x, y, width, height.
pub fn within([x, y]: [f32; 2], [left, top, w, h]: [f32; 4]) -> bool {
    (left..left + w).contains(&x) && (top..top + h).contains(&y)
}

/// `panes` are the groups there are, one or two, in window points. `from` is the group of the tab,
/// and `slot` its place in the strip of the other if it is over that.
pub fn landing(point: [f32; 2], panes: &[[f32; 4]], from: usize, slot: Option<usize>) -> Landing {
    match panes {
        [one] if within(point, *one) && point[0] >= one[0] + one[2] / 2.0 => Landing::Split,
        [_, _] if within(point, panes[1 - from]) => Landing::Group {
            group: 1 - from,
            at: slot,
        },
        _ => Landing::Back,
    }
}

impl Ide {
    /// The indexes of a group's documents, in tab order.
    pub fn in_group(&self, group: usize) -> impl Iterator<Item = usize> {
        let docs = self.docs.iter().enumerate();
        docs.filter(move |(_, d)| d.group == group).map(|(i, _)| i)
    }

    /// The document in front in a group.
    pub fn front_of(&self, group: usize) -> Option<&Doc> {
        if group == self.groups.focused {
            return self.active_doc();
        }
        let path = self.groups.other_front.as_ref()?;
        self.docs.iter().find(|d| d.path == *path)
    }

    /// The document with this path, if it is in front in its group.
    pub fn in_front(&self, path: &Path) -> Option<usize> {
        let shown = [0, 1].map(|g| self.front_of(g).is_some_and(|d| d.path == path));
        let at = self.docs.iter().position(|d| d.path == path);
        at.filter(|_| shown.contains(&true))
    }

    /// Opens the second group and moves the tab in front there. The only tab stays where it is, and
    /// the next file opens beside it.
    // shortcut: two groups at most, side by side; make `focused` a place in a tree of splits if more
    // are wanted.
    pub fn split_editor(&mut self) {
        let Some(i) = self.active.filter(|_| !self.groups.split) else {
            return;
        };
        if self.docs.len() > 1 {
            return self.move_to_group(i, 1, None);
        }
        self.groups.split = true;
        self.go_to_group(1);
    }

    /// Moves tab `i` to the other group, as its tab number `at` or its last, and takes the user there.
    /// The second group is made if need be, and a group that has no tab left closes.
    pub fn move_to_group(&mut self, i: usize, group: usize, at: Option<usize>) {
        let from = self.docs[i].group;
        if from == group || group > 1 {
            return;
        }
        self.groups.split = true;
        // The editor that shows it comes up anew, as does that of the next tab.
        self.unfocus_docs();
        let was = editor::scroll_key(self, &self.docs[i]);
        self.effects.push(Effect::KeepScroll(was));
        let doc = self.take_doc(i);
        let at = self.place_in(group, at.unwrap_or(usize::MAX));
        self.active = self.active.map(|a| a + usize::from(a >= at));
        let preview = false;
        let doc = Doc {
            group,
            preview,
            ..doc
        };
        self.docs.insert(at, doc);
        self.show_tab(at);
        self.close_if_empty(from);
        self.brought_up(at);
    }

    /// The user has let go of tab `i`, which was out of its strip.
    pub fn drop_tab(&mut self, i: usize, to: Landing) {
        // What came up meanwhile may be about the document or its place.
        if self.scm.shown.is_some() || !matches!(self.overlay, Overlay::None) {
            return;
        }
        match to {
            Landing::Group { group, at } => self.move_to_group(i, group, at),
            // The only tab would leave an empty group behind.
            Landing::Split if self.docs.len() > 1 => self.move_to_group(i, 1, None),
            Landing::Split | Landing::Back => {}
        }
    }

    /// Closes the gap in a strip once the tab of the other that was over it is let go, also by Escape.
    pub fn close_gaps(&mut self) {
        for group in [0, 1] {
            if !self.groups.drags[1 - group].torn_out() {
                self.groups.drags[group].set_incoming(None);
            }
        }
    }

    /// Moves the tab in front to a group, if it is not there.
    pub fn move_front(&mut self, group: usize) {
        if let Some(i) = self.active {
            self.move_to_group(i, group, None);
        }
    }

    /// The other group gets the focus. The keyboard stays: see `go_to_group`.
    pub fn focus_group(&mut self, group: usize) {
        if !self.groups.split || group > 1 || group == self.groups.focused {
            return;
        }
        let was = self.active_doc().map(|d| d.path.clone());
        let front = std::mem::replace(&mut self.groups.other_front, was);
        self.groups.focused = group;
        self.active = front.and_then(|path| self.docs.iter().position(|d| d.path == path));
        // All of these are about the document that was in front.
        self.reveal = false;
        self.scm.shown = None;
        self.following.leave();
        self.close_completion();
        self.close_signature();
        self.close_hover();
        self.forget_jump();
    }

    /// The user goes to a group, and the keyboard with them.
    pub fn go_to_group(&mut self, group: usize) {
        let was = self.groups.focused;
        self.focus_group(group);
        match self.active {
            Some(i) if self.groups.focused != was => self.brought_up(i),
            _ => self.focus_editor(),
        }
    }

    /// Takes a document out of the list, and puts the next of its group in front if it was.
    pub(crate) fn take_doc(&mut self, i: usize) -> Doc {
        let doc = self.docs.remove(i);
        let next = self.in_group(doc.group).find(|n| *n >= i);
        let next = next.or(self.in_group(doc.group).last());
        self.active = match self.active {
            Some(a) if a == i => next,
            Some(a) if a > i => Some(a - 1),
            other => other,
        };
        if self.groups.other_front.as_ref() == Some(&doc.path) {
            self.groups.other_front = next.map(|n| {
                // Its editor comes up now, and would take the keyboard.
                self.docs[n].text.focused = false;
                self.docs[n].path.clone()
            });
        }
        doc
    }

    /// Where in `docs` a document goes to be tab number `n` of a group, or its last.
    pub(crate) fn place_in(&self, group: usize, n: usize) -> usize {
        let after = || Some(self.in_group(group).last()? + 1);
        let at = self.in_group(group).nth(n).or_else(after);
        at.unwrap_or(self.docs.len())
    }

    /// Closes a group without tabs. The other is the first then.
    pub fn close_if_empty(&mut self, group: usize) {
        if !self.groups.split || self.in_group(group).next().is_some() {
            return;
        }
        self.focus_group(1 - group);
        // The second editor becomes the first, which comes up anew.
        if let Some(doc) = self.active_doc().filter(|_| group == 0) {
            let was = editor::scroll_key(self, doc);
            self.effects.push(Effect::KeepScroll(was));
        }
        for doc in &mut self.docs {
            doc.group = 0;
        }
        self.groups.split = false;
        self.groups.focused = 0;
        self.groups.other_front = None;
        // A strip that is gone does not hear how its drag ends.
        self.groups.drags = [TabDragState::new(), TabDragState::new()];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{EDITOR, Overlay, name, run_command};
    use crate::commands::Place;
    use crate::testing::{Fixture, click, live_window};
    use rune::{Key, KeyEvent, Mods, Runtime};

    const SPLIT: &str = "workbench.action.splitEditor";
    const FIRST: &str = "workbench.action.focusFirstEditorGroup";
    const SECOND: &str = "workbench.action.focusSecondEditorGroup";
    const NEXT: &str = "workbench.action.moveEditorToNextGroup";
    const PREVIOUS: &str = "workbench.action.moveEditorToPreviousGroup";
    const CLOSE: &str = "workbench.action.closeActiveEditor";

    /// The tabs of a group: `*` is in front, `?` a preview.
    fn tabs(ide: &Ide, group: usize) -> String {
        let front = ide.front_of(group).map(|d| &d.path);
        let tab = |i: usize| {
            let doc = &ide.docs[i];
            let star = if front == Some(&doc.path) { "*" } else { "" };
            let mark = if doc.is_preview() { "?" } else { "" };
            let name = name(&doc.path);
            format!("{star}{}{mark}", name.trim_end_matches(".txt"))
        };
        ide.in_group(group).map(tab).collect::<Vec<_>>().join(" ")
    }

    /// Both groups, the one with the focus in brackets. Checks what always holds.
    fn shown(ide: &Ide) -> String {
        let g = &ide.groups;
        if !g.split {
            assert!(g.focused == 0 && g.other_front.is_none());
            assert_eq!(ide.in_group(1).count(), 0);
            return tabs(ide, 0);
        }
        for group in [0, 1] {
            let front = ide.front_of(group);
            assert_eq!(front.is_some(), ide.in_group(group).next().is_some());
            assert!(front.is_none_or(|d| d.group == group));
        }
        match g.focused {
            0 => format!("[{}] | {}", tabs(ide, 0), tabs(ide, 1)),
            _ => format!("{} | [{}]", tabs(ide, 0), tabs(ide, 1)),
        }
    }

    /// `a` and `b` on the left, `c` and `d` on the right, which has the focus.
    fn two() -> Fixture {
        let files = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
        let mut f = Fixture::new(&files);
        for file in ["a.txt", "b.txt", "c.txt"] {
            f.open(file);
        }
        f.run(SPLIT);
        f.open("d.txt");
        f.ide.effects.clear();
        assert_eq!(shown(&f.ide), "a *b | [c *d]");
        f
    }

    #[test]
    fn splitting_moves_the_tab_in_front() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.run(SPLIT); // with nothing open
        assert!(!f.ide.groups.split);
        f.open("a.txt");
        f.open("b.txt");
        f.ide.docs[0].text.focused = true; // as if it had been left behind
        f.run(SPLIT);
        assert_eq!(shown(&f.ide), "*a | [*b]");
        assert_eq!(f.ide.effects.last(), Some(&Effect::Focus(EDITOR)));
        // The editor of the other tab comes up, and must not take the keyboard.
        assert!(f.ide.docs.iter().all(|d| !d.text.focused));
        // There are two at most.
        f.run(SPLIT);
        f.run(NEXT);
        assert_eq!(shown(&f.ide), "*a | [*b]");
        f.run(PREVIOUS);
        assert_eq!(shown(&f.ide), "a *b");
        // To the right with one group splits.
        f.run(NEXT);
        assert_eq!(shown(&f.ide), "*a | [*b]");
    }

    #[test]
    fn a_single_tab_stays_and_the_next_file_opens_beside_it() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.run(SPLIT);
        assert_eq!(shown(&f.ide), "*a | []");
        assert_eq!(
            (f.ide.active, &f.ide.effects[..]),
            (None, &[Effect::Blur][..])
        );
        f.open("b.txt");
        assert_eq!(shown(&f.ide), "*a | [*b]");
        // An empty one goes by the key that closes a tab, and with the last tab of all.
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.run(SPLIT);
        f.run(CLOSE);
        assert_eq!(shown(&f.ide), "*a");
        f.run(SPLIT);
        f.run(FIRST);
        f.run(CLOSE);
        assert_eq!(shown(&f.ide), "");
        assert_eq!(f.ide.active, None);
    }

    #[test]
    fn a_file_is_open_once() {
        let mut f = two();
        let a = f.path("a.txt");
        assert!(f.ide.open_for_user(&a));
        assert_eq!(shown(&f.ide), "[*a b] | c *d");
        assert_eq!(f.ide.docs.len(), 4);
        assert_eq!(f.ide.effects, [Effect::Focus(EDITOR)]);
        f.open("e.txt");
        assert_eq!(shown(&f.ide), "[a b *e] | c *d");
    }

    #[test]
    fn closing_the_last_tab_closes_the_group() {
        let mut f = two();
        f.run(CLOSE);
        assert_eq!(shown(&f.ide), "a *b | [*c]");
        f.run(CLOSE);
        assert_eq!(shown(&f.ide), "a *b");
        assert_eq!(f.ide.groups.other_front, None);
        assert_eq!(f.ide.effects.last(), Some(&Effect::Focus(EDITOR)));
        // The second becomes the first.
        let mut f = two();
        f.ide.remove_tab(0);
        f.ide.remove_tab(0);
        assert_eq!(shown(&f.ide), "c *d");
        assert_eq!(f.ide.groups.other_front, None);
        // All at once.
        let mut f = two();
        f.run("workbench.action.closeAllEditors");
        assert_eq!(shown(&f.ide), "");
    }

    #[test]
    fn closing_never_shows_a_tab_of_the_other_group_as_next() {
        let mut f = two();
        f.ide.go_to_group(0);
        f.run(CLOSE); // b, before c in the list
        assert_eq!(shown(&f.ide), "[*a] | c *d");
        // In the group without the focus.
        let mut f = two();
        f.ide.go_to_group(0);
        f.ide.docs[2].text.focused = true;
        f.ide.remove_tab(3);
        assert_eq!(shown(&f.ide), "[a *b] | *c");
        assert!(!f.ide.docs[2].text.focused);
        f.ide.remove_tab(0);
        assert_eq!(shown(&f.ide), "[*b] | *c");
    }

    #[test]
    fn reordering_counts_within_the_group() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for file in ["a.txt", "b.txt", "c.txt"] {
            f.open(file);
        }
        f.ide.docs[1].group = 1;
        f.ide.groups.split = true;
        f.ide.groups.other_front = Some(f.ide.docs[1].path.clone());
        assert_eq!(shown(&f.ide), "[a *c] | *b");
        f.ide.move_tab(0, 0, 1);
        assert_eq!(shown(&f.ide), "[c *a] | *b");
        f.ide.move_tab(0, 0, 1);
        assert_eq!(shown(&f.ide), "[a *c] | *b");
        // A tab goes in at a place of the group too.
        f.ide.move_to_group(f.ide.active.unwrap(), 1, Some(0));
        assert_eq!(shown(&f.ide), "*a | [*c b]");
        // Alt and a number count there, and the next tab goes on in the other group.
        f.run("workbench.action.openEditorAtIndex2");
        assert_eq!(shown(&f.ide), "*a | [c *b]");
        f.run("workbench.action.openEditorAtIndex3");
        assert_eq!(shown(&f.ide), "*a | [c *b]");
        f.run("workbench.action.nextEditor");
        assert_eq!(shown(&f.ide), "[*a] | c *b");
        f.run("workbench.action.previousEditor");
        f.run("workbench.action.previousEditor");
        assert_eq!(shown(&f.ide), "*a | [*c b]");
    }

    #[test]
    fn rename_keeps_the_other_front() {
        let mut f = two();
        f.ide.rename("b.txt", "z.txt");
        assert_eq!(shown(&f.ide), "a *z | [c *d]");
        f.ide.go_to_group(0);
        assert_eq!(shown(&f.ide), "[a *z] | c *d");
        // Save As of one in the other group brings that to the front.
        let d = f.path("d.txt");
        let d = crate::app::canonical_file(&d).unwrap();
        f.ide.save_as(&d, &f.path("y.txt"), crate::save::Then::Stay);
        assert_eq!(shown(&f.ide), "a *z | [c *y]");
    }

    #[test]
    fn save_all_asks_for_both_groups() {
        let mut f = two();
        for _ in 0..2 {
            f.edit();
            f.ide.go_to_group(0);
        }
        f.edit();
        for file in ["b.txt", "d.txt"] {
            std::fs::write(f.path(file), "by another program").unwrap();
        }
        f.run("workbench.action.files.saveAll");
        assert!(f.asks());
        assert_eq!(shown(&f.ide), "[a *b] | c *d");
        f.answer("openide.save.overwrite");
        assert!(f.asks());
        assert_eq!(shown(&f.ide), "a *b | [c *d]");
        f.answer("openide.save.overwrite");
        assert!(!f.asks() && f.ide.docs.iter().all(|d| !d.dirty()));
        // And closing the window asks about all of them at once.
        for group in [0, 1] {
            f.ide.go_to_group(group);
            f.edit();
        }
        f.run("workbench.action.closeWindow");
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question")
        };
        assert!(c.message.contains("b.txt, d.txt"), "{}", c.message);
    }

    #[test]
    fn the_effects_go_to_the_focused_group() {
        assert_eq!(key(1, "editor/code"), "editor2/code");
        assert_eq!(key(0, "editor/code"), "editor/code");
        assert_eq!(key(1, "explorer/tree"), "explorer/tree");
        // It is around both.
        assert_eq!(key(1, "editor/pane"), "editor/pane");
        let mut f = two();
        assert_eq!(f.ide.editor_key("editor/code"), "editor2/code");
        f.ide.focus_group(0);
        assert_eq!(f.ide.editor_key("editor/code"), "editor/code");
        f.ide.focus_group(1);
        assert_eq!(f.ide.editor_key("editor/code"), "editor2/code");
    }

    #[test]
    fn both_editors_are_the_editor() {
        let mut f = two();
        for group in [0, 1] {
            f.ide.focus_group(group);
            for key in ["editor/code", "editor2/code"] {
                assert_eq!(f.ide.place(|k| k == key), Place::Editor, "{group} {key}");
            }
        }
        assert_eq!(f.ide.place(|k| k == "tabs2"), Place::Elsewhere);
    }

    #[test]
    fn a_preview_is_per_group() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt", "d.txt"]);
        let look = |f: &mut Fixture, file: &str| assert!(f.ide.preview_for_user(&f.path(file)));
        look(&mut f, "a.txt");
        f.run(SPLIT);
        look(&mut f, "b.txt");
        assert_eq!(shown(&f.ide), "*a? | [*b?]");
        // The only tab of its group: that stays all the same.
        look(&mut f, "c.txt");
        assert_eq!(shown(&f.ide), "*a? | [*c?]");
        // One that is open in the other group takes nothing's place.
        look(&mut f, "a.txt");
        assert_eq!(shown(&f.ide), "[*a?] | *c?");
        look(&mut f, "d.txt");
        assert_eq!(shown(&f.ide), "[*d?] | *c?");
        // What moves over is there to stay.
        f.run(NEXT);
        assert_eq!(shown(&f.ide), "c? *d");
        f.run("workbench.action.openEditorAtIndex1");
        f.run(SPLIT);
        assert_eq!(shown(&f.ide), "*d | [*c]");
        look(&mut f, "a.txt");
        f.ide.go_to_group(0);
        look(&mut f, "b.txt");
        // The setting is for both.
        f.ide.keep_tabs();
        assert_eq!(shown(&f.ide), "[d *b] | c *a");
    }

    #[test]
    fn ctrl_2_splits_when_there_is_one_group() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.open("b.txt");
        let mut rt = live_window(f.ide);
        ctrl(&mut rt, '2');
        assert_eq!(shown(&rt.state), "*a | [*b]");
        assert!(in_group(&mut rt, 1));
        ctrl(&mut rt, '1');
        assert_eq!(shown(&rt.state), "[*a] | *b");
        assert!(in_group(&mut rt, 0));
        ctrl(&mut rt, '2');
        assert_eq!(shown(&rt.state), "*a | [*b]");
        assert!(in_group(&mut rt, 1));
        // The two-step keys.
        for (arrow, group) in [(Key::Left, 0), (Key::Right, 1)] {
            ctrl(&mut rt, 'k');
            press(&mut rt, arrow, CTRL);
            assert!(in_group(&mut rt, group));
        }
        press(&mut rt, Key::Left, CTRL | Mods::ALT);
        assert_eq!(shown(&rt.state), "a *b");
        ctrl(&mut rt, '\\');
        assert_eq!(shown(&rt.state), "*a | [*b]");
    }

    #[test]
    fn landing_cases() {
        let two = [[0.0, 0.0, 400.0, 600.0], [400.0, 0.0, 400.0, 600.0]];
        let group = |group, at| Landing::Group { group, at };
        assert_eq!(landing([500.0, 300.0], &two, 0, None), group(1, None));
        assert_eq!(landing([500.0, 300.0], &two, 0, Some(2)), group(1, Some(2)));
        assert_eq!(landing([100.0, 300.0], &two, 0, None), Landing::Back);
        assert_eq!(landing([900.0, 300.0], &two, 0, None), Landing::Back);
        assert_eq!(landing([100.0, 300.0], &two, 1, None), group(0, None));
        assert_eq!(landing([500.0, 300.0], &two, 1, None), Landing::Back);
        let one = [[0.0, 0.0, 800.0, 600.0]];
        assert_eq!(landing([700.0, 300.0], &one, 0, None), Landing::Split);
        assert_eq!(landing([100.0, 300.0], &one, 0, None), Landing::Back);
        assert_eq!(landing([700.0, 700.0], &one, 0, None), Landing::Back);
        assert_eq!(landing([700.0, 300.0], &[], 0, None), Landing::Back);
    }

    #[test]
    fn dropping_moves_and_keeps_unsaved_text() {
        let mut f = two();
        f.ide.docs[0].text.set_caret(0);
        f.ide.docs[0].text.replace_text_recorded("new\ntext\n");
        f.ide.docs[0].text.set_caret(2);
        let to = Landing::Group {
            group: 1,
            at: Some(1),
        };
        f.ide.drop_tab(0, to);
        assert_eq!(shown(&f.ide), "*b | [c *a d]");
        let i = f.ide.active.unwrap();
        let doc = &mut f.ide.docs[i];
        assert!(doc.dirty() && doc.text.text == "new\ntext\n");
        assert_eq!(doc.text.focus, 2);
        doc.text.undo();
        assert!(!doc.dirty() && doc.text.text == "text\n");
        assert!(matches!(f.ide.overlay, Overlay::None) && f.ide.notice.is_none());
        assert_eq!(f.names().len(), 4);

        // One that goes back stays as it is, a preview too.
        f.ide.docs[1].preview = true;
        let was = shown(&f.ide);
        f.ide.drop_tab(1, Landing::Back);
        assert_eq!(shown(&f.ide), was);
        // So does one that is dropped after something came over the editors.
        let to = Landing::Group { group: 0, at: None };
        f.ide.overlay = Overlay::Menu("menu/file");
        f.ide.drop_tab(1, to);
        assert_eq!(shown(&f.ide), was);
    }

    #[test]
    fn dropping_the_last_tab_closes_the_group() {
        let mut f = two();
        f.ide.drop_tab(1, Landing::Group { group: 1, at: None });
        f.ide.drop_tab(
            0,
            Landing::Group {
                group: 1,
                at: Some(0),
            },
        );
        assert_eq!(shown(&f.ide), "*a c d b");
        // With one group a tab goes into a second.
        f.ide.drop_tab(1, Landing::Split);
        assert_eq!(shown(&f.ide), "*a d b | [*c]");
        // The only tab stays.
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.docs[0].preview = true;
        f.ide.drop_tab(0, Landing::Split);
        assert_eq!(shown(&f.ide), "*a?");
    }

    /// Pulls a tab out of its strip and takes it to a point, without letting go.
    fn pull(rt: &mut Runtime<Ide>, tab: &str, to: (f32, f32)) {
        let (x, y) = rt.find(tab).unwrap();
        rt.pointer_down(x, y);
        for (x, y) in [(x, y + 60.0), to] {
            rt.pointer_move(x, y);
            rt.frame(0.05);
        }
        rt.frame(0.2);
    }

    fn drop_at(rt: &mut Runtime<Ide>, tab: &str, to: (f32, f32)) {
        pull(rt, tab, to);
        rt.pointer_up(to.0, to.1);
        rt.frame(0.05);
        rt.frame(0.4);
    }

    #[test]
    fn a_tab_is_dragged_across() {
        let mut rt = live_window(two().ide);
        let c = rt.find("t-c.txt").unwrap();
        // Its place in the other strip shows while it is over that, and no more once Escape ends it.
        pull(&mut rt, "t-a.txt", (c.0 - 20.0, c.1));
        assert_eq!(rt.state.groups.drags[1].incoming_slot(), Some(0));
        press(&mut rt, Key::Escape, Mods::NONE);
        assert_eq!(rt.state.groups.drags[1].incoming_slot(), None);
        rt.pointer_up(c.0, c.1);
        rt.frame(0.4);
        assert_eq!(shown(&rt.state), "[a *b] | c *d");

        drop_at(&mut rt, "t-a.txt", (c.0 - 20.0, c.1));
        assert_eq!(shown(&rt.state), "*b | [*a c d]");
        assert_eq!(rt.state.groups.drags[1].incoming_slot(), None);
        assert!(in_group(&mut rt, 1));
        typed(&mut rt, "x");
        assert_eq!(texts(&rt).concat(), "x");

        // Onto its own editor it goes back.
        let body = rt.find("editor2/body").unwrap();
        drop_at(&mut rt, "t-c.txt", body);
        assert_eq!(shown(&rt.state), "*b | [*a c d]");
        // The last tab of the left group, which closes. The keyboard was elsewhere and stays there.
        rt.update(|_, tx| tx.focus("agent/input", false));
        rt.frame(0.3);
        drop_at(&mut rt, "t-b.txt", body);
        assert_eq!(shown(&rt.state), "a c d *b");
        assert_eq!(crate::testing::place(&mut rt), Place::Elsewhere);

        // With one group: the right half.
        let (x, y) = rt.find("editor/body").unwrap();
        drop_at(&mut rt, "t-b.txt", (x - 40.0, y));
        assert_eq!(shown(&rt.state), "a c d *b");
        drop_at(&mut rt, "t-b.txt", (x + 40.0, y));
        assert_eq!(shown(&rt.state), "a c *d | [*b]");
    }

    #[test]
    fn dragging_a_tab_leaves_the_keyboard_where_it_was() {
        let there = |rt: &mut Runtime<Ide>| {
            rt.frame(0.4);
            let there = std::cell::Cell::new(false);
            rt.update(|_, tx| there.set(tx.focus_within("agent/input")));
            there.get()
        };
        let start = || {
            let mut rt = live_window(two().ide);
            assert!(in_group(&mut rt, 0));
            rt.update(|_, tx| tx.focus("agent/input", false));
            assert!(there(&mut rt));
            rt
        };
        // A tab that is not in front, out and back.
        let mut rt = start();
        let right = rt.find("editor2/body").unwrap();
        drop_at(&mut rt, "t-c.txt", right);
        assert!(there(&mut rt));
        assert_eq!(shown(&rt.state), "[a *b] | c *d");
        // And across. It is in front there.
        let left = rt.find("editor/body").unwrap();
        drop_at(&mut rt, "t-c.txt", left);
        assert!(there(&mut rt));
        assert_eq!(shown(&rt.state), "[a b *c] | *d");
        typed(&mut rt, "x");
        assert_eq!(texts(&rt).concat(), "");
        // A click still goes to the tab, and the keyboard with it.
        click(&mut rt, "t-a.txt");
        assert!(in_group(&mut rt, 0));
        assert_eq!(shown(&rt.state), "[*a b c] | *d");

        // Within the strip: a tab that is not in front, and the one in front of the other group.
        for (tab, by, after) in [
            ("t-c.txt", 90.0, "a *b | [d *c]"),
            ("t-d.txt", -90.0, "a *b | [*d c]"),
        ] {
            let mut rt = start();
            let (x, y) = rt.find(tab).unwrap();
            rt.pointer_down(x, y);
            for part in [0.5, 1.0] {
                rt.pointer_move(x + by * part, y);
                rt.frame(0.05);
            }
            rt.pointer_up(x + by, y);
            assert!(there(&mut rt), "{tab}");
            assert_eq!(shown(&rt.state), after);
            typed(&mut rt, "x");
            assert_eq!(texts(&rt).concat(), "", "{tab}");
        }
    }

    #[test]
    fn a_tab_dragged_within_its_strip_comes_to_the_front() {
        let drag = |rt: &mut Runtime<Ide>, tab: &str, by: f32| {
            let (x, y) = rt.find(tab).unwrap();
            rt.pointer_down(x, y);
            for part in [0.5, 1.0] {
                rt.pointer_move(x + by * part, y);
                rt.frame(0.05);
            }
            rt.pointer_up(x + by, y);
            rt.frame(0.4);
        };
        // The keyboard is in an editor, and goes along: in its group, and to the other.
        let mut rt = live_window(two().ide);
        drag(&mut rt, "t-a.txt", 90.0);
        assert_eq!(shown(&rt.state), "[b *a] | c *d");
        assert!(in_group(&mut rt, 0));
        drag(&mut rt, "t-c.txt", 90.0);
        assert_eq!(shown(&rt.state), "b *a | [d *c]");
        assert!(in_group(&mut rt, 1));
        typed(&mut rt, "x");
        assert_eq!(texts(&rt), ["", "", "", "x"]);
        // Under a question only the order changes: that may be about the document in front.
        rt.update(|s, _| {
            s.overlay = Overlay::Menu("menu/file");
            s.move_tab(1, 1, 0);
        });
        assert_eq!(shown(&rt.state), "b *a | [*c d]");
        rt.update(|s, _| s.move_tab(1, 1, 0));
        assert_eq!(shown(&rt.state), "b *a | [d *c]");
        // And for a tab of the other group neither that nor a change of Source Control goes away.
        // Not by a drag: Rune ends one when either comes up.
        let mut f = two();
        f.ide.go_to_group(0);
        f.ide.scm.shown = Some(crate::scm::Shown {
            path: "a.txt".into(),
            staged: false,
            note: None,
        });
        f.ide.move_tab(1, 0, 1);
        assert!(f.ide.scm.shown.is_some());
        assert_eq!(shown(&f.ide), "[a *b] | *d c");
    }

    #[test]
    fn an_empty_group_takes_a_tab() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.run(SPLIT);
        f.run(FIRST);
        f.open("b.txt");
        assert_eq!(shown(&f.ide), "[a *b] | ");
        let mut rt = live_window(f.ide);
        let to = rt.find("editor/empty").unwrap();
        drop_at(&mut rt, "t-a.txt", to);
        assert_eq!(shown(&rt.state), "*b | [*a]");
    }

    #[test]
    fn what_happens_during_a_drag_is_seen_at_the_drop() {
        // Source Control shows a change over both groups.
        let mut rt = live_window(two().ide);
        let to = rt.find("editor2/body").unwrap();
        pull(&mut rt, "t-a.txt", to);
        rt.update(|s, _| {
            s.scm.shown = Some(crate::scm::Shown {
                path: "a.txt".into(),
                staged: false,
                note: None,
            });
        });
        rt.pointer_up(to.0, to.1);
        rt.frame(0.4);
        rt.update(|s, _| s.scm.shown = None);
        assert_eq!(shown(&rt.state), "[a *b] | c *d");

        // The other group closes, and what was in front of it is one of this group's tabs.
        let to = (to.0 - 20.0, to.1);
        pull(&mut rt, "t-a.txt", to);
        rt.update(|s, _| s.close_tabs(|d| d.group == 1));
        rt.pointer_up(to.0, to.1);
        rt.frame(0.4);
        assert_eq!(shown(&rt.state), "a *b");

        // The first group closes, with the drag: nothing of it is left.
        let mut rt = live_window(two().ide);
        pull(&mut rt, "t-a.txt", to);
        rt.update(|s, _| s.close_tabs(|d| d.group == 0));
        assert!(rt.state.groups.drags.iter().all(|d| !d.torn_out()));
        rt.pointer_up(to.0, to.1);
        rt.frame(0.4);
        assert_eq!(shown(&rt.state), "c *d");
    }

    fn type_into(f: &mut Fixture, i: usize) {
        f.ide.docs[i].text.set_caret(0);
        f.ide.docs[i].text.insert("new ");
    }

    #[test]
    fn closing_the_window_asks_about_both_groups_and_brings_back_all_tabs() {
        let close = |f: &mut Fixture| {
            let tx = &mut rune::Tx::default();
            matches!(
                crate::app::on_close_request(&mut f.ide, tx),
                rune::CloseResponse::Close
            )
        };
        let mut f = two();
        // Behind the other in the group without the focus.
        type_into(&mut f, 0);
        type_into(&mut f, 3);
        assert!(!close(&mut f) && f.asks());
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!()
        };
        assert_eq!(
            c.message,
            "Save the changes to a.txt, d.txt before closing?"
        );
        f.answer("openide.quit.saveAll");
        assert_eq!(f.ide.effects.last(), Some(&Effect::CloseWindow));
        for (file, text) in [
            ("a.txt", "new text\n"),
            ("c.txt", "text\n"),
            ("d.txt", "new text\n"),
        ] {
            assert_eq!(
                std::fs::read_to_string(f.path(file)).unwrap(),
                text,
                "{file}"
            );
        }
        assert!(close(&mut f));
        let mut ide = Ide::new(f.ide.cfg_path.clone());
        ide.open_start(None);
        assert_eq!(shown(&ide), "a b c *d");
    }

    #[test]
    fn a_question_about_a_tab_shows_that_tab() {
        let mut f = two();
        type_into(&mut f, 0);
        let mut rt = live_window(f.ide);
        ctrl(&mut rt, '2');
        assert!(in_group(&mut rt, 1));
        rt.update(|s, tx| {
            s.target = Some(s.docs[0].path.clone());
            run_command(s, CLOSE, tx);
        });
        rt.frame(0.3);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        assert_eq!(shown(&rt.state), "[*a b] | c *d");
        click(&mut rt, "confirm/openide.confirm.cancel");
        assert!(in_group(&mut rt, 0));
        // One without changes goes, and nothing else moves.
        rt.update(|s, tx| {
            s.target = Some(s.docs[2].path.clone());
            run_command(s, CLOSE, tx);
        });
        assert_eq!(shown(&rt.state), "[*a b] | *d");
    }

    #[test]
    fn closing_an_unsaved_tab_behind_leaves_the_user_where_they_were() {
        for how in ["openide.close.save", "openide.close.discard"] {
            // In the same group: `c` was in front, not `b`, the neighbour of `a`.
            let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
            for file in ["a.txt", "b.txt", "c.txt"] {
                f.open(file);
            }
            type_into(&mut f, 0);
            f.ide.close_tab(0);
            f.answer(how);
            assert_eq!(shown(&f.ide), "b *c", "{how}");

            // In the other group, which shows again what it did.
            let mut f = two();
            f.ide.move_to_group(2, 0, None);
            f.ide.go_to_group(1);
            assert_eq!(shown(&f.ide), "a b *c | [*d]");
            type_into(&mut f, 0);
            f.ide.close_tab(0);
            assert_eq!(shown(&f.ide), "[*a b c] | *d");
            f.answer(how);
            assert_eq!(shown(&f.ide), "b *c | [*d]", "{how}");

            // The last of its group, which closes.
            let mut f = Fixture::new(&["a.txt", "b.txt"]);
            f.open("a.txt");
            f.open("b.txt");
            f.run(SPLIT);
            type_into(&mut f, 0);
            f.ide.close_tab(0);
            assert_eq!(shown(&f.ide), "[*a] | *b");
            f.answer(how);
            assert_eq!(shown(&f.ide), "*b", "{how}");
        }
        // One without a file, which a dialog gives a name.
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.run("workbench.action.files.newUntitledFile");
        f.open("a.txt");
        f.open("b.txt");
        type_into(&mut f, 0);
        let doc = f.ide.docs[0].path.clone();
        f.ide.close_tab(0);
        f.answer("openide.close.save");
        let to = f.path("n.txt");
        f.ide.save_as(&doc, &to, crate::save::Then::CloseTab);
        assert_eq!(shown(&f.ide), "a *b");
    }

    #[test]
    fn typing_goes_on_after_an_unsaved_tab_behind_closed() {
        let mut f = two();
        type_into(&mut f, 0);
        let mut rt = live_window(f.ide);
        ctrl(&mut rt, '2');
        assert!(in_group(&mut rt, 1));
        rt.update(|s, tx| {
            s.target = Some(s.docs[0].path.clone());
            run_command(s, CLOSE, tx);
        });
        rt.frame(0.3);
        click(&mut rt, "confirm/openide.close.discard");
        assert!(in_group(&mut rt, 1));
        assert_eq!(shown(&rt.state), "*b | [c *d]");
        typed(&mut rt, "x");
        assert_eq!(texts(&rt), ["", "", "x"]);
    }

    #[test]
    fn what_goes_to_the_recycle_bin_closes_in_its_group_only() {
        let mut f = two();
        type_into(&mut f, 1);
        let [a, b] = [0, 1].map(|i| f.ide.docs[i].path.clone());
        for path in [&a, &b] {
            f.ide.trashed(path);
            // The text of `b` is only here now.
            assert_eq!(shown(&f.ide), "*b | [c *d]");
        }
        assert_eq!(f.ide.docs[0].text.text, "new text\n");
        f.ide.docs[0].reload().unwrap();
        f.ide.trashed(&b);
        assert_eq!(shown(&f.ide), "c *d");
        assert!(!f.ide.effects.contains(&Effect::Focus(EDITOR)));
    }

    #[test]
    fn a_folder_that_is_renamed_keeps_both_groups() {
        let mut f = Fixture::new(&["sub/a.txt", "sub/b.txt"]);
        f.open("sub/a.txt");
        f.open("sub/b.txt");
        f.run(SPLIT);
        type_into(&mut f, 0);
        f.ide.rename("sub", "new");
        assert_eq!(f.ide.notice, None);
        assert_eq!(shown(&f.ide), "*a | [*b]");
        let ids = f.ide.docs.iter().map(|d| f.ide.tab_id(&d.path));
        assert_eq!(ids.collect::<Vec<_>>(), ["new/a.txt", "new/b.txt"]);
        f.run("workbench.action.files.saveAll");
        assert_eq!(
            std::fs::read_to_string(f.path("new/a.txt")).unwrap(),
            "new text\n"
        );
    }

    #[test]
    fn an_empty_group_does_not_hide_the_others_tabs() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        f.run(SPLIT);
        f.run(FIRST);
        f.open("b.txt");
        f.open("a.txt");
        for step in ["nextEditor", "previousEditor"] {
            f.run(SECOND);
            assert_eq!(shown(&f.ide), "*a b | []");
            f.run(&format!("workbench.action.{step}"));
            assert_eq!(shown(&f.ide), "[*a b] | ");
        }
        f.run(SECOND);
        for (id, on) in [
            ("workbench.action.files.saveAll", true),
            ("workbench.action.closeAllEditors", true),
            ("workbench.action.nextEditor", true),
            ("workbench.action.previousEditor", true),
            ("workbench.action.files.save", false),
        ] {
            assert_eq!(crate::menu_bar::enabled(&f.ide, id), on, "{id}");
        }
        // The next start shows the tab that was in front.
        f.ide.remember_tabs();
        let cfg = openide_agent::config::Config::load(&f.ide.cfg_path).unwrap();
        let a = f.ide.docs[0].path.clone();
        assert_eq!(cfg.active_file, Some(a));
    }

    #[test]
    fn a_moved_tab_shows_the_same_lines() {
        let mut f = two();
        f.ide.docs[1].text = rune::TextEdit::new("line\n".repeat(400));
        f.ide.docs[1].text.set_caret(0);
        let mut rt = live_window(f.ide);
        let (x, y) = rt.find("editor/body").unwrap();
        for _ in 0..5 {
            rt.wheel(x, y, -200.0);
            rt.frame(0.3);
        }
        let scrolled = |rt: &Runtime<Ide>, i: usize| {
            let key = editor::scroll_key(&rt.state, &rt.state.docs[i]);
            rt.scroll_offset_f64(&key).unwrap().1
        };
        let was = scrolled(&rt, 1);
        assert!(was > 500.0);
        let to = rt.find("editor2/body").unwrap();
        drop_at(&mut rt, "t-b.txt", to);
        for id in rt.core_mut().take_after_presented() {
            let shown = rune::PresentedOutcome::Presented(None);
            rt.core_mut().answer_after_presented(id, shown);
        }
        rt.frame(0.4);
        assert!(in_group(&mut rt, 1));
        let i = rt.state.active.unwrap();
        assert_eq!(scrolled(&rt, i), was);
    }

    #[test]
    fn the_second_editor_keeps_its_place_as_the_first_closes() {
        let mut f = two();
        f.ide.docs[3].text = rune::TextEdit::new("line\n".repeat(400));
        f.ide.docs[3].text.set_caret(0);
        let mut rt = live_window(f.ide);
        let (x, y) = rt.find("editor2/body").unwrap();
        for _ in 0..5 {
            rt.wheel(x, y, -200.0);
            rt.frame(0.3);
        }
        let scrolled = |rt: &Runtime<Ide>, i: usize| {
            let key = editor::scroll_key(&rt.state, &rt.state.docs[i]);
            rt.scroll_offset_f64(&key).unwrap().1
        };
        let was = scrolled(&rt, 3);
        assert!(was > 500.0);
        rt.update(|s, tx| {
            s.close_tabs(|d| d.group == 0);
            s.run_effects(tx);
        });
        rt.frame(0.05);
        for id in rt.core_mut().take_after_presented() {
            let shown = rune::PresentedOutcome::Presented(None);
            rt.core_mut().answer_after_presented(id, shown);
        }
        rt.frame(0.4);
        assert_eq!(shown(&rt.state), "c *d");
        assert_eq!(scrolled(&rt, 1), was);
    }

    #[test]
    fn dragging_the_divider_leaves_the_keyboard() {
        let mut rt = live_window(two().ide);
        assert!(in_group(&mut rt, 0));
        rt.update(|_, tx| tx.focus("agent/input", false));
        rt.frame(0.3);
        let at = |rt: &mut Runtime<Ide>, what: &'static str| {
            rt.update(move |_, tx| assert!(tx.focus_within("agent/input"), "{what}"));
        };
        at(&mut rt, "before");
        let (x, y) = rt.find("editor/split-handle").unwrap();
        rt.pointer_down(x, y);
        at(&mut rt, "pressed");
        rt.pointer_move(x + 40.0, y);
        rt.frame(0.05);
        rt.pointer_up(x + 40.0, y);
        rt.frame(0.3);
        assert!(rt.state.groups.ratio > 0.5);
        at(&mut rt, "after");
    }

    const CTRL: Mods = Mods {
        ctrl: true,
        cmd: true,
        ..Mods::NONE
    };

    fn press(rt: &mut Runtime<Ide>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
        rt.frame(0.4);
    }

    fn ctrl(rt: &mut Runtime<Ide>, key: char) {
        press(rt, Key::Command(key), CTRL);
    }

    /// Whether the keyboard is in the editor of this group, and that has the focus.
    fn in_group(rt: &mut Runtime<Ide>, group: usize) -> bool {
        rt.frame(0.3);
        let there = std::cell::Cell::new([false; 2]);
        rt.update(|_, tx| there.set([0, 1].map(|g| tx.focus_within(key(g, EDITOR)))));
        let there = there.get();
        there[group] && !there[1 - group] && rt.state.groups.focused == group
    }

    fn texts(rt: &Runtime<Ide>) -> Vec<String> {
        let docs = rt.state.docs.iter();
        docs.map(|d| d.text.text.replace("text\n", "")).collect()
    }

    fn typed(rt: &mut Runtime<Ide>, text: &str) {
        press(rt, Key::Text(text.into()), Mods::NONE);
    }

    #[test]
    fn typing_goes_to_the_group_that_was_pressed() {
        let f = two();
        let mut rt = live_window(f.ide);
        // That one has given the first editor the keyboard.
        assert!(in_group(&mut rt, 0));
        ctrl(&mut rt, '2');
        assert!(in_group(&mut rt, 1));
        typed(&mut rt, "1");
        assert_eq!(texts(&rt), ["", "", "", "1"]);
        click(&mut rt, "editor/code");
        assert_eq!(shown(&rt.state), "[a *b] | c *d");
        assert!(in_group(&mut rt, 0));
        typed(&mut rt, "2");
        assert_eq!(texts(&rt).concat(), "21");
        // By a tab.
        click(&mut rt, "t-c.txt");
        assert!(in_group(&mut rt, 1));
        assert_eq!(shown(&rt.state), "a *b | [*c d]");
        typed(&mut rt, "3");
        assert_eq!(texts(&rt).concat(), "231");
        // The last tab of the first group goes, and the keyboard stays where it was.
        rt.update(|s, _| {
            s.remove_tab(0);
            s.remove_tab(0);
        });
        assert_eq!(shown(&rt.state), "*c d");
        assert!(in_group(&mut rt, 0));
        typed(&mut rt, "4");
        assert_eq!(texts(&rt).concat().matches('4').count(), 1);
        assert!(rt.state.docs[0].text.text.contains('4'));
    }

    #[test]
    fn an_empty_group_takes_no_text_and_gives_none_away() {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("a.txt");
        let mut rt = live_window(f.ide);
        ctrl(&mut rt, '\\');
        assert_eq!(shown(&rt.state), "*a | []");
        typed(&mut rt, "x");
        // What gives it to the editor must not leave it in that of the other group.
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.3);
        assert!(in_group(&mut rt, 0));
        rt.update(|s, tx| {
            s.focus_group(1);
            s.effects.push(Effect::Focus(EDITOR));
            s.run_effects(tx);
        });
        typed(&mut rt, "x");
        assert_eq!(texts(&rt), [""]);
        click(&mut rt, "editor/code");
        assert_eq!(shown(&rt.state), "[*a] | ");
        typed(&mut rt, "y");
        assert_eq!(texts(&rt), ["y"]);
        click(&mut rt, "editor/empty");
        assert_eq!(shown(&rt.state), "*a | []");
        typed(&mut rt, "x");
        assert_eq!(texts(&rt), ["y"]);
        rt.update(|s, tx| {
            let b = s.docs[0].path.with_file_name("b.txt");
            s.open_for_user(&b);
            s.run_effects(tx);
        });
        assert!(in_group(&mut rt, 1));
    }

    #[test]
    fn a_narrow_window_has_two_groups_too() {
        let f = two();
        let env = rune::Env::new(true, 1.0);
        let mut rt = Runtime::new(f.ide, crate::app::view, (640.0, 400.0), env);
        rt.frame(0.0);
        rt.frame(0.3);
        rt.update(|s, tx| run_command(s, FIRST, tx));
        rt.frame(0.3);
        rt.update(|s, tx| run_command(s, PREVIOUS, tx));
        rt.update(|s, tx| run_command(s, SECOND, tx));
        rt.frame(0.3);
        let all = rt.elements();
        let width = |key: &str| {
            let found = all.iter().find(|e| e.key.as_deref() == Some(key));
            found.unwrap().rect[2]
        };
        let (pane, first, second) = (
            width("editor/pane"),
            width("editor/body"),
            width("editor2/body"),
        );
        assert!((first - second).abs() < 1.0 && first + second <= pane);
    }
}
