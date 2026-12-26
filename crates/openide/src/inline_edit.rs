//! Edit the selection with an instruction (Ctrl+K). The whole edit lives in `Overlay::InlineEdit`,
//! so closing the box in any way cancels the request and loses a late reply.

use std::cell::Cell;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use openide_agent::llm::{Llm, LlmError, Message, Request};
use rune::{El, ScrollSpec, TextEdit, Tx, col, row, text};
use rune_kit::diff::FileDiff;
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, Kit, Placement, Popover, ScrollBar,
    ScrollBarStyle, Spinner, TextInput,
};

use crate::agent_panel::{visible_texts, was_split};
use crate::app::{Effect, Ide, Overlay, name, new_diff, run_command};
use crate::doc::normalise;
use crate::settings;

const OPEN_SETTINGS: &str = "workbench.action.openSettings";

/// A higher diff scrolls.
const MAX_DIFF: f32 = 320.0;

/// A diff with more rows than this surely scrolls, and only what is in view gets built.
const MANY_ROWS: usize = 40;

const MAX_WIDTH: f32 = 640.0;

/// As much of a file as the agent reads at once.
const MAX_SELECTION: usize = 100_000;

/// A key pressed this soon after the review appeared was meant for what was there before.
const TOO_SOON: Duration = Duration::from_millis(500);

/// Marks a split line, as `visible_texts` does, which spells out one that is in the text itself.
const SPLIT: char = '\u{21b5}';

pub struct InlineEdit {
    path: PathBuf,
    /// The document's text at the start. The edit counts only for exactly this text.
    before: String,
    /// The selection, in `before`.
    range: Range<usize>,
    language: &'static str,
    input: TextEdit,
    stage: Stage,
    /// The characters that fit in a row of the diff, from the last frame.
    columns: Cell<usize>,
}

enum Stage {
    /// The instruction is being typed. Holds what went wrong the last time.
    Ask(Option<String>),
    Wait(Pending),
    Review {
        /// What Accept puts in the document. The diff shows it with everything spelled out.
        new: String,
        /// When it was first drawn.
        shown_at: Cell<Option<Instant>>,
        /// The `InlineEdit::columns` that the diff was made for.
        columns: usize,
        /// The diff has lines that were split.
        split: bool,
        /// Whether the box ever hid rows of the diff. `None` until it was laid out.
        cut: Option<bool>,
    },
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

/// The text before the first fenced block, the block's inside, and the text after it.
fn first_block(text: &str) -> Option<(&str, &str, &str)> {
    let mut open: Option<(usize, usize, usize)> = None; // ticks, start, start of the inside
    let mut inner = 0; // blocks open inside the block
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let line = line.trim();
        let info = line.trim_start_matches('`');
        let ticks = line.len() - info.len();
        if ticks < 3 || info.contains('`') {
            continue;
        }
        match open {
            None => open = Some((ticks, start, at)),
            Some((opened, ..)) if ticks < opened => {}
            Some(_) if !info.is_empty() => inner += 1,
            Some(_) if inner > 0 => inner -= 1,
            Some((_, before, body)) => {
                let inside = &text[body..start];
                let inside = inside.strip_suffix('\n').unwrap_or(inside);
                return Some((&text[..before], inside, &text[at..]));
            }
        }
    }
    None
}

/// The inside of a code fence, if the fence encloses the whole reply. Of several fenced blocks the
/// inside of the first. Else the reply.
pub fn strip_fence(reply: &str) -> &str {
    match first_block(reply) {
        Some((before, body, after))
            if (before.trim().is_empty() && after.trim().is_empty())
                || first_block(after).is_some() =>
        {
            body
        }
        _ => reply,
    }
}

/// The inside of a fence that says it is Markdown and encloses the whole reply. The blocks inside
/// often have as many backticks, so that `first_block` ends at the wrong one.
fn markdown_inside(reply: &str) -> Option<&str> {
    let (first, rest) = reply.trim().split_once('\n')?;
    let (inside, last) = rest.rsplit_once('\n')?;
    let info = first.trim_start_matches('`');
    let fence = &first[..first.len() - info.len()];
    let whole = fence.len() >= 3 && last.trim() == fence;
    (whole && matches!(info.trim(), "md" | "markdown")).then_some(inside)
}

/// What takes the place of `selection`. It ends in a line break if the selection does: models drop
/// or add the last one, which would join two lines or split one.
fn replacement(language: &str, selection: &str, reply: &str) -> String {
    // The diff shows neither a lone carriage return nor any text with a NUL.
    let reply = normalise(reply).0.replace(['\r', '\0'], "");
    let is_block = |(before, _, after): (&str, &str, &str)| {
        before.trim().is_empty() && after.trim().is_empty()
    };
    let selected = first_block(selection);
    let new = if selected.is_none() && !matches!(language, "markdown" | "text") {
        strip_fence(&reply)
    } else if selected.is_some_and(is_block) {
        &reply
    } else {
        // Fenced blocks belong to such a text. Only one around everything does not.
        markdown_inside(&reply)
            .or_else(|| first_block(&reply).filter(|b| is_block(*b)).map(|b| b.1))
            .unwrap_or(&reply)
    };
    let mut new = new.to_owned();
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
                columns: Cell::new(columns(MAX_WIDTH)),
            })
        });
        let Some(edit) = selected else {
            self.notice = Some("Select the text to edit first.".into());
            return;
        };
        if edit.range.len() > MAX_SELECTION {
            self.notice =
                Some("The selection is too large to edit. Select less than 100 kB.".into());
            return;
        }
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

    /// Takes in the reply, or a new width of the review. True if there was one.
    pub fn pump_inline_edit(&mut self) -> bool {
        let Overlay::InlineEdit(edit) = &self.overlay else {
            return false;
        };
        let pending = match &edit.stage {
            Stage::Wait(pending) => pending,
            Stage::Review {
                new,
                shown_at,
                columns,
                cut,
                ..
            } if *columns != edit.columns.get() => {
                let (new, shown_at, cut) = (new.clone(), shown_at.clone(), *cut);
                self.review(new, shown_at, cut);
                return true;
            }
            _ => return false,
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
            .map(|m| replacement(edit.language, old, &m.content))
            .and_then(|new| match () {
                _ if new.trim().is_empty() => Err("The model returned no text.".into()),
                _ if new == old => Err("The model made no change.".into()),
                _ => Ok(new),
            });
        let focus = match new {
            Ok(new) => {
                self.review(new, Cell::new(None), None);
                "inline/accept"
            }
            Err(e) => {
                if let Overlay::InlineEdit(edit) = &mut self.overlay {
                    edit.stage = Stage::Ask(Some(e));
                }
                "inline/input"
            }
        };
        self.effects.push(Effect::Focus(focus));
        true
    }

    /// Shows the change as the user must see it: what is invisible is spelled out, and nothing
    /// hides to the right. `visible_texts` splits the lines that are too long for `DiffView`, and
    /// this the rest that do not fit in a row.
    fn review(&mut self, new: String, shown_at: Cell<Option<Instant>>, cut: Option<bool>) {
        let Overlay::InlineEdit(edit) = &self.overlay else {
            return;
        };
        let columns = edit.columns.get();
        let [old, shown] =
            visible_texts(edit.selection(), &new).map(|t| split_to_rows(&t, columns));
        let split = was_split(&old) || was_split(&shown);
        let file = FileDiff::from_texts(self.tab_id(&edit.path), &old, &shown);
        // Not a new `DiffState`: that starts its `rev` over, and Rune would keep drawing old rows.
        self.inline_diff.set_files(vec![file]);
        self.inline_diff.set_wrap(true);
        if let Overlay::InlineEdit(edit) = &mut self.overlay {
            edit.stage = Stage::Review {
                new,
                shown_at,
                columns,
                split,
                cut,
            };
        }
    }

    /// Puts the reviewed text in the document, as one undo step. Does nothing without one, or if
    /// it has only just appeared.
    pub fn accept_inline_edit(&mut self) {
        let Overlay::InlineEdit(edit) = &self.overlay else {
            return;
        };
        let Stage::Review { new, shown_at, .. } = &edit.stage else {
            return;
        };
        if shown_at.get().is_none_or(|at| at.elapsed() < TOO_SOON) {
            return;
        }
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

/// How many characters surely fit in a row of a diff `width` wide, beside the line numbers. A
/// character is a little under 8 points.
fn columns(width: f32) -> usize {
    ((width - 170.0) / 8.0).max(8.0) as usize
}

/// The columns that `c` takes, or more.
fn char_width(c: char) -> usize {
    match c {
        '\t' => 4,
        _ if c.is_ascii() => 1,
        _ => 2,
    }
}

/// Splits every line that does not fit in a row. Wrapping is not relied on: where it may break a
/// line is up to Rune, and a line that it cannot break hides its end.
fn split_to_rows(text: &str, columns: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut taken = 0;
    for c in text.chars() {
        if matches!(c, '\n' | SPLIT) {
            taken = 0;
        } else {
            // One column is left for the mark.
            if taken + char_width(c) >= columns {
                out.extend([SPLIT, '\n']);
                taken = 0;
            }
            taken += char_width(c);
        }
        out.push(c);
    }
    out
}

/// Whether the box hides rows of the diff. Before the first layout it is an estimate: 20 points
/// per row, and the header.
fn rows_hidden(rows: usize, cut: Option<bool>) -> bool {
    rows > MANY_ROWS || cut.unwrap_or(rows as f32 * 20.0 + 48.0 > MAX_DIFF)
}

/// The diff, as tall as it is up to `MAX_DIFF`. Rune tells after the layout whether all of it shows.
fn diff_box(s: &Ide, k: &Kit) -> El {
    let view =
        new_diff(|s: &Ide| &s.inline_diff, |s: &mut Ide| &mut s.inline_diff).key("inline/diff");
    if s.inline_diff.row_count() > MANY_ROWS {
        let view = view.scroll_bar(true).build(s, k);
        return col().w_full().h(MAX_DIFF).child(view);
    }
    let all = col()
        .key("inline/diff-scroll")
        .w_full()
        .max_h(MAX_DIFF)
        .scroll(ScrollSpec::default())
        .on_at_bottom(|s: &mut Ide, at_end| {
            if let Overlay::InlineEdit(InlineEdit {
                stage: Stage::Review { cut, .. },
                ..
            }) = &mut s.overlay
            {
                // Stays once true: scrolling to the end does not take the words away.
                *cut = Some(!at_end || *cut == Some(true));
            }
        })
        .child(view.whole(true).build(s, k));
    ScrollBar::scroll_bar_styled(all, ScrollBarStyle::from_kit(k))
}

/// Draws the box at the top of the editor. `width` is what `editor/top` measured last frame.
pub fn view(s: &Ide, width: Option<f32>, k: &Kit, layer: &mut Vec<El>) {
    let Overlay::InlineEdit(edit) = &s.overlay else {
        return;
    };
    let width = width.map_or(MAX_WIDTH, |w| (w - 16.0).min(MAX_WIDTH));
    if edit.columns.replace(columns(width)) != columns(width) {
        (s.wake_handle())(); // the pump makes the diff again
    }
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
            .read_only(matches!(edit.stage, Stage::Wait(_)))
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
        // The input stays, read-only, and shows what was asked.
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
        Stage::Review {
            shown_at,
            split,
            cut,
            ..
        } => {
            if shown_at.get().is_none() {
                shown_at.set(Some(Instant::now()));
            }
            let hint = [
                rows_hidden(s.inline_diff.row_count(), *cut).then_some("Scroll to see all of it."),
                split.then_some("Long lines are split at \u{21b5} in this view only."),
                Some("Enter accepts, Escape rejects."),
            ];
            let hint = hint.into_iter().flatten().collect::<Vec<_>>().join(" ");
            let accept = "openide.inlineEdit.accept";
            let contrast = ButtonVariant::Contrast;
            // In a low window the diff gives way, not the buttons.
            body.shrink()
                .min_h(0.0)
                .child(diff_box(s, k).shrink().min_h(0.0))
                .child(row().w_full().child(line(&hint)))
                .child(
                    row()
                        .w_full()
                        .gap(8.0)
                        .justify_end()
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
        .close_on_escape(false) // `body` does that
        .focus_return_key("editor/code")
        // A press outside. It must not throw away a reply.
        .on_close_tx(move |s: &mut Ide, tx: &mut Tx| {
            if matches!(&s.overlay, Overlay::InlineEdit(e) if matches!(e.stage, Stage::Ask(_))) {
                run_command(s, reject, tx);
            }
        })
        .child(body.on_escape(move |s: &mut Ide, tx: &mut Tx| run_command(s, reject, tx)))
        .build_overlay(k, layer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::poll;
    use crate::commands::Commands;
    use openide_agent::agent::ScriptedLlm;
    use openide_agent::config::{ActiveModel, Provider};
    use openide_agent::llm::Role;
    use std::fs;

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

        fn draw(&self, width: f32) {
            let k = rune_theme_opencode::kit(true);
            view(&self.ide, Some(width), k, &mut Vec::new());
        }

        /// Accepts as a user does who has looked at the review.
        fn accept(&mut self) {
            self.draw(800.0);
            let Stage::Review { shown_at, .. } = &self.prompt().stage else {
                panic!("no review")
            };
            shown_at.set(Instant::now().checked_sub(TOO_SOON));
            self.run("openide.inlineEdit.accept");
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
        assert_eq!(
            strip_fence("```md\n```rust\na\n```\n```"),
            "```rust\na\n```"
        );
        // Of several blocks the first.
        assert_eq!(strip_fence("```\na\n```\nor\n```rust\nb\n```"), "a");
        assert_eq!(
            strip_fence("One:\n```\na\n```\nor\n```\nb\n```\nDone."),
            "a"
        );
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
        assert_eq!(replacement("rust", "a\n", "```\nb\n```"), "b\n");
        assert_eq!(replacement("rust", "a", "b\r\nc\n"), "b\nc");
        assert_eq!(replacement("rust", "  a\n", "  b\n"), "  b\n");
        // The selection is itself a fenced block, so the fence belongs to the text.
        assert_eq!(
            replacement("rust", "```\na\n```", "```\nb\n```"),
            "```\nb\n```"
        );
        let two = "```\na\n```\nor\n```\nb\n```";
        assert_eq!(replacement("rust", two, two), two);
        assert_eq!(
            replacement("rust", two, &format!("````md\n{two}\n````")),
            two
        );
    }

    #[test]
    fn accept_is_one_undo_step_and_saves_nothing() {
        let before = "é one\r\nü two\r\nthree\r\n";
        let mut f = Fixture::new(before, "ü two\n");
        f.ask_for("```rust\nß 2\nß 3\n```");
        f.wait();
        assert_eq!(f.text(), "é one\nü two\nthree\n");
        f.accept();
        assert!(!f.open());
        assert_eq!(f.text(), "é one\nß 2\nß 3\nthree\n");
        assert!(f.ide.docs[0].dirty());
        let path = f.dir.path().join("a.rs");
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        f.ide.docs[0].text.undo();
        assert_eq!(f.text(), "é one\nü two\nthree\n");
        let edit = &f.ide.docs[0].text;
        assert_eq!(&edit.text[edit.anchor..edit.focus], "ü two\n");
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
        f.accept();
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
        f.accept();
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
        f.accept();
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
    fn accept_waits_until_the_review_was_seen() {
        let mut f = Fixture::new("one two", "two");
        f.ask_for("2");
        f.wait();
        f.run("openide.inlineEdit.accept"); // not drawn yet
        assert!(f.open() && f.text() == "one two");
        f.draw(800.0);
        f.run("openide.inlineEdit.accept"); // the second Enter of an impatient user
        assert!(f.open() && f.text() == "one two");
        f.accept();
        assert!(!f.open() && f.text() == "one 2");
    }

    #[test]
    fn the_review_hides_nothing_and_accept_inserts_the_reply() {
        let long = format!("x=\"{}\"", "a".repeat(300));
        let one_run = format!("{} ;{}", "a".repeat(46), "b".repeat(35));
        for start in [long, one_run, "( ".repeat(150), "a b\t".repeat(80)] {
            let mut f = Fixture::new("one two", "two");
            let reply = format!("{start};tail()\u{202e}");
            f.ask_for(&reply);
            f.wait();
            for width in [800.0, 300.0] {
                let rev = f.ide.inline_diff.rev();
                f.draw(width);
                let new_width = poll(&mut f.ide);
                // Else Rune would keep old rows.
                assert_eq!(f.ide.inline_diff.rev() > rev, new_width);
                let hunks = f.ide.inline_diff.files().iter().flat_map(|f| &f.hunks);
                let lines: Vec<_> = hunks
                    .flat_map(|h| &h.lines)
                    .map(|l| l.text.to_string())
                    .collect();
                let fits = columns((width - 16.0).min(MAX_WIDTH));
                let wide = |l: &String| l.chars().map(char_width).sum::<usize>();
                // The mark is one column wide, but counts as two.
                assert!(lines.len() > 2 && lines.iter().all(|l| wide(l) <= fits + 1));
                let shown = lines.concat().replace(SPLIT, "");
                assert!(shown.contains(";tail()<U+202E>"));
            }
            f.accept();
            assert_eq!(f.text(), format!("one {reply}"));
        }
    }

    #[test]
    fn lines_are_split_to_rows() {
        for (text, rows) in [
            ("ab cdefg\nabc", "ab \u{21b5}\ncde\u{21b5}\nfg\nabc"),
            ("ab ;cd", "ab \u{21b5}\n;cd"),
            ("( ( (", "( (\u{21b5}\n ("),
            ("\u{4e00}\u{4e00}", "\u{4e00}\u{21b5}\n\u{4e00}"),
        ] {
            assert_eq!(split_to_rows(text, 4), rows);
        }
    }

    #[test]
    fn hidden_rows_are_always_known() {
        for (rows, cut, hidden) in [
            (MANY_ROWS + 1, Some(false), true),
            (3, None, false),
            (14, None, true),
            (3, Some(true), true), // a low window
            (14, Some(false), false),
        ] {
            assert_eq!(rows_hidden(rows, cut), hidden, "{rows} {cut:?}");
        }
    }

    #[test]
    fn blocks_in_a_markdown_reply_are_text() {
        let examples = "Run it:\n```sh\na\n```\nor\n```sh\nb\n```\nDone.";
        let bare = "# T\n```\na\n```";
        assert_eq!(rune_kit::syntax::lang_for_path("a.md"), Some("markdown"));
        for language in ["markdown", "text"] {
            assert_eq!(replacement(language, "Run it", examples), examples);
            let wrapped = format!("```markdown\n{bare}\n```");
            assert_eq!(replacement(language, "# T", &wrapped), bare);
            assert_eq!(replacement(language, "# T", "```\n# U\n```"), "# U");
        }
        assert_eq!(replacement("rust", "Run it", examples), "a");
    }

    #[test]
    fn without_a_model_the_box_offers_settings() {
        let mut f = Fixture::new("one two", "two");
        f.ide.effects.clear();
        f.run("openide.inlineEdit.start");
        assert_eq!(f.ide.effects, [Effect::Focus("inline/settings")]);
        f.prompt().input.insert("change it");
        f.run("openide.inlineEdit.submit");
        assert!(matches!(f.prompt().stage, Stage::Ask(None)));
        f.run(OPEN_SETTINGS);
        assert!(matches!(f.ide.overlay, Overlay::Settings));
    }

    #[test]
    fn submit_asks_the_active_model() {
        let mut f = Fixture::new("one two", "two");
        // Nothing listens there: the request fails and no network is used.
        f.ide.cfg.providers = vec![Provider {
            name: "inline edit test".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            key_env: None,
            models: vec!["m".into()],
        }];
        f.ide.cfg.active = Some(ActiveModel {
            provider: "inline edit test".into(),
            model: "m".into(),
        });
        f.ide.effects.clear();
        f.run("openide.inlineEdit.start");
        assert_eq!(f.ide.effects, [Effect::Focus("inline/input")]);
        f.prompt().input.insert("change it");
        f.run("openide.inlineEdit.submit");
        f.wait();
        assert!(f.error().contains("Could not reach the server"));
    }

    #[test]
    fn a_large_selection_is_refused() {
        let text = "a".repeat(MAX_SELECTION + 1);
        let mut f = Fixture::new(&text, &text);
        f.run("openide.inlineEdit.start");
        assert!(!f.open() && f.ide.notice.as_ref().unwrap().contains("too large"));
        f.select(&text[1..]);
        f.run("openide.inlineEdit.start");
        assert!(f.open());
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
