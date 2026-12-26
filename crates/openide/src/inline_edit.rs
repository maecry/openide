//! Edit the selection with an instruction (Ctrl+K). The whole edit lives in `Overlay::InlineEdit`,
//! so closing the box in any way cancels the request and loses a late reply.

use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

use openide_agent::llm::{Llm, LlmError, Message, Request};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::diff::{DiffState, DiffView, FileDiff};
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, Kit, Placement, Popover, Spinner, TextInput,
};

use crate::app::{Effect, Ide, Overlay, name, run_command};
use crate::doc::normalise;
use crate::settings;

const OPEN_SETTINGS: &str = "workbench.action.openSettings";

/// A higher diff scrolls.
const MAX_DIFF: f32 = 320.0;

pub struct InlineEdit {
    path: PathBuf,
    /// The document's text at the start. The edit counts only for exactly this text.
    before: String,
    /// The selection, in `before`.
    range: Range<usize>,
    language: &'static str,
    input: TextEdit,
    stage: Stage,
}

enum Stage {
    /// The instruction is being typed. Holds what went wrong the last time.
    Ask(Option<String>),
    Wait(Pending),
    /// The replacement, until it is accepted or rejected.
    Review(String),
}

/// A request on its way. Dropping it cancels the request.
struct Pending {
    cancel: Arc<AtomicBool>,
    reply: Receiver<Result<Message, LlmError>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

pub fn build_messages(language: &str, selection: &str, instruction: &str) -> Vec<Message> {
    vec![
        Message::system(
            "You rewrite a selected part of a file as the user asks. Reply with only the text that \
             replaces the selection: no explanation and no code fence. Keep the indentation, and \
             keep everything the instruction does not ask to change.",
        ),
        Message::user(format!(
            "Language: {language}\n\n<selection>\n{selection}\n</selection>\n\n\
             Instruction: {instruction}"
        )),
    ]
}

/// The inside of a code fence, if the fence encloses the whole reply; else the reply.
pub fn strip_fence(reply: &str) -> &str {
    let all = reply.trim();
    let ticks = all.len() - all.trim_start_matches('`').len();
    let Some((first, rest)) = all.split_once('\n').filter(|_| ticks >= 3) else {
        return reply;
    };
    let (body, last) = rest.rsplit_once('\n').unwrap_or(("", rest));
    if last.trim() != &all[..ticks] || first[ticks..].contains('`') {
        return reply;
    }
    body
}

/// What takes the place of `selection`. It ends in a line break if the selection does: models drop
/// or add the last one, which would join two lines or split one.
fn replacement(selection: &str, reply: &str) -> String {
    // The diff shows neither a lone carriage return nor any text with a NUL.
    let reply = normalise(reply).0.replace(['\r', '\0'], "");
    let fenced = strip_fence(selection) != selection;
    let mut new = if fenced { &reply } else { strip_fence(&reply) }.to_owned();
    if !selection.ends_with('\n') {
        new.truncate(new.trim_end_matches('\n').len());
    } else if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    new
}

impl InlineEdit {
    fn selection(&self) -> &str {
        &self.before[self.range.clone()]
    }

    /// The document this is for, if it is still open with the same text.
    fn target(&self, s: &Ide) -> Option<usize> {
        s.docs
            .iter()
            .position(|d| d.path == self.path && d.text.text == self.before)
    }
}

impl Ide {
    pub fn start_inline_edit(&mut self) {
        if matches!(self.overlay, Overlay::InlineEdit(_)) {
            return;
        }
        let selected = self.active_doc().and_then(|doc| {
            let edit = &doc.text;
            let range = edit.anchor.min(edit.focus)..edit.anchor.max(edit.focus);
            (!range.is_empty()).then(|| InlineEdit {
                path: doc.path.clone(),
                before: edit.text.clone(),
                range,
                language: doc.language(),
                input: TextEdit::default(),
                stage: Stage::Ask(None),
            })
        });
        let Some(edit) = selected else {
            self.notice = Some("Select the text to edit first.".into());
            return;
        };
        self.overlay = Overlay::InlineEdit(edit);
        self.effects
            .push(Effect::Focus(if self.active_llm().is_some() {
                "inline/input"
            } else {
                "inline/settings"
            }));
    }

    pub fn submit_inline_edit(&mut self) {
        // One client per request, so that a change of provider counts from the next one.
        if let Some((llm, model)) = self.active_llm() {
            self.ask_inline_edit(llm, model);
        }
    }

    /// Sends the instruction, unless it is empty or was sent already.
    fn ask_inline_edit(&mut self, llm: Arc<dyn Llm>, model: String) {
        let wake = self.wake_handle();
        let Overlay::InlineEdit(edit) = &mut self.overlay else {
            return;
        };
        let instruction = edit.input.text.trim();
        if instruction.is_empty() || !matches!(edit.stage, Stage::Ask(_)) {
            return;
        }
        let messages = build_messages(edit.language, edit.selection(), instruction);
        let cancel = Arc::<AtomicBool>::default();
        let (tx, reply): (Sender<_>, _) = channel();
        edit.stage = Stage::Wait(Pending {
            cancel: cancel.clone(),
            reply,
        });
        std::thread::spawn(move || {
            let request = Request {
                model: &model,
                messages: &messages,
                tools: None,
            };
            let ask = || llm.stream(&request, &mut |_| (), &cancel);
            let got = catch_unwind(AssertUnwindSafe(ask))
                .unwrap_or_else(|_| Err(LlmError::Other("The request failed.".into())));
            tx.send(got).ok();
            wake();
        });
    }

    /// Takes in the reply. True if it came.
    pub fn pump_inline_edit(&mut self) -> bool {
        let Overlay::InlineEdit(edit) = &self.overlay else {
            return false;
        };
        let Stage::Wait(pending) = &edit.stage else {
            return false;
        };
        let Ok(got) = pending.reply.try_recv() else {
            return false;
        };
        if edit.target(self).is_none() {
            self.discard_inline_edit();
            return true;
        }
        let old = edit.selection();
        let new = got
            .map_err(|e| settings::error_text(&e))
            .map(|m| replacement(old, &m.content))
            .and_then(|new| match () {
                _ if new.trim().is_empty() => Err("The model returned no text.".into()),
                _ if new == old => Err("The model made no change.".into()),
                _ => Ok(new),
            });
        let (stage, focus) = match new {
            Ok(new) => {
                let file = FileDiff::from_texts(self.tab_id(&edit.path), old, &new);
                self.inline_diff = DiffState::new(vec![file]);
                self.inline_diff.set_wrap(true); // nothing may hide to the right
                (Stage::Review(new), "inline/accept")
            }
            Err(e) => (Stage::Ask(Some(e)), "inline/input"),
        };
        if let Overlay::InlineEdit(edit) = &mut self.overlay {
            edit.stage = stage;
        }
        self.effects.push(Effect::Focus(focus));
        true
    }

    /// Puts the reviewed text in the document, as one undo step. Does nothing without one.
    pub fn accept_inline_edit(&mut self) {
        let Overlay::InlineEdit(edit) = &self.overlay else {
            return;
        };
        let Stage::Review(new) = &edit.stage else {
            return;
        };
        let Some(i) = edit.target(self) else {
            return self.discard_inline_edit();
        };
        let Range { start, end } = edit.range;
        let text = [&edit.before[..start], new, &edit.before[end..]].concat();
        let end = start + new.len();
        let doc = &mut self.docs[i].text;
        doc.replace_text_recorded(text);
        doc.set_selection(start, end);
        self.show_tab(i);
        self.close_inline_edit();
    }

    fn discard_inline_edit(&mut self) {
        if let Overlay::InlineEdit(edit) = &self.overlay {
            self.notice = Some(format!(
                "{} changed or was closed, so the edit was discarded.",
                name(&edit.path)
            ));
        }
        self.close_inline_edit();
    }

    pub fn close_inline_edit(&mut self) {
        if matches!(self.overlay, Overlay::InlineEdit(_)) {
            self.overlay = Overlay::None;
            self.effects.push(Effect::Focus("editor/code"));
        }
    }
}

fn button(label: &str, key: &str, id: &'static str, variant: ButtonVariant, k: &Kit) -> El {
    Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Small)
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .key(key)
        .press_on_return()
}

/// The height that shows a whole diff `width` wide: rows of 20 points, more where lines wrap.
/// Rather too high than too low, as a cut diff looks complete.
fn diff_height(rows: usize, old: &str, new: &str, width: f32) -> f32 {
    let columns = ((width - 150.0) / 8.0).max(1.0) as usize; // without padding and line numbers
    let wrapped = |t: &str| -> usize {
        let long = |l: &str| {
            l.chars()
                .map(|c| if c == '\t' { 4 } else { 1 })
                .sum::<usize>()
        };
        t.lines().map(|l| long(l) / columns).sum()
    };
    (rows + wrapped(old) + wrapped(new)) as f32 * 20.0 + 48.0
}

/// Draws the box at the top of the editor. `width` is what `editor/top` measured last frame.
pub fn view(s: &Ide, width: Option<f32>, k: &Kit, layer: &mut Vec<El>) {
    let Overlay::InlineEdit(edit) = &s.overlay else {
        return;
    };
    let width = width.map_or(640.0, |w| (w - 16.0).min(640.0));
    let line = |t: &str| {
        text(t.to_owned())
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .wrap()
            .grow(1.0)
            .min_w(0.0)
    };
    let bar = |t: &str| row().w_full().gap(8.0).center_y().child(line(t));
    let reject = "openide.inlineEdit.reject";
    let neutral = ButtonVariant::Neutral;
    let input = || {
        TextInput::new(&edit.input)
            .width(None)
            .placeholder("Describe the change")
            .label("Instruction for the selection")
            .on_edit_opt(|s: &mut Ide| match &mut s.overlay {
                Overlay::InlineEdit(e) => Some(&mut e.input),
                _ => None,
            })
            .on_submit(|s: &mut Ide, tx: &mut Tx| run_command(s, "openide.inlineEdit.submit", tx))
            .build(k)
            .key("inline/input")
    };
    let body = col().w_full().gap(8.0);
    let body = match &edit.stage {
        Stage::Ask(_) if s.active_llm().is_none() => {
            let title = s.commands.title(OPEN_SETTINGS);
            let settings = button(title, "inline/settings", OPEN_SETTINGS, neutral, k);
            body.child(bar("No model is chosen. Add one in Settings.").child(settings))
        }
        Stage::Ask(None) => body.child(input()),
        Stage::Ask(Some(problem)) => body.child(input()).child(
            Callout::danger()
                .description(problem.as_str())
                .wrap_anywhere()
                .build(k)
                .key("inline/error"),
        ),
        // The input stays, and with it the keyboard, so that Escape cancels.
        Stage::Wait(_) => {
            let cancel = button("Cancel", "inline/cancel", reject, neutral, k);
            body.child(input()).child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(Spinner::new().build(k))
                    .child(line("Working"))
                    .child(cancel),
            )
        }
        Stage::Review(new) => {
            let rows = s.inline_diff.row_count();
            let height = diff_height(rows, edit.selection(), new, width);
            // shortcut: `DiffView` cuts a line at 4096 bytes, fewer with tabs; split long lines as the
            // agent panel's question does, once that code can be shared.
            let hint = if new.lines().any(|l| l.len() > 1000) {
                "Very long lines are cut here. Enter accepts, Escape rejects."
            } else if height > MAX_DIFF {
                "Scroll to see all of it. Enter accepts, Escape rejects."
            } else {
                "Enter accepts, Escape rejects."
            };
            let diff = DiffView::new(|s: &Ide| &s.inline_diff, |s: &mut Ide| &mut s.inline_diff)
                .key("inline/diff")
                .scroll_bar(true)
                .build(s, k);
            let accept = "openide.inlineEdit.accept";
            let contrast = ButtonVariant::Contrast;
            body.child(col().w_full().h(height.min(MAX_DIFF)).child(diff))
                .child(
                    bar(hint)
                        .child(button("Reject", "inline/reject", reject, neutral, k))
                        .child(button("Accept", "inline/accept", accept, contrast, k)),
                )
        }
    };
    Popover::new("inline/box")
        .anchor_key("editor/top")
        .placement(Placement::Bottom)
        .boundary("editor/pane")
        .width(width)
        .label("Edit selection")
        .open(true)
        .close_on_escape(true)
        .focus_return_key("editor/code")
        .on_close_tx(move |s: &mut Ide, tx: &mut Tx| run_command(s, reject, tx))
        .child(body)
        .build_overlay(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::poll;
    use crate::commands::Commands;
    use openide_agent::agent::ScriptedLlm;
    use openide_agent::llm::Role;
    use std::fs;
    use std::time::{Duration, Instant};

    struct Fixture {
        dir: tempfile::TempDir,
        ide: Ide,
    }

    impl Fixture {
        /// `content` in an open a.rs, with `selected` selected.
        fn new(content: &str, selected: &str) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("a.rs"), content).unwrap();
            let mut ide = Ide::new(dir.path().join("cfg/config.json"));
            ide.open_file(&dir.path().join("a.rs"));
            let mut f = Fixture { dir, ide };
            f.select(selected);
            f
        }

        fn select(&mut self, selected: &str) {
            let edit = &mut self.ide.docs[0].text;
            let at = edit.text.find(selected).unwrap();
            edit.set_selection(at, at + selected.len());
        }

        fn run(&mut self, id: &str) {
            assert!(Commands::run(&mut self.ide, id));
        }

        fn ask(&mut self, llm: impl Llm + 'static) {
            self.run("openide.inlineEdit.start");
            self.prompt().input.insert("change it");
            self.ide.ask_inline_edit(Arc::new(llm), "m".into());
        }

        fn ask_for(&mut self, reply: &str) {
            self.ask(ScriptedLlm::new(vec![Ok(Message::assistant(reply))]));
        }

        fn prompt(&mut self) -> &mut InlineEdit {
            match &mut self.ide.overlay {
                Overlay::InlineEdit(e) => e,
                _ => panic!("no prompt"),
            }
        }

        fn open(&self) -> bool {
            matches!(self.ide.overlay, Overlay::InlineEdit(_))
        }

        /// Polls until the request has ended one way or another.
        fn wait(&mut self) {
            let start = Instant::now();
            while matches!(&self.ide.overlay, Overlay::InlineEdit(e) if matches!(e.stage, Stage::Wait(_)))
            {
                assert!(start.elapsed().as_secs() < 5, "nothing arrived");
                poll(&mut self.ide);
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        fn text(&self) -> &str {
            &self.ide.docs[0].text.text
        }

        fn pending(&mut self) -> Arc<AtomicBool> {
            match &self.prompt().stage {
                Stage::Wait(p) => p.cancel.clone(),
                _ => panic!("no request"),
            }
        }

        fn error(&mut self) -> String {
            match &self.prompt().stage {
                Stage::Ask(Some(e)) => e.clone(),
                _ => panic!("no error"),
            }
        }
    }

    /// Answers only once it is cancelled, and says when it has.
    struct Late(Sender<()>);

    impl Llm for Late {
        fn stream(
            &self,
            _: &Request,
            _: &mut dyn FnMut(&str),
            cancel: &AtomicBool,
        ) -> Result<Message, LlmError> {
            while !cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.0.send(()).ok();
            Ok(Message::assistant("late"))
        }
    }

    #[test]
    fn fence_around_the_whole_reply_goes() {
        assert_eq!(strip_fence("```rust\nfn a(){}\n```"), "fn a(){}");
        assert_eq!(strip_fence("plain"), "plain");
        assert_eq!(strip_fence("```\na\n```\n"), "a");
        assert_eq!(strip_fence("```\n    a\n\n```"), "    a\n");
        assert_eq!(strip_fence("````md\n```\na\n```\n````"), "```\na\n```");
        assert_eq!(strip_fence("```\n```"), "");
        for kept in [
            "Here:\n```\na\n```\nDone.",
            "```\na\n```\nDone.",
            "```\na",
            "```a```",
            "```",
            "",
            "  a\n",
        ] {
            assert_eq!(strip_fence(kept), kept);
        }
    }

    #[test]
    fn messages_hold_selection_and_instruction() {
        let m = build_messages("rust", "let a = 1;", "rename a");
        assert_eq!(m.len(), 2);
        assert_eq!((&m[0].role, &m[1].role), (&Role::System, &Role::User));
        for part in ["rust", "let a = 1;", "rename a"] {
            assert!(m[1].content.contains(part));
        }
    }

    #[test]
    fn replacement_ends_as_the_selection_did() {
        assert_eq!(replacement("a\n", "```\nb\n```"), "b\n");
        assert_eq!(replacement("a", "b\r\nc\n"), "b\nc");
        assert_eq!(replacement("  a\n", "  b\n"), "  b\n");
        // The selection is itself a fenced block, so the fence belongs to the text.
        assert_eq!(replacement("```\na\n```", "```\nb\n```"), "```\nb\n```");
    }

    #[test]
    fn accept_is_one_undo_step_and_saves_nothing() {
        let before = "é one\r\nü two\r\nthree\r\n";
        let mut f = Fixture::new(before, "ü two\n");
        f.ask_for("```rust\nß 2\nß 3\n```");
        f.wait();
        assert_eq!(f.text(), "é one\nü two\nthree\n");
        f.run("openide.inlineEdit.accept");
        assert!(!f.open());
        assert_eq!(f.text(), "é one\nß 2\nß 3\nthree\n");
        assert!(f.ide.docs[0].dirty());
        let path = f.dir.path().join("a.rs");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        f.ide.docs[0].text.undo();
        assert_eq!(f.text(), "é one\nü two\nthree\n");
        assert!(!f.ide.docs[0].dirty());
        f.ide.docs[0].text.redo();
        f.run("workbench.action.files.save");
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved, "é one\r\nß 2\r\nß 3\r\nthree\r\n");
    }

    #[test]
    fn reject_changes_nothing() {
        let mut f = Fixture::new("one two", "two");
        f.ask_for("2");
        f.wait();
        f.run("openide.inlineEdit.reject");
        assert!(!f.open() && f.text() == "one two");
        assert!(!f.ide.docs[0].text.has_history());
        // Nothing is left to accept.
        f.run("openide.inlineEdit.accept");
        assert_eq!(f.text(), "one two");
    }

    #[test]
    fn accept_does_nothing_before_there_is_a_reply() {
        let mut f = Fixture::new("one two", "two");
        f.run("openide.inlineEdit.start");
        f.run("openide.inlineEdit.accept");
        assert!(f.open() && f.text() == "one two");
    }

    #[test]
    fn a_reply_for_text_that_changed_is_discarded() {
        let mut f = Fixture::new("one two", "two");
        f.ask_for("2");
        f.ide.docs[0].text.set_caret(0);
        f.ide.docs[0].text.insert("x");
        f.wait();
        assert!(!f.open() && f.ide.notice.take().unwrap().contains("discarded"));
        assert_eq!(f.text(), "xone two");

        // The same while it is being reviewed: here the file changes on disk.
        f.select("two");
        f.ide.docs[0].save().unwrap();
        f.ask_for("2");
        f.wait();
        fs::write(f.dir.path().join("a.rs"), "something else").unwrap();
        f.ide.reload_clean_docs();
        f.run("openide.inlineEdit.accept");
        assert!(!f.open() && f.ide.notice.is_some());
        assert_eq!(f.text(), "something else");
    }

    #[test]
    fn a_reply_never_reaches_another_tab() {
        let mut f = Fixture::new("one two", "two");
        let other = f.dir.path().join("b.rs");
        fs::write(&other, "one two").unwrap();
        // Another tab is in front: the edit still belongs to the first.
        f.ask_for("2");
        f.ide.open_file(&other);
        f.wait();
        f.run("openide.inlineEdit.accept");
        assert_eq!((f.text(), &*f.ide.docs[1].text.text), ("one 2", "one two"));
        // The first is closed: the other has the same text and must not get the edit.
        f.ide.docs[0].text.undo();
        f.ide.show_tab(0);
        f.select("two");
        f.ask_for("2");
        f.ide.remove_tab(0);
        f.wait();
        assert!(!f.open() && f.ide.notice.is_some());
        assert_eq!((f.ide.docs.len(), f.text()), (1, "one two"));
    }

    #[test]
    fn cancel_stops_the_request_and_a_late_reply_is_lost() {
        let mut f = Fixture::new("one two", "two");
        let (tx, answered) = channel();
        f.ask(Late(tx));
        // Neither a second Ctrl+K nor a second Enter disturbs it.
        let sent = f.pending();
        f.run("openide.inlineEdit.start");
        let second = ScriptedLlm::new(vec![Ok(Message::assistant("second"))]);
        f.ide.ask_inline_edit(Arc::new(second), "m".into());
        assert!(Arc::ptr_eq(&sent, &f.pending()));
        f.run("openide.inlineEdit.reject");
        assert!(!f.open());
        answered.recv_timeout(Duration::from_secs(5)).unwrap();
        // The next edit gets its own reply.
        f.ask_for("2");
        f.wait();
        f.run("openide.inlineEdit.accept");
        assert_eq!(f.text(), "one 2");
    }

    #[test]
    fn another_overlay_cancels_too() {
        let mut f = Fixture::new("one two", "two");
        let (tx, answered) = channel();
        f.ask(Late(tx));
        f.ide.overlay = Overlay::Settings;
        answered.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn a_failure_keeps_the_instruction() {
        let mut f = Fixture::new("one two", "two");
        f.ask(ScriptedLlm::new(vec![Err(LlmError::Other("broke".into()))]));
        f.wait();
        assert_eq!(f.error(), "broke");
        assert_eq!(f.prompt().input.text, "change it");
        for (reply, problem) in [("```\n```", "no text"), ("two", "no change")] {
            f.run("openide.inlineEdit.reject");
            f.ask_for(reply);
            f.wait();
            assert!(f.error().contains(problem));
        }
    }

    #[test]
    fn diff_height_counts_wrapped_lines() {
        let long = "x".repeat(130);
        assert_eq!(diff_height(2, "a\n", "b\n", 640.0), 88.0);
        assert_eq!(diff_height(2, "a\n", &long, 640.0), 128.0);
        assert!(diff_height(2, "a\n", &long, 100.0) > MAX_DIFF);
    }

    #[test]
    fn start_needs_a_selection() {
        let mut f = Fixture::new("one two", "two");
        f.ide.docs[0].text.set_caret(0);
        f.run("openide.inlineEdit.start");
        assert!(!f.open() && f.ide.notice.is_some());
        f.ide.remove_tab(0);
        f.run("openide.inlineEdit.start");
        assert!(!f.open());
        assert_eq!(
            f.ide.commands.for_keys("mod+k"),
            Some("openide.inlineEdit.start")
        );
    }
}
