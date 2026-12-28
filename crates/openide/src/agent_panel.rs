//! The agent panel: the chat, what the agent does, and the questions it has to ask first.

use std::any::Any;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use openide_agent::agent::{Agent, Approval, Decision, Event, Host};
use openide_agent::config::Config;
use openide_agent::llm::{Llm, LlmError, Role};
use openide_agent::tools::Edit;
use openide_agent::workspace::Workspace;
use rune::{El, ScrollSpec, TextEdit, Tx, col, row, text};
use rune_kit::diff::{DiffState, FileDiff};
use rune_kit::{
    AnsiLog, AnsiLogView, Button, ButtonVariant, Callout, Checkbox, Collapsible, ControlSize,
    IconButton, IconButtonVariant, Kit, Markdown, MissingImage, ScrollBar, ScrollBarStyle,
    TextArea,
};
use rune_theme_opencode::icons;

use crate::app::{Effect, GAP, Ide, Wake, name, new_diff, run_command};
use crate::follow::first_changed_line;
use crate::markdown::is_deep;
use crate::settings;

/// A click or key this soon after a question appeared was meant for what was there before.
pub(crate) const TOO_SOON: Duration = Duration::from_millis(500);

/// `DiffView` cuts a line at 4096 bytes, after making up to four bytes of one to place tabs and
/// line breaks. So longer lines than this are split before it gets them. It also marks the
/// changed words only in lines of up to 1000.
const MAX_LINE: usize = 990;
/// A diff with more rows fills its box however they wrap, and only what is in view gets built.
pub(crate) const MANY_ROWS: usize = 40;
/// Said instead of the diff's length while its file is collapsed.
pub(crate) const FOLDED: &str =
    " The change is folded away: click the arrow by the file name to read it.";
/// Ends a piece of a split line. `visible` spells out one that is in the text itself.
pub(crate) const SPLIT: char = '\u{21b5}';

pub enum Item {
    User(String),
    Assistant(String),
    Tool {
        name: String,
        summary: String,
        /// `None` while it runs.
        output: Option<String>,
        ok: bool,
    },
    Ask {
        approval: Approval,
        answered: Option<Decision>,
    },
    Error(String),
}

pub enum UiEvent {
    Agent(Event),
    Ask(Approval),
}

pub struct AgentPanel {
    pub items: Vec<Item>,
    pub input: TextEdit,
    /// From `send` until the agent's `Done`.
    pub running: bool,
    /// The document whose selection goes with the next message. The choice is for that one only.
    pub include_selection: Option<PathBuf>,
    /// A tool ended since this was last cleared: files may have changed.
    pub tool_ended: bool,
    /// Another model or server was chosen: what was allowed for the session ends with the next run.
    pub forget_allows: bool,
    /// The edit asked about, for `DiffView`. Always the same one, with other files: a new one starts
    /// its `rev` over, by which Rune knows whether a row that it drew before is still right.
    diff: DiffState,
    /// The line of the file with the first change, if lines of `diff` were split.
    split: Option<usize>,
    /// Of the panel, in points, as laid out. The lines of `diff` are split to fit in it.
    width: f32,
    /// The `width` that `diff` was made for.
    diff_width: f32,
    /// Whether part of the question has been out of sight below the end of its box. `None` until
    /// the first layout has told.
    cut: Option<bool>,
    /// When the pending question was first drawn.
    shown_at: Cell<Option<Instant>>,
    /// The outputs shown, by item.
    open: HashMap<usize, AnsiLog>,
    /// The messages, by item, that show as plain text: as Markdown they could end the app.
    plain: HashSet<usize>,
    root: PathBuf,
    /// Here between runs; the thread has it during one.
    agent: Option<Agent>,
    thread: Option<JoinHandle<Option<Agent>>>,
    cancel: Arc<AtomicBool>,
    events: Option<Receiver<UiEvent>>,
    /// The agent waits for exactly one reply per question. Dropping this answers `Deny`.
    reply: Option<Sender<Decision>>,
    wake: Wake,
}

/// The agent's side of the panel, on the agent's thread.
struct Bridge {
    events: Sender<UiEvent>,
    replies: Receiver<Decision>,
    wake: Wake,
}

impl Host for Bridge {
    fn emit(&mut self, e: Event) {
        self.events.send(UiEvent::Agent(e)).ok();
        (self.wake)();
    }

    fn approve(&mut self, a: &Approval) -> Decision {
        self.events.send(UiEvent::Ask(a.clone())).ok();
        (self.wake)();
        self.replies.recv().unwrap_or(Decision::Deny)
    }
}

impl AgentPanel {
    pub fn new(wake: Wake) -> AgentPanel {
        AgentPanel {
            items: Vec::new(),
            input: TextEdit::default(),
            running: false,
            include_selection: None,
            tool_ended: false,
            forget_allows: false,
            diff: DiffState::default(),
            split: None,
            width: 320.0,
            diff_width: 320.0,
            cut: None,
            shown_at: Cell::new(None),
            open: HashMap::new(),
            plain: HashSet::new(),
            root: PathBuf::new(),
            agent: None,
            thread: None,
            cancel: Arc::default(),
            events: None,
            reply: None,
            wake,
        }
    }

    /// Starts a run on its own thread; does nothing during one. `None` continues the conversation
    /// where it broke off. `scrub_env` names the variables that commands must not see.
    pub fn send(
        &mut self,
        llm: Arc<dyn Llm>,
        model: String,
        ws: Workspace,
        scrub_env: Vec<String>,
        text: Option<String>,
    ) {
        if self.running {
            return;
        }
        let mut agent = match self.agent.take() {
            Some(agent) => agent,
            None => Agent::new(model.clone(), &ws),
        };
        agent.model = model;
        if std::mem::take(&mut self.forget_allows) {
            agent.forget_allows();
        }
        self.items.push(match &text {
            Some(t) => Item::User(t.clone()),
            // So that the new reply does not continue one that was stopped halfway.
            None => Item::Assistant(String::new()),
        });
        let (events, from_agent) = channel();
        let (reply, replies) = channel();
        self.running = true;
        self.root = ws.root().to_owned();
        self.cancel = Arc::default();
        self.events = Some(from_agent);
        self.reply = Some(reply);
        let cancel = self.cancel.clone();
        let mut host = Bridge {
            events,
            replies,
            wake: self.wake.clone(),
        };
        self.thread = Some(std::thread::spawn(move || {
            let run = || agent.run(&*llm, &ws, &mut host, text, &scrub_env, &cancel);
            let ended: Result<(), Box<dyn Any + Send>> = catch_unwind(AssertUnwindSafe(run));
            if ended.is_err() {
                // Its history may lack an answer that providers insist on, so it is not kept.
                let e = "The agent failed. The next message starts a new conversation.";
                host.emit(Event::Error(LlmError::Other(e.into())));
                host.emit(Event::Done);
                return None;
            }
            Some(agent)
        }));
    }

    /// Ends the run soon; it still ends with `Done`. A pending question is answered `Deny`.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.answer(Decision::Deny);
    }

    /// `stop`, and a moment for the thread to end a command it runs, before the app exits.
    pub fn shut_down(&mut self) {
        self.stop();
        let start = Instant::now();
        while self.thread.as_ref().is_some_and(|t| !t.is_finished())
            && start.elapsed() < Duration::from_secs(1)
        {
            self.pump(); // a question on its way needs its answer
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Whether the agent waits for an answer. It sends nothing more until it has one.
    pub fn asking(&self) -> bool {
        matches!(self.items.last(), Some(Item::Ask { answered: None, .. }))
    }

    /// Answers the pending question, if there is one.
    pub fn answer(&mut self, d: Decision) {
        if let Some(Item::Ask {
            answered: answered @ None,
            ..
        }) = self.items.last_mut()
        {
            *answered = Some(d);
            self.diff.set_files(Vec::new());
            if let Some(reply) = &self.reply {
                reply.send(d).ok();
            }
        }
    }

    /// Forgets the conversation and what was allowed in it. What is typed stays.
    pub fn new_chat(&mut self) {
        let input = std::mem::take(&mut self.input);
        let mut diff = std::mem::take(&mut self.diff);
        diff.set_files(Vec::new());
        let mut new = AgentPanel::new(self.wake.clone());
        new.input = input;
        new.diff = diff;
        new.width = self.width; // Rune tells it only when it changes
        // Dropping the old one stops its run.
        *self = new;
    }

    /// Only when the conversation waits for the model: a provider may refuse one that ends with
    /// the model's own reply.
    pub fn can_retry(&self) -> bool {
        let last = self.agent.as_ref().and_then(|a| a.history.last());
        !self.running && last.is_some_and(|m| matches!(m.role, Role::User | Role::Tool))
    }

    pub fn status(&self) -> &'static str {
        match (self.running, self.asking()) {
            (false, _) => "Idle",
            (true, false) => "Working",
            (true, true) => "Waiting for approval",
        }
    }

    /// Takes in what the agent sent. True if anything came.
    pub fn pump(&mut self) -> bool {
        let mut hit = false;
        while let Some(e) = self.events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.apply_event(e);
            hit = true;
        }
        hit
    }

    pub fn apply_event(&mut self, e: UiEvent) {
        match e {
            UiEvent::Agent(Event::Text(t)) => {
                if !matches!(self.items.last(), Some(Item::Assistant(_))) {
                    self.items.push(Item::Assistant(String::new()));
                }
                if let Some(Item::Assistant(all)) = self.items.last_mut() {
                    let line = all.rfind(['\n', '\r']).map_or(0, |at| at + 1);
                    all.push_str(&t);
                    if is_deep(&all[line..]) {
                        self.plain.insert(self.items.len() - 1);
                    }
                }
            }
            UiEvent::Agent(Event::ToolStart { name, summary }) => self.items.push(Item::Tool {
                name,
                summary,
                output: None,
                ok: true,
            }),
            UiEvent::Agent(Event::ToolEnd {
                name: ended,
                ok: worked,
                output: got,
            }) => {
                let started = self.items.iter_mut().rev().find_map(|item| match item {
                    Item::Tool {
                        name, output, ok, ..
                    } if output.is_none() && *name == ended => Some((output, ok)),
                    _ => None,
                });
                if let Some((output, ok)) = started {
                    *output = Some(got);
                    *ok = worked;
                }
                self.tool_ended = true;
            }
            UiEvent::Agent(Event::Error(e)) => {
                self.items.push(Item::Error(settings::error_text(&e)));
            }
            UiEvent::Agent(Event::Done) => {
                self.running = false;
                // Only a failure of the thread leaves a tool without its end.
                for item in &mut self.items {
                    if let Item::Tool { output, ok, .. } = item
                        && output.is_none()
                    {
                        *output = Some("The tool did not finish.".to_owned());
                        *ok = false;
                    }
                }
                // `Done` is the last thing the thread does, so this does not wait.
                if let Some(thread) = self.thread.take() {
                    self.agent = thread.join().ok().flatten();
                }
            }
            UiEvent::Ask(approval) => {
                self.items.push(Item::Ask {
                    approval,
                    answered: None,
                });
                self.make_diff();
                self.shown_at.set(None);
                self.cut = None;
                // Asked just before Stop was pressed.
                if self.cancel.load(Ordering::Relaxed) {
                    self.answer(Decision::Deny);
                }
            }
        }
    }

    /// Makes the diff for the pending question, if that is about an edit.
    fn make_diff(&mut self) {
        if let Some(Item::Ask {
            approval: Approval::Edit(edit),
            answered: None,
        }) = self.items.last()
        {
            let (diff, split) = diff(edit, &self.shown_path(edit), self.width);
            self.diff.set_shared_files(diff.shared_files());
            self.diff.set_wrap(true); // nothing may hide to the right
            self.split = split.then(|| first_changed_line(&edit.before, &edit.after) + 1);
            self.diff_width = self.width;
        }
    }

    fn shown_path(&self, edit: &Edit) -> String {
        let path = edit.path.strip_prefix(&self.root).unwrap_or(&edit.path);
        visible(&path.to_string_lossy().replace('\\', "/"))
    }

    fn toggle_output(&mut self, i: usize) {
        if self.open.remove(&i).is_none()
            && let Some(Item::Tool {
                output: Some(output),
                ..
            }) = self.items.get(i)
        {
            self.open.insert(i, AnsiLog::parse(output));
        }
    }
}

impl Drop for AgentPanel {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `text` with the characters that do not show, or that change how others show, spelled out.
/// Line ends and tabs stay. Different texts stay different: what stands for something here is
/// itself spelled out where it is in the text.
pub(crate) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        match c {
            '<' if text[i..].starts_with("<U+") => out.push_str("<U+003C>"),
            '\n' | '\t' | ' ' => out.push(c),
            '\0'..='\x1f' => out.extend(char::from_u32(0x2400 + c as u32)),
            '\x7f' => out.push('\u{2421}'),
            _ if c.is_control()
                || c.is_whitespace()
                || matches!(c,
                    // Unicode's Default_Ignorable_Code_Point, with the bidi controls.
                    '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}'
                    | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}'
                    | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}'
                    | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
                    | '\u{e0000}'..='\u{e0fff}'
                    // Without ink: a name of nothing but them would show nobody.
                    | '\u{2800}' | '\u{13430}'..='\u{13442}' | '\u{16fe4}' | '\u{1d159}'
                    // Used above, and by `visible_command` and `split_long_lines`.
                    | '\u{2400}'..='\u{2421}' | SPLIT) =>
            {
                out.push_str(&format!("<U+{:04X}>", c as u32));
            }
            _ => out.push(c),
        }
    }
    out
}

/// A command as the user must see it: line ends are marked, as they separate commands.
fn visible_command(command: &str) -> String {
    visible(command).replace('\n', "\u{240a}\n")
}

/// The title's words for a diff with split lines.
pub(crate) fn split_hint(split: bool) -> &'static str {
    if split {
        " Long lines are split at \u{21b5}, so line numbers differ from the file."
    } else {
        ""
    }
}

/// The two texts for the diff. Carriage returns are marked, unless every line of both ends in
/// CRLF: the diff itself shows no difference between line ends. Long lines are split.
pub(crate) fn visible_texts(before: &str, after: &str) -> [String; 2] {
    let crlf = |t: &str| t.matches('\n').count() == t.matches("\r\n").count();
    let same = crlf(before) && crlf(after);
    [before, after].map(|t| {
        split_long_lines(&match same {
            true => visible(&t.replace("\r\n", "\n")),
            false => visible(t),
        })
    })
}

pub(crate) fn split_long_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for mut line in text.split_inclusive('\n') {
        while line.trim_end_matches('\n').len() > MAX_LINE {
            let mut at = line.floor_char_boundary(MAX_LINE);
            // Not inside a character that is spelled out.
            if let Some(i) = line[..at].rfind('<')
                && line[i..].starts_with("<U+")
                && !line[i..at].contains('>')
            {
                at = i;
            }
            let (piece, rest) = line.split_at(at);
            out.push_str(piece);
            out.extend([SPLIT, '\n']);
            line = rest;
        }
        out.push_str(line);
    }
    out
}

/// Whether `split_long_lines` split anything to make `text`.
pub(crate) fn was_split(text: &str) -> bool {
    // A mark that was in the text itself is spelled out.
    text.contains(SPLIT)
}

/// The columns that `text` takes in a row, or more.
fn width(text: &str) -> usize {
    let of = |c: char| match c {
        '\t' => 4,
        _ if c.is_ascii() => 1,
        _ => 2,
    };
    text.chars().map(of).sum()
}

/// How many rows `line` takes when wrapped, or a few more.
pub(crate) fn rows(line: &str, columns: usize) -> usize {
    width(line).div_ceil(columns).max(1)
}

/// How many columns surely fit in a row of the diff, in a panel this wide. A column is a little
/// under 8 points, and there are two line numbers of at least 3 digits.
fn diff_columns(panel: f32, digits: u32) -> usize {
    ((panel - 170.0) / 8.0 - 2.0 * (digits as f32 - 3.0)).max(6.0) as usize
}

/// The columns that `text` takes in a row of the diff, or more. Rune gives one or two columns to
/// characters of some scripts (`cluster_cell_count`), and those of the others keep their width: up
/// to 60 points, which is under 8 columns.
pub(crate) fn row_width(text: &str) -> usize {
    let of = |c: char| match c {
        '\t' => 4,
        _ if c.is_ascii() => 1,
        '\u{a0}'..='\u{2e9}' // Latin
        | '\u{300}'..='\u{377}' // marks, Greek
        | '\u{37a}'..='\u{3e1}'
        | '\u{3f0}'..='\u{482}' // Cyrillic
        | '\u{48a}'..='\u{52f}'
        | '\u{1100}'..='\u{115f}' // Hangul
        | '\u{1e00}'..='\u{1fff}' // Latin, Greek
        | '\u{2010}'..='\u{20cf}' // punctuation, symbols, Braille
        | '\u{2100}'..='\u{2bff}'
        | '\u{2e80}'..='\u{a4cf}' // Chinese, Japanese, Yi
        | '\u{ac00}'..='\u{d7a3}' // Hangul
        | '\u{f900}'..='\u{faff}'
        | '\u{fe00}'..='\u{fe0f}' // variation selectors
        | '\u{fe30}'..='\u{fe6f}'
        | '\u{ff01}'..='\u{ffee}' // full and half width
        | '\u{fffd}'
        | '\u{1d400}'..='\u{1d7ff}' // mathematical letters
        | '\u{1f000}'..='\u{1fbff}' // emoji
        | '\u{20000}'..='\u{3fffd}' => 2,
        _ => 8,
    };
    text.chars().map(of).sum()
}

/// Splits every line that does not fit in a row of the diff. Wrapping is not relied on: a line
/// that Rune finds no break in hides its end.
fn split_to_rows(texts: &[String; 2], panel: f32) -> [String; 2] {
    let mut digits = 3;
    loop {
        let columns = diff_columns(panel, digits);
        let split = texts.each_ref().map(|t| split_at_columns(t, columns));
        // Splitting makes more lines, and so longer line numbers.
        let lines = split.iter().map(|t| t.lines().count()).max().unwrap_or(0);
        let needed = lines.max(1).ilog10() + 1;
        if needed <= digits {
            return split;
        }
        digits = needed;
    }
}

pub(crate) fn split_at_columns(text: &str, columns: usize) -> String {
    let room = columns - 1; // the mark takes one
    let mut out = String::with_capacity(text.len());
    let mut taken = 0;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        // A character that is spelled out stays in one piece, if a row has room for it.
        let spelled = rest.starts_with("<U+").then(|| rest.find('>')).flatten();
        let len = spelled
            .map(|end| end + 1)
            .filter(|&len| len <= room)
            .unwrap_or(c.len_utf8());
        let (piece, after) = rest.split_at(len);
        if matches!(c, '\n' | SPLIT) {
            taken = 0;
        } else {
            if taken > 0 && taken + row_width(piece) > room {
                out.extend([SPLIT, '\n']);
                taken = 0;
            }
            taken += row_width(piece);
        }
        out.push_str(piece);
        rest = after;
    }
    out
}

/// How many characters of a line surely fill a row beside `taken` points in a panel this wide.
/// A character is up to 8 points, and wrapping at words can leave half of a row empty.
pub(crate) fn columns(panel: f32, taken: f32) -> usize {
    ((panel - taken) / 16.0).max(1.0) as usize
}

/// Whether the diff may not fit in its box. For when the layout cannot tell, or not yet.
pub(crate) fn diff_is_long(diff: &DiffState, panel: f32) -> bool {
    let columns = columns(panel, 170.0);
    let mut total = diff.row_count();
    let hunks = diff.files().iter().flat_map(|f| &f.hunks);
    for line in hunks.flat_map(|h| &h.lines) {
        if total > 12 {
            break;
        }
        total += rows(&line.text, columns) - 1;
    }
    total > 12
}

pub(crate) fn command_is_long(shown: &str, panel: f32) -> bool {
    let columns = columns(panel, 64.0);
    shown.lines().map(|l| rows(l, columns)).sum::<usize>() > 10
}

// shortcut: compares on the UI thread; do it on the agent's if large files make the window stall.
/// For a panel this wide. With whether long lines were split.
fn diff(edit: &Edit, path: &str, panel: f32) -> (DiffState, bool) {
    let [before, after] = split_to_rows(&visible_texts(&edit.before, &edit.after), panel);
    let diff = DiffState::new(vec![FileDiff::from_texts(path, &before, &after)]);
    (diff, was_split(&before) || was_split(&after))
}

impl Ide {
    pub fn pump_agent(&mut self) -> bool {
        let mut hit = self.agent.pump();
        // This runs after every handler: going back to the document takes a new choice too.
        if !self.selection_included() {
            self.agent.include_selection = None;
        }
        let columns = |panel| diff_columns(panel, 3);
        if columns(self.agent.width) != columns(self.agent.diff_width) {
            self.agent.diff_width = self.agent.width;
            self.agent.make_diff();
            hit = true;
        }
        if std::mem::take(&mut self.agent.tool_ended) {
            self.reload_clean_docs();
        }
        hit
    }

    /// Sends what is typed. It stays in the field if it cannot be sent now.
    pub fn send_to_agent(&mut self) {
        let typed = self.agent.input.text.trim();
        if typed.is_empty() {
            return;
        }
        let message = self.agent_context() + typed;
        if self.run_agent(Some(message)) {
            self.agent.input = TextEdit::default();
            self.agent.include_selection = None;
        }
    }

    pub fn retry_agent(&mut self) {
        if self.agent.can_retry() {
            self.run_agent(None);
        }
    }

    /// An answer given by a click on the question.
    pub fn answer_agent(&mut self, d: Decision) {
        let seen = |at: Instant| at.elapsed() >= TOO_SOON;
        if d == Decision::Deny || self.agent.shown_at.get().is_some_and(seen) {
            self.agent.answer(d);
        }
    }

    /// The variables that hold the providers' keys. No program that the app starts gets them.
    pub fn key_envs(&self) -> Vec<String> {
        let providers = self.cfg.providers.iter();
        providers.filter_map(|p| p.key_env.clone()).collect()
    }

    fn agent_workspace(&self, folder: &Path) -> io::Result<Workspace> {
        let mut ws = Workspace::new(folder)?;
        let beside = |name| self.cfg_path.with_file_name(name);
        ws.keep_from_agent([
            self.cfg_path.clone(),
            Config::temp(&self.cfg_path),
            self.keys_path(),
            beside("extensions"),
            beside("extensions-data"),
        ]);
        Ok(ws)
    }

    /// False if nothing was started.
    fn run_agent(&mut self, text: Option<String>) -> bool {
        let Some(folder) = self.folder.as_ref().filter(|_| !self.agent.running) else {
            return false;
        };
        let ws = match self.agent_workspace(folder) {
            Ok(ws) => ws,
            Err(e) => {
                self.notice = Some(format!("Could not open {}: {e}", folder.display()));
                return false;
            }
        };
        // One client per run, so that a change of provider counts from the next message.
        let Some((llm, model)) = self.active_llm() else {
            return false;
        };
        let scrub_env = self.key_envs();
        self.agent.send(llm, model, ws, scrub_env, text);
        self.effects.push(Effect::ShowChatEnd);
        true
    }

    /// What the model is told before the message: the open file, and the selection if ticked.
    pub fn agent_context(&self) -> String {
        // Nor of one that a change of Source Control covers: the user looks at something else.
        let Some(doc) = self.active_doc().filter(|_| self.scm.shown.is_none()) else {
            return String::new();
        };
        // Where a file outside the folder is, is none of the agent's business.
        let file = if doc.untitled {
            format!("{} (not saved)", name(&doc.path))
        } else if self.is_inside(&doc.path) {
            self.tab_id(&doc.path)
        } else {
            format!("{} (outside the open folder)", name(&doc.path))
        };
        let mut context = format!("Open file: {file}\n\n");
        if let Some(selected) = self.selected_text().filter(|_| self.selection_included()) {
            // Longer than any run of backticks inside, so that the text cannot end the block.
            let inside = selected.split(|c| c != '`').map(str::len).max();
            let fence = "`".repeat(inside.unwrap_or(0).max(2) + 1);
            context += &format!(
                "Selected text:\n{fence}{}\n{}\n{fence}\n\n",
                doc.language(),
                selected.trim_end_matches('\n')
            );
        }
        context
    }

    fn selection_included(&self) -> bool {
        let active = self.active_doc().map(|d| &d.path);
        active.is_some() && active == self.agent.include_selection.as_ref()
    }

    pub fn toggle_selection(&mut self) {
        let active = self.active_doc().map(|d| d.path.clone());
        self.agent.include_selection = active.filter(|_| !self.selection_included());
    }

    /// Nothing while a change of Source Control covers the document: nobody sees what would be sent.
    fn selected_text(&self) -> Option<&str> {
        let doc = self.active_doc().filter(|_| self.scm.shown.is_none());
        let edit = &doc?.text;
        let (a, b) = (edit.anchor.min(edit.focus), edit.anchor.max(edit.focus));
        Some(&edit.text[a..b]).filter(|t| !t.is_empty())
    }
}

/// Runs a command for a click in the panel. The keyboard goes to the input: the button may be
/// gone, or another question's button may take its place.
fn press(id: &'static str) -> impl Fn(&mut Ide, &mut Tx) + 'static {
    move |s: &mut Ide, tx: &mut Tx| {
        s.effects.push(Effect::Focus("agent/input"));
        run_command(s, id, tx);
    }
}

fn button(label: &str, key: &str, id: &'static str, variant: ButtonVariant, k: &Kit) -> El {
    Button::new(label)
        .variant(variant)
        .control_size(ControlSize::Small)
        .on_press(press(id))
        .build(k)
        .key(key)
}

pub fn view(s: &Ide, k: &Kit) -> El {
    let new = IconButton::new(&icons::NEW_SESSION)
        .variant(IconButtonVariant::GhostMuted)
        .label(s.commands.title("openide.agent.newChat"))
        .on_press(press("openide.agent.newChat"))
        .build(k)
        .key("agent/new");
    let measured = col()
        .key("agent/panel")
        .w_full()
        .h_full()
        .min_w(0.0)
        .on_layout(|s: &mut Ide, [_, _, width, _]| s.agent.width = width);
    let panel = measured.child(
        row()
            .w_full()
            .h(40.0)
            .px(12.0)
            .center_y()
            .child(
                text("Agent")
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted)
                    .grow(1.0),
            )
            .child(new),
    );
    if s.folder.is_none() {
        return panel.child(need(
            "Open a folder first. The agent works inside it.",
            "agent/open-folder",
            "workbench.action.files.openFolder",
            s,
            k,
        ));
    }
    let items = s.agent.items.iter().enumerate();
    let mut chat = col()
        .key("agent/chat")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .py(8.0)
        .gap(12.0)
        .scroll(ScrollSpec::stick_bottom())
        .children(items.filter_map(|(i, item)| {
            Some(item_view(s, i, item, k)?.key(format!("agent/item-{i}")))
        }));
    if s.agent.can_retry() {
        let id = "openide.agent.retry";
        chat = chat.child(row().key("agent/again").child(button(
            "Retry",
            "agent/retry",
            id,
            ButtonVariant::Neutral,
            k,
        )));
    }
    let mut panel = panel.child(chat);
    if s.active_llm().is_none() {
        panel = panel.child(need(
            "Add a model in Settings",
            "agent/settings",
            "workbench.action.openSettings",
            s,
            k,
        ));
    }
    panel.child(composer(s, k))
}

/// What is missing before the agent can work, and the command that helps.
fn need(why: &str, key: &str, id: &'static str, s: &Ide, k: &Kit) -> El {
    let button = Button::new(s.commands.title(id))
        .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
        .build(k)
        .key(key);
    col()
        .w_full()
        .padding(12.0)
        .gap(8.0)
        .items_start()
        .child(
            text(why.to_owned())
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .wrap()
                .w_full(),
        )
        .child(button)
}

fn composer(s: &Ide, k: &Kit) -> El {
    let input = TextArea::new(&s.agent.input)
        .width(None)
        .auto_grow(2, 8)
        .scroll_bar(true)
        .placeholder("Ask the agent")
        .label("Message to the agent")
        .on_edit(|s: &mut Ide| &mut s.agent.input)
        .on_submit(press("openide.agent.send"))
        .build(k)
        .key("agent/input");
    let mut composer = col().w_full().padding(12.0).gap(8.0).child(input);
    if s.selected_text().is_some() {
        composer = composer.child(
            Checkbox::new(s.selection_included())
                .label("Include selection")
                .on_toggle_tx(|s: &mut Ide, tx: &mut Tx| {
                    run_command(s, "openide.agent.toggleSelection", tx)
                })
                .build(k)
                .key("agent/include-selection"),
        );
    }
    let action = if s.agent.running {
        let id = "openide.agent.stop";
        button("Stop", "agent/stop", id, ButtonVariant::Neutral, k)
    } else {
        let id = "openide.agent.send";
        button("Send", "agent/send", id, ButtonVariant::Contrast, k)
    };
    composer.child(
        row()
            .w_full()
            .center_y()
            .gap(8.0)
            .child(
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .child(settings::model_picker(s, "agent/model", k)),
            )
            .child(action),
    )
}

fn item_view(s: &Ide, i: usize, item: &Item, k: &Kit) -> Option<El> {
    let body = |t: String| {
        text(t)
            .font(k.ty.ui)
            .color(k.c.text_base)
            .wrap_anywhere()
            .selectable(true)
    };
    Some(match item {
        Item::User(t) => row().w_full().justify_end().child(
            col()
                .shrink()
                .min_w(0.0)
                .px(12.0)
                .py(8.0)
                .radius(8.0)
                .fill(k.c.layer_02)
                .child(body(t.clone())),
        ),
        Item::Assistant(t) if t.is_empty() => return None,
        Item::Assistant(t) if s.agent.plain.contains(&i) => body(t.clone()).w_full(),
        Item::Assistant(t) => col().w_full().child(
            Markdown::new(t.as_str())
                .key(format!("agent/message-{i}"))
                .missing_image(MissingImage::AltText)
                .build(k),
        ),
        Item::Tool {
            summary,
            output,
            ok,
            ..
        } => {
            // One line, whatever the model put in it.
            let line = visible(summary).replace(['\n', '\t'], " ");
            let line = match (output, ok) {
                (None, _) => format!("{line} \u{2026}"),
                (Some(_), true) => line,
                (Some(_), false) => format!("Failed: {line}"),
            };
            let color = if *ok { k.c.text_muted } else { k.c.danger.fg };
            let mut tool = Collapsible::new(line.clone(), s.agent.open.contains_key(&i))
                .key(format!("agent/tool-{i}"))
                .control_size(ControlSize::Small)
                .arrow_start()
                .arrow_always()
                .grow_header()
                .title_with(move |font, _| text(line).font(font).color(color).truncate().min_w(0.0))
                .on_toggle(move |s: &mut Ide| s.agent.toggle_output(i));
            if let Some(log) = s.agent.open.get(&i) {
                tool = tool.child(
                    AnsiLogView::new(log)
                        .wrap_anywhere(true)
                        .max_height(240.0)
                        .scroll_bar()
                        .label("Output")
                        .build(k)
                        // Its own is the card's.
                        .fill(k.c.bg_deep)
                        .key(format!("agent/output-{i}")),
                );
            }
            tool.build(k)
        }
        Item::Ask {
            approval,
            answered: Some(d),
        } => {
            let what = match approval {
                Approval::Edit(edit) => s.agent.shown_path(edit),
                Approval::Command(c) => visible_command(c).replace('\n', " "),
            };
            let answer = match d {
                Decision::Allow => "Allowed",
                Decision::AllowSession => "Allowed for this session",
                Decision::Deny => "Denied",
            };
            text(format!("{answer}: {what}"))
                .font(k.ty.small)
                .color(k.c.text_faint)
                .truncate()
                .w_full()
        }
        Item::Ask { approval, .. } => question(s, approval, k),
        Item::Error(e) => Callout::danger()
            .description(e.as_str())
            .wrap_anywhere()
            .build(k),
    })
}

/// Scroll bars hide when idle, so a cut text says that there is more.
pub(crate) fn scroll_hint(long: bool) -> &'static str {
    if long {
        " It is long: scroll to read all of it."
    } else {
        ""
    }
}

fn diff_box(s: &Ide, k: &Kit) -> El {
    let view = new_diff(|s: &Ide| &s.agent.diff, |s: &mut Ide| &mut s.agent.diff).key("agent/diff");
    if s.agent.diff.row_count() > MANY_ROWS {
        let view = view.scroll_bar(true).build(s, k);
        return col().w_full().h(320.0).child(view);
    }
    scroll_box(s, 320.0, view.whole(true).build(s, k), k)
}

/// Whether the diff's box hides rows. `cut` says nothing about a box with many rows, which is not
/// measured: it is from when the diff had fewer, such as while its file was collapsed.
fn rows_hidden(rows: usize, cut: Option<bool>, estimate: impl FnOnce() -> bool) -> bool {
    rows > MANY_ROWS || cut.unwrap_or_else(estimate)
}

/// As tall as `content`, up to `max`. Rune tells after the layout whether all of it shows.
fn scroll_box(s: &Ide, max: f32, content: El, k: &Kit) -> El {
    let all = col()
        // A key for each question: one that takes another's place must be measured anew.
        .key(format!("agent/question-{}", s.agent.items.len()))
        .w_full()
        .max_h(max)
        .scroll(ScrollSpec::default())
        .on_at_bottom(|s: &mut Ide, at_end| {
            // Stays once true: scrolling to the end does not take the words away.
            s.agent.cut = Some(!at_end || s.agent.cut == Some(true));
        })
        .child(content);
    ScrollBar::scroll_bar_styled(all, ScrollBarStyle::from_kit(k))
}

/// The pending question. It shows everything that will happen if the user agrees.
fn question(s: &Ide, approval: &Approval, k: &Kit) -> El {
    if s.right.is_open() && s.agent.shown_at.get().is_none() {
        s.agent.shown_at.set(Some(Instant::now()));
    }
    let panel = s.right.width() - 2.0 * GAP;
    let (title, all_of, shown) = match approval {
        Approval::Edit(edit) => {
            let diff = &s.agent.diff;
            let split = match s.agent.split {
                Some(line) => {
                    let hint = split_hint(true);
                    format!("{hint} First change at line {line} of the file.")
                }
                None => String::new(),
            };
            let hint = if diff.collapsed(0) {
                FOLDED
            } else {
                scroll_hint(rows_hidden(diff.row_count(), s.agent.cut, || {
                    diff_is_long(diff, panel)
                }))
            };
            (
                format!("Change {}?{hint}{split}", s.agent.shown_path(edit)),
                "Allow all changes for this session",
                diff_box(s, k).clip_rounded(k.radius.sm),
            )
        }
        Approval::Command(command) => {
            let shown = visible_command(command);
            (
                format!(
                    "Run this command?{}",
                    scroll_hint(
                        s.agent
                            .cut
                            .unwrap_or_else(|| command_is_long(&shown, panel))
                    )
                ),
                "Allow all commands for this session",
                scroll_box(
                    s,
                    240.0,
                    AnsiLogView::new(&AnsiLog::parse(&shown))
                        .wrap_anywhere(true)
                        .internal_scroll(false)
                        .label("Command")
                        .build(k)
                        // Its own is the card's.
                        .fill(k.c.bg_deep)
                        .key("agent/command"),
                    k,
                ),
            )
        }
    };
    let answer = |label, key, id| button(label, key, id, ButtonVariant::Neutral, k);
    col()
        .w_full()
        .padding(10.0)
        .gap(10.0)
        .radius(8.0)
        .border(1.0, k.c.border_strong)
        .child(
            text(title)
                .font(k.ty.ui)
                .color(k.c.text_base)
                .wrap_anywhere()
                .w_full(),
        )
        .child(shown)
        .child(
            row()
                .key("agent/answers")
                .flex_wrap()
                .w_full()
                .gap(8.0)
                .child(answer("Allow", "agent/allow", "openide.agent.allow"))
                .child(
                    Button::new("Allow for session")
                        .variant(ButtonVariant::Neutral)
                        .control_size(ControlSize::Small)
                        .help(all_of)
                        .on_press(press("openide.agent.allowSession"))
                        .build(k)
                        .key("agent/allow-session"),
                )
                .child(answer("Deny", "agent/deny", "openide.agent.deny")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::poll;
    use crate::commands::Commands;
    use crate::markdown::MAX_DEPTH;
    use openide_agent::agent::ScriptedLlm;
    use openide_agent::config::{ActiveModel, Provider};
    use openide_agent::llm::{Message, Request, ToolCall};
    use openide_agent::tools::plan_write;
    use rune_kit::diff::LineKind;
    use std::fs;

    type Reply = Result<Message, LlmError>;

    fn panel() -> AgentPanel {
        AgentPanel::new(Arc::new(|| {}))
    }

    fn agent(e: Event) -> UiEvent {
        UiEvent::Agent(e)
    }

    fn call(name: &str, args: &str) -> Reply {
        let mut message = Message::assistant("");
        message.tool_calls = vec![ToolCall {
            id: "c".into(),
            name: name.into(),
            arguments: args.into(),
        }];
        Ok(message)
    }

    fn edit_call() -> Reply {
        call(
            "edit_file",
            r#"{"path":"a.txt","old_string":"hello","new_string":"bye"}"#,
        )
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        ws: Workspace,
        panel: AgentPanel,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let ws = Workspace::new(dir.path()).unwrap();
            fs::write(ws.root().join("a.txt"), "hello world").unwrap();
            Fixture {
                _dir: dir,
                ws,
                panel: panel(),
            }
        }

        fn send(&mut self, replies: Vec<Reply>, text: Option<&str>) {
            self.send_to(Arc::new(ScriptedLlm::new(replies)), text);
        }

        fn send_to(&mut self, llm: Arc<dyn Llm>, text: Option<&str>) {
            let text = text.map(str::to_owned);
            self.panel
                .send(llm, "m".into(), self.ws.clone(), Vec::new(), text);
        }

        fn pump_until(&mut self, done: impl Fn(&AgentPanel) -> bool) {
            until(|| {
                self.panel.pump();
                done(&self.panel)
            });
        }

        fn finish(&mut self) {
            self.pump_until(|p| !p.running);
        }

        fn file(&self) -> String {
            fs::read_to_string(self.ws.root().join("a.txt")).unwrap()
        }
    }

    fn until(mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(20), "nothing arrived");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Streams "part" and then waits for the cancel, as a slow server does.
    struct SlowLlm;

    impl Llm for SlowLlm {
        fn stream(&self, _: &Request, on_text: &mut dyn FnMut(&str), cancel: &AtomicBool) -> Reply {
            on_text("part");
            until(|| cancel.load(Ordering::Relaxed));
            Err(LlmError::Cancelled)
        }
    }

    #[test]
    fn text_is_one_item_until_something_else_comes() {
        let mut p = panel();
        for t in ["a", "b"] {
            p.apply_event(agent(Event::Text(t.into())));
        }
        p.apply_event(agent(Event::ToolStart {
            name: "search".into(),
            summary: "search x".into(),
        }));
        p.apply_event(agent(Event::Text("c".into())));
        assert!(matches!(
            &p.items[..],
            [Item::Assistant(ab), Item::Tool { .. }, Item::Assistant(c)] if ab == "ab" && c == "c"
        ));
    }

    #[test]
    fn a_tool_is_one_item_with_its_output() {
        let mut p = panel();
        p.apply_event(agent(Event::ToolStart {
            name: "edit_file".into(),
            summary: "edit_file a".into(),
        }));
        p.apply_event(UiEvent::Ask(Approval::Command("x".into())));
        p.answer(Decision::Allow);
        p.apply_event(agent(Event::ToolEnd {
            name: "edit_file".into(),
            ok: false,
            output: "no".into(),
        }));
        assert!(matches!(
            &p.items[..],
            [Item::Tool { output: Some(o), ok: false, .. }, Item::Ask { .. }] if o == "no"
        ));
        assert!(p.tool_ended);
        p.toggle_output(0);
        assert_eq!(p.open[&0].plain_text(), "no");
        p.toggle_output(0);
        assert!(p.open.is_empty());
    }

    #[test]
    fn a_question_is_answered_once() {
        let mut p = panel();
        p.running = true;
        p.apply_event(UiEvent::Ask(Approval::Command("ls".into())));
        assert!(p.asking());
        assert_eq!(p.status(), "Waiting for approval");
        p.answer(Decision::Deny);
        assert_eq!(p.status(), "Working");
        p.answer(Decision::Allow);
        assert!(matches!(
            &p.items[..],
            [Item::Ask {
                answered: Some(Decision::Deny),
                ..
            }]
        ));
    }

    #[test]
    fn errors_and_done() {
        let mut p = panel();
        p.running = true;
        p.apply_event(agent(Event::Error(LlmError::Auth("x".into()))));
        assert!(matches!(&p.items[..], [Item::Error(e)] if e.contains('x')));
        p.apply_event(agent(Event::Done));
        assert!(!p.running && !p.can_retry());
        assert_eq!(p.status(), "Idle");
    }

    #[test]
    fn an_allowed_edit_changes_the_file() {
        let mut f = Fixture::new();
        f.send(vec![edit_call(), Ok(Message::assistant("ok"))], Some("go"));
        f.pump_until(AgentPanel::asking);
        assert_eq!(f.file(), "hello world");
        assert_eq!(f.panel.diff.files()[0].path(), "a.txt");
        f.panel.answer(Decision::Allow);
        f.finish();
        assert_eq!(f.file(), "bye world");
        // The agent is back, and a finished reply has nothing to retry.
        assert_eq!(f.panel.agent.as_ref().unwrap().history.len(), 5);
        assert!(!f.panel.can_retry());
    }

    #[test]
    fn stop_denies_the_pending_question() {
        let mut f = Fixture::new();
        f.send(vec![edit_call()], Some("go"));
        f.pump_until(AgentPanel::asking);
        f.panel.stop();
        f.finish();
        assert_eq!(f.file(), "hello world");
        assert!(f.panel.can_retry());
    }

    #[test]
    fn stop_denies_a_question_that_is_on_its_way() {
        let mut f = Fixture::new();
        f.send(vec![edit_call()], Some("go"));
        // Sent, but not taken in yet: the second event is the question.
        let rx = f.panel.events.take().unwrap();
        let first = [rx.recv().unwrap(), rx.recv().unwrap()];
        f.panel.events = Some(rx);
        f.panel.stop();
        for e in first {
            f.panel.apply_event(e);
        }
        f.finish();
        assert_eq!(f.file(), "hello world");
    }

    #[test]
    fn stop_ends_a_reply_and_retry_starts_a_new_one() {
        let mut f = Fixture::new();
        f.send_to(Arc::new(SlowLlm), Some("go"));
        f.pump_until(|p| p.items.len() == 2);
        f.send(vec![], Some("ignored while running"));
        f.panel.stop();
        f.finish();
        assert!(f.panel.can_retry());
        f.send(vec![Ok(Message::assistant("whole"))], None);
        f.finish();
        assert!(matches!(
            &f.panel.items[..],
            [Item::User(_), Item::Assistant(a), Item::Assistant(b)] if a == "part" && b == "whole"
        ));
        assert_eq!(f.panel.agent.as_ref().unwrap().history.len(), 3);
    }

    #[test]
    fn stop_ends_a_running_command() {
        let mut f = Fixture::new();
        let slow = if cfg!(windows) {
            r#"{"command":"echo x> started && ping -n 60 127.0.0.1"}"#
        } else {
            r#"{"command":"echo x> started && sleep 60"}"#
        };
        f.send(vec![call("run_command", slow)], Some("go"));
        f.pump_until(AgentPanel::asking);
        f.panel.answer(Decision::Allow);
        until(|| f.ws.root().join("started").exists());
        f.panel.stop();
        f.finish(); // gives up long before the command would end
    }

    #[test]
    fn closing_the_window_ends_the_thread() {
        let mut f = Fixture::new();
        f.send(vec![edit_call()], Some("go"));
        // Whether the question has arrived or not.
        f.panel.shut_down();
        assert!(f.panel.thread.as_ref().is_none_or(|t| t.is_finished()));
        assert_eq!(f.file(), "hello world");
    }

    #[test]
    fn an_error_can_be_retried() {
        let mut f = Fixture::new();
        f.send(vec![Err(LlmError::Other("down".into()))], Some("go"));
        f.finish();
        assert!(f.panel.can_retry());
    }

    #[test]
    fn a_new_chat_ends_the_thread_and_changes_nothing() {
        let mut f = Fixture::new();
        f.send(vec![edit_call()], Some("go"));
        f.pump_until(AgentPanel::asking);
        let thread = f.panel.thread.take().unwrap();
        f.panel.input = TextEdit::new("draft");
        f.panel.new_chat();
        thread.join().unwrap();
        assert_eq!(f.file(), "hello world");
        assert!(f.panel.items.is_empty() && !f.panel.running && f.panel.agent.is_none());
        assert_eq!(f.panel.input.text, "draft");
    }

    #[test]
    fn a_new_chat_keeps_the_diff_state_and_the_width() {
        let mut p = panel();
        let ask = |after: &str| {
            UiEvent::Ask(Approval::Edit(Edit {
                path: "a".into(),
                before: String::new(),
                after: after.into(),
            }))
        };
        // Rune tells the width only when it changes, and lines are split to fit in it.
        p.width = 240.0;
        p.apply_event(ask("one"));
        let rev = p.diff.rev();
        p.new_chat();
        assert!(p.diff.rev() > rev && p.diff.files().is_empty());
        let rev = p.diff.rev();
        p.apply_event(ask(&"a".repeat(40)));
        assert!(p.diff.rev() > rev);
        assert_eq!(p.diff.files()[0].hunks[0].lines.len(), 6);
    }

    #[test]
    fn another_model_is_asked_about_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        let ws = Workspace::new(ide.folder.as_ref().unwrap()).unwrap();
        let mut asked = Vec::new();
        for (provider, model) in [("A", "m"), ("A", "m"), ("B", "m"), ("B", "n")] {
            ide.use_model(provider, model);
            let args = r#"{"path":"a.txt","content":"x"}"#;
            let replies = vec![
                call("read_file", r#"{"path":"a.txt"}"#),
                call("write_file", args),
                Ok(Message::assistant("ok")),
            ];
            let llm = Arc::new(ScriptedLlm::new(replies));
            let go = Some("go".into());
            ide.agent
                .send(llm, model.into(), ws.clone(), Vec::new(), go);
            let before = ide.agent.items.len();
            until(|| {
                ide.agent.pump();
                ide.agent.answer(Decision::AllowSession);
                !ide.agent.running
            });
            let new = &ide.agent.items[before..];
            asked.push(new.iter().any(|i| matches!(i, Item::Ask { .. })));
        }
        assert_eq!(asked, [true, false, true, true]);
    }

    #[test]
    fn the_agent_does_not_replace_what_auto_save_wrote_since_it_read() {
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        f.ide.cfg.editor.auto_save = openide_agent::config::AutoSave::AfterDelay;
        f.open("a.txt");
        let ws = Workspace::new(f.ide.folder.as_ref().unwrap()).unwrap();
        let run = |ide: &mut Ide, replies| {
            let llm = Arc::new(ScriptedLlm::new(replies));
            let go = Some("go".into());
            ide.agent.send(llm, "m".into(), ws.clone(), Vec::new(), go);
            until(|| {
                ide.pump_agent();
                ide.agent.answer(Decision::AllowSession);
                !ide.agent.running
            });
        };
        let done = || Ok(Message::assistant("ok"));
        let new = r#"{"path":"new.txt","content":"x"}"#;
        let read = call("read_file", r#"{"path":"a.txt"}"#);
        run(&mut f.ide, vec![read, call("write_file", new), done()]);
        assert!(f.path("new.txt").exists());
        // The user types, and pauses.
        f.edit();
        assert!(f.ide.tick(Instant::now() + Duration::from_secs(1)).0);
        let old = r#"{"path":"a.txt","content":"text\nand the agent's\n"}"#;
        run(&mut f.ide, vec![call("write_file", old), done()]);
        let disk = std::fs::read_to_string(f.path("a.txt")).unwrap();
        assert_eq!(disk, "new text\n");
        assert_eq!(f.ide.docs[0].text.text, "new text\n");
    }

    #[test]
    fn a_new_chat_stops_a_reply_that_is_streaming() {
        let mut f = Fixture::new();
        f.send_to(Arc::new(SlowLlm), Some("go"));
        f.pump_until(|p| p.items.len() == 2);
        let (thread, cancel) = (f.panel.thread.take().unwrap(), f.panel.cancel.clone());
        f.panel.new_chat();
        assert!(cancel.load(Ordering::Relaxed));
        thread.join().unwrap();
    }

    #[test]
    fn a_failed_thread_is_reported() {
        struct Broken;
        impl Llm for Broken {
            fn stream(&self, _: &Request, _: &mut dyn FnMut(&str), _: &AtomicBool) -> Reply {
                panic!("broken on purpose")
            }
        }
        let mut f = Fixture::new();
        f.send_to(Arc::new(Broken), Some("go"));
        f.finish();
        assert!(matches!(f.panel.items.last(), Some(Item::Error(_))));
        assert!(f.panel.agent.is_none() && !f.panel.can_retry());
    }

    #[test]
    fn a_tool_that_never_ended_has_failed() {
        let mut p = panel();
        p.apply_event(agent(Event::ToolStart {
            name: "search".into(),
            summary: "search x".into(),
        }));
        p.apply_event(agent(Event::Done));
        assert!(matches!(
            &p.items[..],
            [Item::Tool {
                output: Some(_),
                ok: false,
                ..
            }]
        ));
    }

    #[test]
    fn hidden_characters_are_spelled_out() {
        assert_eq!(visible("a b\tc\n\u{e9}"), "a b\tc\n\u{e9}");
        for blank in "\u{2800}\u{3164}\u{ffa0}\u{115f}\u{1160}\u{1d159}\u{16fe4}\u{13441}".chars() {
            assert!(visible(&blank.to_string()).starts_with("<U+"), "{blank:?}");
        }
        assert_eq!(
            visible("\u{1b}[8m\r\0\u{7f}\u{202e}\u{a0}\u{200b}"),
            "\u{241b}[8m\u{240d}\u{2400}\u{2421}<U+202E><U+00A0><U+200B>"
        );
        assert_eq!(visible_command("a\nrm b"), "a\u{240a}\nrm b");
        // A character and the text that stands for it must not look the same.
        for (real, posing) in [("\0", "\u{2400}"), ("\u{202e}", "<U+202E>")] {
            assert_ne!(visible(real), visible(posing));
        }
    }

    #[test]
    fn changed_line_ends_show_in_the_diff() {
        let edit = |before: &str, after: &str| {
            let edit = Edit {
                path: "a".into(),
                before: before.into(),
                after: after.into(),
            };
            let (d, _) = diff(&edit, "a", 320.0);
            (d.files()[0].deletions(), d.files()[0].additions())
        };
        assert_eq!(edit("a\r\nb\r\n", "a\r\nc\r\n"), (1, 1));
        assert_eq!(edit("a\r\nb\r\n", "a\nb\n"), (2, 2));
        assert_eq!(edit("", "a\0b"), (0, 1)); // else shown as binary, without its text
    }

    #[test]
    fn a_change_far_into_a_long_line_is_shown() {
        let long = |c: &str| format!("{}{c}{}\n", "(".repeat(5000), "\t\u{e9}".repeat(3000));
        let edit = Edit {
            path: "a".into(),
            before: long("OLD"),
            after: long("NEW"),
        };
        let (d, _) = diff(&edit, "a", 320.0);
        let hunks = &d.files()[0].hunks;
        let lines: Vec<_> = hunks.iter().flat_map(|h| &h.lines).collect();
        // `DiffView` makes four bytes of each of these at most, and shows 4096.
        assert!(lines.iter().all(|l| l.text.len() * 4 <= 4096));
        for (kind, text) in [(LineKind::Removed, "OLD"), (LineKind::Added, "NEW")] {
            assert!(
                lines
                    .iter()
                    .any(|l| l.kind == kind && l.text.contains(text))
            );
        }
        // The changed word is marked, also in a piece of full length.
        let words = |c: &str| format!("{}{c}{}\n", "ab ".repeat(500), " cd".repeat(500));
        let [before, after] = visible_texts(&words("OLD"), &words("NEW"));
        let d = FileDiff::from_texts("a", &before, &after);
        let changed: Vec<_> = d.hunks.iter().flat_map(|h| &h.lines).collect();
        assert!(changed.iter().any(|l| l.kind == LineKind::Added
            && l.text.len() == MAX_LINE + SPLIT.len_utf8()
            && !l.changes.is_empty()));
        // A character that is spelled out stays in one piece.
        for before in 982..=990 {
            let text = split_long_lines(&visible(&format!("{}\u{202e}b", "a".repeat(before))));
            assert!(text.contains("<U+202E>") && was_split(&text));
        }
        // Nothing is lost, and a real line end where one was split is a difference.
        let [before, _] = visible_texts(&edit.before, "");
        assert_eq!(before.replace("\u{21b5}\n", ""), edit.before);
        let line = "a".repeat(MAX_LINE + 1);
        let posing = format!("{}\u{21b5}\na", "a".repeat(MAX_LINE));
        let [split, posing] = visible_texts(&line, &posing);
        assert_ne!(split, posing);
    }

    #[test]
    fn every_line_fits_in_a_row_of_the_diff() {
        let texts = [
            "QmFz".repeat(75) + "TAIL",
            format!("{} ;{}TAIL", "a".repeat(18), "b".repeat(16)),
            format!("{} ){}TAIL\n", "a".repeat(18), " ".repeat(200)),
            "\t\u{6f22}x".repeat(50) + "TAIL",
            "a\u{202e}".repeat(20) + "TAIL",
            "\u{1242b}".repeat(7) + "=eval(...);TAIL",
            "0123456789abcdef\n".repeat(1200) + "TAIL", // line numbers of 4 digits
        ];
        for (text, panel) in texts
            .iter()
            .flat_map(|t| [240.0, 320.0, 560.0].map(|p| (t, p)))
        {
            let edit = Edit {
                path: "a".into(),
                before: String::new(),
                after: text.clone(),
            };
            let (d, split) = diff(&edit, "a", panel);
            let lines: Vec<_> = d.files()[0].hunks.iter().flat_map(|h| &h.lines).collect();
            // Panel, less the paddings, two line numbers and the mark at the side.
            let digits = (lines.len().ilog10() + 1).max(3) as f32;
            let room = panel - 116.0 - 2.0 * (digits * 7.8);
            let mut shown = String::new();
            for line in &lines {
                let (code, mark) = match line.text.strip_suffix(SPLIT) {
                    Some(code) => (code, "."),
                    None => (&*line.text, "\n"),
                };
                let columns = code.chars().map(|c| match c {
                    '\t' => 4,
                    '\u{1242b}' => 8, // 60.3 points
                    '\u{6f22}' => 2,
                    _ => {
                        assert!(c.is_ascii());
                        1
                    }
                });
                let columns = columns.sum::<usize>() + usize::from(mark == ".");
                assert!(
                    columns as f32 * 7.8 <= room,
                    "{columns} columns at {panel}: {code}"
                );
                shown.push_str(code);
                shown.push_str(mark.trim_start_matches('.'));
            }
            assert_eq!(
                shown.trim_end_matches('\n'),
                visible(text).trim_end_matches('\n')
            );
            assert_eq!(split, lines.len() != text.lines().count());
        }
        // A character that is spelled out stays in one piece.
        for before in 0..20 {
            let text = visible(&format!("{}\u{202e}b", "a".repeat(before)));
            assert!(split_at_columns(&text, 18).contains("<U+202E>"));
        }
        // Rune lets characters of most scripts be as wide as they are.
        assert_eq!(
            split_at_columns("\u{1242b}a\n\u{1242b}", 6), // no row has room for it
            "\u{1242b}\u{21b5}\na\n\u{1242b}"
        );
        assert_eq!(
            split_at_columns("\u{1242b}\u{1242b}\u{1242b}abcdefghijk", 18),
            "\u{1242b}\u{1242b}\u{21b5}\n\u{1242b}abcdefghi\u{21b5}\njk"
        );
        for (text, columns) in [
            ("a\t", 5),
            ("\u{e9}\u{436}\u{3b1}\u{2014}", 8),
            ("\u{6f22}\u{ac00}\u{1f600}", 6),
            ("\u{102a}", 8),
            ("\u{bf5}", 8),
            ("\u{fdfd}", 8),
            ("\u{e000}", 8),
        ] {
            assert_eq!(row_width(text), columns, "{text}");
        }
        // Nothing to split.
        assert_eq!(split_at_columns("fn f() {}\n\tx\n", 18), "fn f() {}\n\tx\n");
    }

    #[test]
    fn the_first_changed_line_is_told() {
        let mut p = panel();
        let tail = "x".repeat(200);
        for (before, after, line) in [("a\nb", "a\nb\n", 2), ("a\nb\n", "a\nb\r\n", 2)] {
            p.apply_event(UiEvent::Ask(Approval::Edit(Edit {
                path: "a".into(),
                before: before.replace('b', &tail),
                after: after.replace('b', &tail),
            })));
            assert_eq!(p.split, Some(line), "{before:?} {after:?}");
            p.answer(Decision::Deny);
        }
    }

    #[test]
    fn the_diff_follows_the_width_of_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        ide.agent.apply_event(UiEvent::Ask(Approval::Edit(Edit {
            path: "a".into(),
            before: String::new(),
            after: "a".repeat(40),
        })));
        let rows = |ide: &Ide| ide.agent.diff.files()[0].hunks[0].lines.len();
        assert_eq!(rows(&ide), 3);
        assert!(ide.agent.diff.wrap() && !ide.pump_agent());
        // Rune draws a row anew only if this grew.
        let rev = ide.agent.diff.rev();
        ide.agent.width = 240.0;
        assert!(ide.pump_agent() && ide.agent.diff.rev() > rev);
        assert_eq!(rows(&ide), 6);
        assert_eq!(ide.agent.split, Some(1));
        // As many columns as before.
        let rev = ide.agent.diff.rev();
        ide.agent.width = 241.0;
        assert!(!ide.pump_agent() && ide.agent.diff.rev() == rev);
        ide.agent.width = 560.0;
        assert!(ide.pump_agent() && ide.agent.split.is_none());
        assert_eq!(rows(&ide), 1);
        assert!(!ide.pump_agent());
        let rev = ide.agent.diff.rev();
        ide.agent.answer(Decision::Deny);
        assert!(ide.agent.diff.rev() > rev);
    }

    #[test]
    fn wrapped_lines_count_as_long() {
        let long = |after: &str| {
            let edit = Edit {
                path: "a".into(),
                before: String::new(),
                after: after.into(),
            };
            diff_is_long(&diff(&edit, "a", 320.0).0, 320.0)
        };
        assert!(!long("one\ntwo\n"));
        assert!(long(&format!("{0}\n{0}\n", "word ".repeat(60))));
        // Two such words and a space do not fit in a row of 20: 18 rows.
        assert!(long(&["tenletters"; 18].join(" ")));
        assert!(long(&"x\n".repeat(30)));
        assert!(command_is_long(&"word ".repeat(60), 320.0));
        assert!(command_is_long(&["seventeen-letters"; 11].join(" "), 320.0));
        assert!(command_is_long(&"echo a\n".repeat(12), 320.0));
        assert!(!command_is_long("cargo test", 320.0));
    }

    #[test]
    fn hidden_rows_are_always_known() {
        for (rows, cut, estimate, hidden) in [
            (MANY_ROWS + 1, Some(false), false, true), // measured while collapsed
            (MANY_ROWS + 1, None, false, true),
            (MANY_ROWS, Some(true), false, true),
            (MANY_ROWS, Some(false), true, false),
            (MANY_ROWS, None, true, true),
            (MANY_ROWS, None, false, false),
        ] {
            let got = rows_hidden(rows, cut, || estimate);
            assert_eq!(got, hidden, "{rows} {cut:?} {estimate}");
        }
    }

    fn ide(dir: &tempfile::TempDir) -> Ide {
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("a.txt"), "one ``` two\n").unwrap();
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        ide.open_folder(work);
        ide
    }

    /// The window's thread has a stack of 1 MiB on Windows, and the text comes from a model.
    #[test]
    fn nested_markdown_leaves_room_on_the_stack() {
        let step = |mark: &str| (0..76).map(|n| "\t".repeat(n) + mark + "x\n").collect();
        let shapes: [String; 7] = [
            step("- - "),
            (0..300).map(|n| "> ".repeat(n) + "x\n").collect(),
            // This one is too much for a release build too.
            ">".repeat(510) + "x",
            // Such a line end counts for Rune too.
            "x\r".to_owned() + &"- ".repeat(200) + "x",
            "**a *b ".repeat(2000) + &"c* d** ".repeat(2000),
            // As deep as it may be.
            "- ".repeat(MAX_DEPTH) + "x",
            ">".repeat(MAX_DEPTH - 1) + " x",
        ];
        // A debug build has no room in 1 MiB for the window alone.
        let stack = if cfg!(debug_assertions) { 1536 } else { 1024 };
        for (n, odd) in shapes.into_iter().enumerate() {
            println!("shape {n}");
            let drawn = move || {
                let dir = tempfile::tempdir().unwrap();
                let mut rt = crate::testing::window(ide(&dir));
                // It comes in pieces, and those before it are drawn too.
                for part in [&odd[..odd.len() / 2], &odd[odd.len() / 2..]] {
                    let part = agent(Event::Text(part.into()));
                    rt.update(|s, _| s.agent.apply_event(part));
                    rt.frame(0.3);
                    rt.frame(0.3);
                }
                assert!(rt.find("agent/item-0").is_some());
                assert_eq!(rt.state.agent.plain.contains(&0), n < 4);
            };
            let small = std::thread::Builder::new().stack_size(stack << 10);
            small.spawn(drawn).unwrap().join().unwrap();
        }
    }

    #[test]
    fn nothing_is_sent_without_a_model_and_the_text_stays() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        ide.agent.input = TextEdit::new("hi");
        assert!(Commands::run(&mut ide, "openide.agent.send"));
        assert!(ide.agent.items.is_empty() && !ide.agent.running);
        assert_eq!(ide.agent.input.text, "hi");
    }

    #[test]
    fn a_message_names_the_open_file_and_its_error_reaches_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        // Nothing listens there: the run ends with an error and no network is used.
        ide.cfg.providers = vec![Provider {
            name: "agent panel test".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            key_env: None,
            models: vec!["m".into()],
        }];
        ide.cfg.active = Some(ActiveModel {
            provider: "agent panel test".into(),
            model: "m".into(),
        });
        let path = ide.folder.clone().unwrap().join("a.txt");
        ide.open_file(&path);
        ide.docs[0].text.set_selection(4, 11);
        ide.agent.input = TextEdit::new(" hi ");
        assert!(Commands::run(&mut ide, "openide.agent.toggleSelection"));
        assert!(Commands::run(&mut ide, "openide.agent.send"));
        assert!(ide.agent.input.text.is_empty() && ide.agent.include_selection.is_none());
        let Item::User(sent) = &ide.agent.items[0] else {
            panic!("no message")
        };
        assert_eq!(
            sent,
            "Open file: a.txt\n\nSelected text:\n````text\n``` two\n````\n\nhi"
        );
        until(|| {
            poll(&mut ide);
            !ide.agent.running
        });
        assert!(matches!(ide.agent.items.last(), Some(Item::Error(_))));
        assert!(ide.agent.can_retry());

        // Another folder is another conversation.
        let folder = ide.folder.clone().unwrap();
        ide.open_folder(folder);
        assert!(ide.agent.items.is_empty() && !ide.agent.can_retry());
    }

    /// Answers one request per reply, as a provider streams it.
    fn serve(replies: Vec<String>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for reply in replies {
                let (mut peer, _) = listener.accept().unwrap();
                let mut got = Vec::new();
                let mut chunk = [0; 4096];
                // The whole request: a peer that closes with some unread resets the connection.
                loop {
                    let n = peer.read(&mut chunk).unwrap();
                    assert!(n > 0);
                    got.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&got).to_lowercase();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = head.split("content-length: ").nth(1).unwrap();
                    let length: usize = length.lines().next().unwrap().trim().parse().unwrap();
                    if body.len() >= length {
                        break;
                    }
                }
                let body = format!("data: {reply}\n\ndata: [DONE]\n\n");
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n";
                let length = body.len();
                write!(
                    peer,
                    "{head}Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                )
                .unwrap();
            }
        });
        url
    }

    #[test]
    fn commands_do_not_see_the_keys_of_any_provider() {
        // Cargo sets these for tests. Two stand in for keys; the third shows that others pass.
        let [a, b, other] = ["CARGO_MANIFEST_DIR", "CARGO_PKG_NAME", "CARGO_PKG_VERSION"];
        let command = if cfg!(windows) {
            format!("echo [%{a}%][%{b}%][%{other}%]")
        } else {
            format!("echo [${a}][${b}][${other}]")
        };
        let arguments = serde_json::json!({ "command": command }).to_string();
        let ask = serde_json::json!({ "choices": [{ "delta": { "tool_calls": [{
            "index": 0, "id": "c", "function": { "name": "run_command", "arguments": arguments },
        }] } }] });
        let end = serde_json::json!({ "choices": [{ "delta": { "content": "ok" } }] });
        let url = serve(vec![ask.to_string(), end.to_string()]);

        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        let provider = |name: &str, key_env: Option<&str>| Provider {
            name: name.into(),
            base_url: url.clone(),
            key_env: key_env.map(str::to_owned),
            models: vec!["m".into()],
        };
        ide.cfg.providers = vec![
            provider("scrub test a", Some(a)),
            provider("scrub test none", None),
            provider("scrub test b", Some(b)),
        ];
        ide.cfg.active = Some(ActiveModel {
            provider: "scrub test a".into(),
            model: "m".into(),
        });
        assert!(ide.run_agent(Some("go".into())));
        until(|| {
            poll(&mut ide);
            ide.agent.asking() || !ide.agent.running
        });
        ide.agent.answer(Decision::Allow);
        until(|| {
            poll(&mut ide);
            !ide.agent.running
        });
        let output = ide.agent.items.iter().find_map(|item| match item {
            Item::Tool { output, .. } => output.as_deref(),
            _ => None,
        });
        let output = output.expect("no command ran");
        let value = |name| std::env::var(name).unwrap();
        assert!(output.contains(&value(other)), "{output}");
        assert!(
            !output.contains(&value(a)) && !output.contains(&value(b)),
            "{output}"
        );
    }

    /// Which programs start and where keys go is in there.
    #[test]
    fn the_agent_cannot_write_the_settings_of_an_app_kept_in_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        for file in ["config.json", "config.json.tmp", "keybindings.json"] {
            let arguments = serde_json::json!({ "path": file, "content": "[]" }).to_string();
            let write = serde_json::json!({ "choices": [{ "delta": { "tool_calls": [{
                "index": 0, "id": "c",
                "function": { "name": "write_file", "arguments": arguments },
            }] } }] });
            let end = serde_json::json!({ "choices": [{ "delta": { "content": "ok" } }] });
            let mut ide = Ide::new(dir.path().join("config.json"));
            ide.open_folder(dir.path().to_owned());
            ide.cfg.providers = vec![Provider {
                name: "own settings".into(),
                base_url: serve(vec![write.to_string(), end.to_string()]),
                key_env: None,
                models: vec!["m".into()],
            }];
            ide.cfg.active = Some(ActiveModel {
                provider: "own settings".into(),
                model: "m".into(),
            });
            assert!(ide.run_agent(Some("go".into())));
            until(|| {
                poll(&mut ide);
                assert!(!ide.agent.asking(), "{file}");
                !ide.agent.running
            });
            let said = ide.agent.items.iter().any(|item| {
                matches!(item, Item::Tool { output: Some(o), .. } if o.contains("own settings"))
            });
            assert!(said, "{file}");
        }
        assert!(!dir.path().join("keybindings.json").exists());
    }

    /// What is in there runs, or tells what runs.
    #[test]
    fn the_agent_cannot_write_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let ide = Ide::new(dir.path().join("config.json"));
        let ws = ide.agent_workspace(dir.path()).unwrap();
        for file in [
            "extensions/extensions.json",
            "extensions/me.first-1.0.0/main.js",
            "extensions-data/User/settings.json",
        ] {
            let refused = plan_write(&ws, file, "x").err().unwrap();
            assert!(refused.contains("own settings"), "{file}: {refused}");
        }
        assert!(plan_write(&ws, "extensions.txt", "x").is_ok());
    }

    #[test]
    fn an_allowed_edit_is_not_tidied() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        ide.cfg.editor.trim_trailing_whitespace = true;
        ide.cfg.editor.insert_final_newline = true;
        let ws = Workspace::new(ide.folder.as_ref().unwrap()).unwrap();
        let path = ws.root().join("a.txt");
        fs::write(&path, "hello world  ").unwrap();
        ide.open_file(&path);
        let llm = ScriptedLlm::new(vec![edit_call(), Ok(Message::assistant("ok"))]);
        let go = Some("go".to_owned());
        ide.agent
            .send(Arc::new(llm), "m".into(), ws, Vec::new(), go);
        let pump = |ide: &mut Ide, done: fn(&AgentPanel) -> bool| {
            until(|| {
                crate::app::poll(ide);
                done(&ide.agent)
            })
        };
        pump(&mut ide, AgentPanel::asking);
        ide.agent.answer(Decision::Allow);
        pump(&mut ide, |p| !p.running);
        assert_eq!(fs::read_to_string(&path).unwrap(), "bye world  ");
        assert_eq!(ide.docs[0].text.text, "bye world  ");
        assert!(!ide.docs[0].dirty());
    }

    #[test]
    fn a_finished_tool_reloads_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        ide.watch = None; // the panel alone must do it
        let path = ide.folder.clone().unwrap().join("a.txt");
        ide.open_file(&path);
        fs::write(&path, "written by the agent").unwrap();
        let (tx, rx) = channel();
        ide.agent.events = Some(rx);
        tx.send(agent(Event::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            output: String::new(),
        }))
        .unwrap();
        assert!(ide.pump_agent());
        assert_eq!(ide.docs[0].text.text, "written by the agent");
        assert!(ide.effects.is_empty());
    }

    #[test]
    fn after_picking_a_model_typing_does_not_reach_the_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        for close in ["workbench.action.closeQuickOpen", ""] {
            assert!(Commands::run(&mut ide, "openide.model.pick"));
            ide.effects.clear();
            if close.is_empty() {
                crate::quick_open::choose(&mut ide, "0");
            } else {
                assert!(Commands::run(&mut ide, close));
            }
            assert_eq!(ide.effects, [Effect::Focus("agent/input")]);
        }
    }

    #[test]
    fn a_click_just_after_a_question_appears_does_not_allow_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = ide(&dir);
        let ask = || UiEvent::Ask(Approval::Command("ls".into()));
        let long_ago = Instant::now().checked_sub(TOO_SOON);
        ide.agent.shown_at.set(long_ago); // the question before
        ide.agent.apply_event(ask());
        assert!(Commands::run(&mut ide, "openide.agent.allow"));
        assert!(ide.agent.asking() && ide.agent.shown_at.get().is_none());
        view(&ide, rune_theme_opencode::kit(true));
        let shown = ide.agent.shown_at.get();
        assert!(shown.is_some());
        view(&ide, rune_theme_opencode::kit(true));
        assert_eq!(ide.agent.shown_at.get(), shown);
        assert!(Commands::run(&mut ide, "openide.agent.allow"));
        assert!(ide.agent.asking());
        ide.agent.shown_at.set(long_ago);
        assert!(Commands::run(&mut ide, "openide.agent.allow"));
        assert!(!ide.agent.asking());
        ide.agent.apply_event(ask());
        assert!(Commands::run(&mut ide, "openide.agent.deny"));
        assert!(!ide.agent.asking());
    }
}
