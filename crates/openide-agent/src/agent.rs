//! The loop: send the conversation, run the tools the model asks for, feed the results back.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};

use serde_json::Value;

use crate::llm::{Llm, LlmError, Message, Request, Role, ToolCall};
use crate::tools::{self, Edit};
use crate::workspace::Workspace;

pub const MAX_TURNS: usize = 25;
pub const HISTORY_BUDGET_BYTES: usize = 400_000;
const DROPPED: &str = "[output dropped]";
pub(crate) const CANCELLED: &str = "Cancelled.";
const NOT_READ: &str = "Read the file before replacing it.";
const TOO_LARGE: &str = "Too large to replace whole; use edit_file.";
const CHANGED: &str = "File changed since you read it. Read it again.";

#[derive(Clone, Debug)]
pub enum Approval {
    Edit(Edit),
    Command(String),
}

// `tools` defines `Edit` without these, and both `Approval` and the UI need them.
impl Clone for Edit {
    fn clone(&self) -> Edit {
        Edit {
            path: self.path.clone(),
            before: self.before.clone(),
            after: self.after.clone(),
        }
    }
}

// File contents are left out so that logging an event does not dump them.
impl fmt::Debug for Edit {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Edit")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Decision {
    Allow,
    AllowSession,
    Deny,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// Assistant text fragment.
    Text(String),
    ToolStart {
        name: String,
        summary: String,
    },
    ToolEnd {
        name: String,
        ok: bool,
        output: String,
    },
    Error(LlmError),
    Done,
}

pub trait Host {
    fn emit(&mut self, e: Event);
    /// Called on the agent thread; may block.
    fn approve(&mut self, a: &Approval) -> Decision;
}

pub struct Agent {
    pub model: String,
    pub history: Vec<Message>,
    allow_edits: bool,
    allow_commands: bool,
    /// By real path, the hash of each file as the model last read all of it or wrote it.
    seen: HashMap<PathBuf, u64>,
}

fn hash(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

impl Agent {
    pub fn new(model: String, ws: &Workspace) -> Agent {
        let root = ws.root();
        let folder = root.file_name().unwrap_or(root.as_os_str());
        let prompt = format!(
            "You are OpenIDE's coding agent, working in the folder \"{}\". All paths are \
             relative to that folder. Read a file before you edit it. To change an existing \
             file, prefer edit_file over write_file. Be brief.",
            folder.to_string_lossy()
        );
        Agent {
            model,
            history: vec![Message::system(prompt)],
            allow_edits: false,
            allow_commands: false,
            seen: HashMap::new(),
        }
    }

    /// "New chat": keeps the system prompt and forgets the session allows.
    pub fn reset(&mut self) {
        self.history.truncate(1);
        self.seen.clear();
        self.forget_allows();
    }

    /// From here on every change and command is asked about again.
    pub fn forget_allows(&mut self) {
        self.allow_edits = false;
        self.allow_commands = false;
    }

    /// Appends the user message (`None` retries from the current history) and loops until the
    /// model stops calling tools, `MAX_TURNS`, an error, or cancel. Always ends with `Done`.
    pub fn run(
        &mut self,
        llm: &dyn Llm,
        ws: &Workspace,
        host: &mut dyn Host,
        user: Option<String>,
        scrub_env: &[String],
        cancel: &AtomicBool,
    ) {
        if let Some(user) = user {
            self.history.push(Message::user(user));
        }
        // A Stop is the user's own doing, not a failure to report.
        if let Err(e) = self.turns(llm, ws, host, scrub_env, cancel)
            && e != LlmError::Cancelled
        {
            host.emit(Event::Error(e));
        }
        host.emit(Event::Done);
    }

    fn turns(
        &mut self,
        llm: &dyn Llm,
        ws: &Workspace,
        host: &mut dyn Host,
        scrub_env: &[String],
        cancel: &AtomicBool,
    ) -> Result<(), LlmError> {
        let specs = tools::specs();
        for _ in 0..MAX_TURNS {
            if cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            trim_history(&mut self.history, HISTORY_BUDGET_BYTES);
            let request = Request {
                model: &self.model,
                messages: &self.history,
                tools: Some(&specs),
            };
            let mut reply = llm.stream(
                &request,
                &mut |text| host.emit(Event::Text(text.to_string())),
                cancel,
            )?;
            let calls = reply.tool_calls.clone();
            // Some servers parse old arguments and reject the whole request.
            for c in &mut reply.tool_calls {
                if serde_json::from_str::<serde_json::Map<String, Value>>(&c.arguments).is_err() {
                    c.arguments = "{}".into();
                }
            }
            self.history.push(reply);
            if calls.is_empty() {
                return Ok(());
            }
            // Every call gets its answer, even after a cancel: providers reject a gap.
            for call in calls {
                let output = if cancel.load(Ordering::Relaxed) {
                    CANCELLED.to_string()
                } else {
                    self.tool(&call, ws, host, scrub_env, cancel)
                };
                self.history.push(Message::tool(call.id, output));
            }
        }
        if !cancel.load(Ordering::Relaxed) {
            host.emit(Event::Text(format!("\n[Stopped after {MAX_TURNS} steps]")));
        }
        Ok(())
    }

    /// Runs one call between its `ToolStart` and `ToolEnd` and returns the text for the model.
    fn tool(
        &mut self,
        call: &ToolCall,
        ws: &Workspace,
        host: &mut dyn Host,
        scrub_env: &[String],
        cancel: &AtomicBool,
    ) -> String {
        let args: Result<Value, String> =
            serde_json::from_str(&call.arguments).map_err(|e| format!("Invalid arguments: {e}"));
        let summary = match &args {
            Ok(a) => ["path", "query", "command"]
                .iter()
                .find_map(|key| a[*key].as_str())
                .map(|target| format!("{} {target}", call.name)),
            Err(_) => None,
        };
        host.emit(Event::ToolStart {
            name: call.name.clone(),
            summary: summary.unwrap_or_else(|| call.name.clone()),
        });
        let arg = |key: &str| {
            args.as_ref().map_err(String::clone)?[key]
                .as_str()
                .ok_or_else(|| format!("Invalid arguments: missing string `{key}`"))
        };

        let result = (|| match call.name.as_str() {
            "read_file" => {
                let (text, whole) = tools::read(ws, arg("path")?)?;
                if let Some(path) = whole {
                    self.seen.insert(path, hash(&text));
                }
                Ok(text)
            }
            "list_dir" => tools::list_dir(ws, arg("path")?),
            "search" => tools::search(ws, arg("query")?, cancel),
            "edit_file" => {
                let edit =
                    tools::plan_edit(ws, arg("path")?, arg("old_string")?, arg("new_string")?)?;
                self.change(ws, host, edit, cancel)
            }
            "write_file" => {
                let edit = tools::plan_write(ws, arg("path")?, arg("content")?)?;
                // Else what the user wrote since would go, and with changes allowed for the session
                // nobody would see that.
                if edit.path.exists() {
                    let known = self.seen.get(&edit.path);
                    match known {
                        // Reading it would not help: it is cut.
                        _ if edit.before.len() > tools::MAX_RETURN_BYTES
                            && known != Some(&hash(&edit.before)) =>
                        {
                            return Err(TOO_LARGE.into());
                        }
                        None => return Err(NOT_READ.into()),
                        Some(seen) if *seen != hash(&edit.before) => return Err(CHANGED.into()),
                        Some(_) => {}
                    }
                }
                self.change(ws, host, edit, cancel)
            }
            "run_command" => {
                let command = arg("command")?;
                if !self.allow_commands {
                    match host.approve(&Approval::Command(command.to_string())) {
                        Decision::Allow => {}
                        Decision::AllowSession => self.allow_commands = true,
                        Decision::Deny => return Err("User denied this command.".into()),
                    }
                }
                // The user may have pressed Stop while being asked.
                if cancel.load(Ordering::Relaxed) {
                    return Err(CANCELLED.into());
                }
                tools::run_command(ws, command, tools::COMMAND_TIMEOUT, cancel, scrub_env)
            }
            name => Err(format!("Unknown tool: {name}")),
        })();

        let ok = result.is_ok();
        let output = result.unwrap_or_else(|e| e);
        host.emit(Event::ToolEnd {
            name: call.name.clone(),
            ok,
            output: output.clone(),
        });
        output
    }

    /// The only way the agent writes a file.
    fn change(
        &mut self,
        ws: &Workspace,
        host: &mut dyn Host,
        edit: Edit,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        if !self.allow_edits {
            match host.approve(&Approval::Edit(edit.clone())) {
                Decision::Allow => {}
                Decision::AllowSession => self.allow_edits = true,
                Decision::Deny => return Err("User denied this change.".into()),
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        tools::apply(ws, &edit)?;
        // A part put into text that the model has not seen does not show it the rest.
        let knew = self.seen.get(&edit.path) == Some(&hash(&edit.before));
        if knew || edit.before.is_empty() {
            self.seen.insert(edit.path.clone(), hash(&edit.after));
        }
        let path = edit.path.strip_prefix(ws.root()).unwrap_or(&edit.path);
        Ok(format!("Changed {}", path.display()))
    }
}

/// Drops the content of the oldest tool results until the history fits in `budget` bytes.
/// The system prompt and the last 4 messages are kept whole.
// shortcut: counts content only, not tool call arguments; count those too if a provider
// rejects a long chat full of large write_file calls.
#[allow(clippy::ptr_arg)] // the signature is the one the plan publishes
pub fn trim_history(history: &mut Vec<Message>, budget: usize) {
    let mut total: usize = history.iter().map(|m| m.content.len()).sum();
    let end = history.len().saturating_sub(4);
    for message in history.iter_mut().take(end).skip(1) {
        if total <= budget {
            break;
        }
        if message.role == Role::Tool && message.content.len() > DROPPED.len() {
            total -= message.content.len() - DROPPED.len();
            message.content = DROPPED.to_string();
        }
    }
}

type Hook = Box<dyn Fn() + Send + Sync>;

/// Replays prepared replies: for tests and for scripted UI checks in debug builds.
pub struct ScriptedLlm {
    replies: Mutex<VecDeque<Result<Message, LlmError>>>,
    hook: Option<Hook>,
}

impl ScriptedLlm {
    pub fn new(replies: Vec<Result<Message, LlmError>>) -> ScriptedLlm {
        ScriptedLlm {
            replies: Mutex::new(replies.into()),
            hook: None,
        }
    }

    /// The file holds a JSON array of `Message`.
    pub fn from_json_file(path: &Path) -> io::Result<ScriptedLlm> {
        let replies: Vec<Message> = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        Ok(ScriptedLlm::new(replies.into_iter().map(Ok).collect()))
    }

    /// `hook` runs as each reply is returned.
    pub fn on_reply(mut self, hook: impl Fn() + Send + Sync + 'static) -> ScriptedLlm {
        self.hook = Some(Box::new(hook));
        self
    }
}

impl Llm for ScriptedLlm {
    fn stream(
        &self,
        _req: &Request,
        on_text: &mut dyn FnMut(&str),
        _cancel: &AtomicBool,
    ) -> Result<Message, LlmError> {
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| Err(LlmError::Other("no more scripted replies".into())));
        if let Ok(message) = &reply
            && !message.content.is_empty()
        {
            on_text(&message.content);
        }
        if let Some(hook) = &self.hook {
            hook();
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct FakeHost {
        events: Vec<Event>,
        decisions: VecDeque<Decision>,
        asked: Vec<Approval>,
        /// Set while an approval is pending, like a Stop click that races the answer.
        stop_on_approve: Option<Arc<AtomicBool>>,
    }

    impl Host for FakeHost {
        fn emit(&mut self, e: Event) {
            self.events.push(e);
        }
        fn approve(&mut self, a: &Approval) -> Decision {
            self.asked.push(a.clone());
            if let Some(stop) = &self.stop_on_approve {
                stop.store(true, Ordering::Relaxed);
            }
            self.decisions.pop_front().unwrap_or(Decision::Deny)
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        ws: Workspace,
        agent: Agent,
        host: FakeHost,
    }

    impl Fixture {
        fn new(decisions: &[Decision]) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let ws = Workspace::new(dir.path()).unwrap();
            fs::write(ws.root().join("a.txt"), "hello world").unwrap();
            let agent = Agent::new("m".into(), &ws);
            let host = FakeHost {
                decisions: decisions.iter().copied().collect(),
                ..FakeHost::default()
            };
            Fixture {
                _dir: dir,
                ws,
                agent,
                host,
            }
        }

        fn run(&mut self, llm: &ScriptedLlm) {
            self.run_with(llm, Some("go".into()), &AtomicBool::new(false));
        }

        fn run_with(&mut self, llm: &ScriptedLlm, user: Option<String>, cancel: &AtomicBool) {
            self.agent
                .run(llm, &self.ws, &mut self.host, user, &[], cancel);
        }

        fn file(&self) -> String {
            fs::read_to_string(self.ws.root().join("a.txt")).unwrap()
        }

        fn results(&self) -> Vec<&str> {
            self.agent
                .history
                .iter()
                .filter(|m| m.role == Role::Tool)
                .map(|m| m.content.as_str())
                .collect()
        }

        /// What a provider demands: each call is answered, in order, right after its message.
        fn assert_history_valid(&self) {
            let history = &self.agent.history;
            let mut i = 0;
            while i < history.len() {
                assert_ne!(history[i].role, Role::Tool, "orphan tool message at {i}");
                let calls = &history[i].tool_calls;
                for (k, call) in calls.iter().enumerate() {
                    let answer = &history[i + 1 + k];
                    assert_eq!(answer.role, Role::Tool);
                    assert_eq!(answer.tool_call_id.as_deref(), Some(call.id.as_str()));
                }
                i += 1 + calls.len();
            }
        }

        fn done_count(&self) -> usize {
            self.host
                .events
                .iter()
                .filter(|e| matches!(e, Event::Done))
                .count()
        }
    }

    fn text(t: &str) -> Result<Message, LlmError> {
        Ok(Message::assistant(t))
    }

    fn calls(list: &[(&str, &str)]) -> Result<Message, LlmError> {
        let mut message = Message::assistant("");
        message.tool_calls = list
            .iter()
            .enumerate()
            .map(|(i, (name, args))| ToolCall {
                id: format!("c{i}"),
                name: name.to_string(),
                arguments: args.to_string(),
            })
            .collect();
        Ok(message)
    }

    fn call(name: &str, args: &str) -> Result<Message, LlmError> {
        calls(&[(name, args)])
    }

    fn script(replies: Vec<Result<Message, LlmError>>) -> ScriptedLlm {
        ScriptedLlm::new(replies)
    }

    const EDIT: &str = r#"{"path":"a.txt","old_string":"hello","new_string":"bye"}"#;
    const EDIT_BACK: &str = r#"{"path":"a.txt","old_string":"bye","new_string":"hi"}"#;
    const ECHO: &str = r#"{"command":"echo ran> ran.txt"}"#;

    #[test]
    fn plain_reply() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![text("hi")]));
        assert!(matches!(&f.host.events[..], [Event::Text(t), Event::Done] if t == "hi"));
        assert_eq!(f.agent.history.len(), 3);
        assert_eq!(f.agent.history[1], Message::user("go"));
    }

    #[test]
    fn system_prompt_names_the_folder() {
        let f = Fixture::new(&[]);
        let system = &f.agent.history[0];
        let folder = f.ws.root().file_name().unwrap().to_str().unwrap();
        assert_eq!(system.role, Role::System);
        assert!(system.content.contains(folder) && system.content.contains("edit_file"));
    }

    #[test]
    fn retry_continues_without_a_new_user_message() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![Err(LlmError::Other("down".into()))]));
        f.run_with(&script(vec![text("hi")]), None, &AtomicBool::new(false));
        assert_eq!(f.agent.history.len(), 3);
    }

    #[test]
    fn read_tool_runs_without_asking() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![
            call("read_file", r#"{"path":"a.txt"}"#),
            text("ok"),
        ]));
        assert!(f.host.asked.is_empty());
        assert_eq!(f.results(), ["hello world"]);
        assert!(matches!(
            &f.host.events[..],
            [
                Event::ToolStart { summary, .. },
                Event::ToolEnd { ok: true, .. },
                Event::Text(_),
                Event::Done,
            ] if summary == "read_file a.txt"
        ));
        f.assert_history_valid();
    }

    #[test]
    fn edit_asks_and_applies() {
        let mut f = Fixture::new(&[Decision::Allow]);
        f.run(&script(vec![call("edit_file", EDIT), text("ok")]));
        assert_eq!(f.host.asked.len(), 1);
        assert!(matches!(&f.host.asked[0], Approval::Edit(e) if e.after == "bye world"));
        assert_eq!(f.file(), "bye world");
    }

    #[test]
    fn write_asks_and_applies() {
        let mut f = Fixture::new(&[Decision::Allow]);
        f.run(&script(vec![
            call("read_file", READ),
            call("write_file", r#"{"path":"a.txt","content":"new"}"#),
            text("ok"),
        ]));
        assert_eq!(f.host.asked.len(), 1);
        assert_eq!(f.file(), "new");
    }

    const READ: &str = r#"{"path":"a.txt"}"#;
    const WRITE: &str = r#"{"path":"a.txt","content":"whole"}"#;
    const READ_AGAIN: &str = "File changed since you read it. Read it again.";
    const READ_FIRST: &str = "Read the file before replacing it.";

    #[test]
    fn a_file_that_changed_since_it_was_read_is_not_replaced() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        // A change of another file allows them all for the session.
        let other = r#"{"path":"new.txt","content":"x"}"#;
        f.run(&script(vec![
            calls(&[("read_file", READ), ("write_file", other)]),
            text("ok"),
        ]));
        fs::write(f.ws.root().join("a.txt"), "hello world, and mine").unwrap();
        f.run(&script(vec![call("write_file", WRITE), text("ok")]));
        assert_eq!(f.file(), "hello world, and mine");
        assert_eq!(f.results()[2], READ_AGAIN);
        assert_eq!(f.host.asked.len(), 1);
        // Reading it again is all it takes. On Windows another case is the same file.
        let read = if cfg!(windows) {
            r#"{"path":"A.TXT"}"#
        } else {
            READ
        };
        f.run(&script(vec![
            calls(&[("read_file", read), ("write_file", WRITE)]),
            text("ok"),
        ]));
        assert_eq!(f.file(), "whole");
    }

    #[test]
    fn a_file_that_was_not_read_is_not_replaced() {
        let mut f = Fixture::new(&[Decision::Allow]);
        let new = r#"{"path":"sub/new.txt","content":"x"}"#;
        f.run(&script(vec![
            calls(&[("write_file", WRITE), ("write_file", new)]),
            text("ok"),
        ]));
        assert_eq!(f.file(), "hello world");
        assert_eq!(f.results()[0], READ_FIRST);
        // A new file needs no reading, and only that was asked about.
        assert_eq!(f.host.asked.len(), 1);
        assert!(f.ws.root().join("sub/new.txt").exists());
        // What another conversation read does not count.
        f.run(&script(vec![call("read_file", READ), text("ok")]));
        f.agent.reset();
        f.run(&script(vec![call("write_file", WRITE), text("ok")]));
        assert_eq!(f.results(), [READ_FIRST]);
        assert_eq!(f.host.asked.len(), 1);
    }

    #[test]
    fn its_own_writes_need_no_reading() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        let edit = r#"{"path":"a.txt","old_string":"whole","new_string":"edited"}"#;
        f.run(&script(vec![
            calls(&[
                ("read_file", READ),
                ("write_file", WRITE),
                ("write_file", r#"{"path":"a.txt","content":"the whole"}"#),
                ("edit_file", edit),
                ("write_file", WRITE),
            ]),
            text("ok"),
        ]));
        assert_eq!(f.results()[1..], ["Changed a.txt"; 4]);
        assert_eq!(f.file(), "whole");
    }

    #[test]
    fn an_edit_does_not_stand_for_reading_the_rest() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        f.run(&script(vec![call("read_file", READ), text("ok")]));
        fs::write(f.ws.root().join("a.txt"), "hello world, and mine").unwrap();
        f.run(&script(vec![
            calls(&[("edit_file", EDIT), ("write_file", WRITE)]),
            text("ok"),
        ]));
        assert_eq!(f.file(), "bye world, and mine");
        assert_eq!(f.results()[2], READ_AGAIN);
    }

    #[test]
    fn a_file_read_in_part_is_not_replaced() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        let long = "line\n".repeat(30_000);
        fs::write(f.ws.root().join("a.txt"), &long).unwrap();
        f.run(&script(vec![
            calls(&[("read_file", READ), ("write_file", WRITE)]),
            text("ok"),
        ]));
        assert!(f.results()[0].contains("[file cut: "));
        assert_eq!(f.results()[1], "Too large to replace whole; use edit_file.");
        assert!(f.file() == long && f.host.asked.is_empty());
    }

    #[test]
    fn edit_denied_leaves_file() {
        let mut f = Fixture::new(&[Decision::Deny]);
        f.run(&script(vec![call("edit_file", EDIT), text("ok")]));
        assert_eq!(f.file(), "hello world");
        assert_eq!(f.results(), ["User denied this change."]);
    }

    #[test]
    fn allow_session_asks_once() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        f.run(&script(vec![
            call("edit_file", EDIT),
            call("edit_file", EDIT_BACK),
            text("ok"),
        ]));
        assert_eq!(f.host.asked.len(), 1);
        assert_eq!(f.file(), "hi world");

        // Allowing edits does not allow commands.
        f.run(&script(vec![call("run_command", ECHO), text("ok")]));
        assert_eq!(f.host.asked.len(), 2);
        assert!(!f.ws.root().join("ran.txt").exists());

        f.agent.reset();
        assert_eq!(f.agent.history.len(), 1);
        f.run(&script(vec![
            call("read_file", READ),
            call("write_file", r#"{"path":"a.txt","content":"x"}"#),
            text("ok"),
        ]));
        assert_eq!(f.host.asked.len(), 3);
        assert_eq!(f.file(), "hi world");
    }

    #[test]
    fn command_asks() {
        let mut f = Fixture::new(&[Decision::Deny]);
        f.run(&script(vec![call("run_command", ECHO), text("ok")]));
        assert!(matches!(&f.host.asked[..], [Approval::Command(c)] if c == "echo ran> ran.txt"));
        assert!(!f.ws.root().join("ran.txt").exists());
        assert_eq!(f.results(), ["User denied this command."]);
    }

    #[test]
    fn command_allow_session_runs_and_asks_once() {
        let mut f = Fixture::new(&[Decision::AllowSession]);
        f.run(&script(vec![
            call("run_command", ECHO),
            call("run_command", r#"{"command":"echo two"}"#),
            text("ok"),
        ]));
        assert_eq!(f.host.asked.len(), 1);
        assert!(f.ws.root().join("ran.txt").exists());
        assert!(f.results()[1].starts_with("two"));
    }

    #[test]
    fn allowing_commands_does_not_allow_edits() {
        let mut f = Fixture::new(&[Decision::AllowSession, Decision::Deny, Decision::Deny]);
        f.run(&script(vec![
            call("run_command", ECHO),
            call("edit_file", EDIT),
            call("read_file", READ),
            call("write_file", r#"{"path":"a.txt","content":"x"}"#),
            text("ok"),
        ]));
        assert!(matches!(
            &f.host.asked[..],
            [Approval::Command(_), Approval::Edit(_), Approval::Edit(_)]
        ));
        assert_eq!(f.file(), "hello world");
    }

    #[test]
    fn commands_do_not_see_scrubbed_variables() {
        let mut f = Fixture::new(&[Decision::Allow]);
        // Set by cargo for every test process.
        let command = if cfg!(windows) {
            r#"{"command":"echo [%CARGO_MANIFEST_DIR%][%CARGO_PKG_NAME%]"}"#
        } else {
            r#"{"command":"echo [$CARGO_MANIFEST_DIR][$CARGO_PKG_NAME]"}"#
        };
        let llm = script(vec![call("run_command", command), text("ok")]);
        let scrub = ["CARGO_MANIFEST_DIR".to_string()];
        let cancel = AtomicBool::new(false);
        f.agent.run(&llm, &f.ws, &mut f.host, None, &scrub, &cancel);
        assert!(f.results()[0].contains("[openide-agent]"));
        let dir = env!("CARGO_MANIFEST_DIR");
        assert!(!f.results()[0].contains(dir), "{}", f.results()[0]);
    }

    #[test]
    fn bad_json_args_reported() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![call("read_file", r#"{"path":"#), text("ok")]));
        assert!(f.results()[0].starts_with("Invalid arguments: "));
        assert_eq!(f.agent.history.last().unwrap().content, "ok");
        // What gets sent back to the server must still be a JSON object.
        let stored = &f.agent.history[2].tool_calls[0].arguments;
        assert!(serde_json::from_str::<serde_json::Map<String, Value>>(stored).is_ok());
    }

    #[test]
    fn missing_argument_reported() {
        let mut f = Fixture::new(&[Decision::Allow]);
        f.run(&script(vec![
            call("write_file", r#"{"path":"a.txt"}"#),
            text("ok"),
        ]));
        assert_eq!(f.results(), ["Invalid arguments: missing string `content`"]);
        assert!(f.host.asked.is_empty());
        assert_eq!(f.file(), "hello world");
    }

    #[test]
    fn unknown_tool_reported() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![call("fly", "{}"), text("ok")]));
        assert_eq!(f.results(), ["Unknown tool: fly"]);
    }

    #[test]
    fn escape_refused_and_reported() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![
            call("read_file", r#"{"path":"../x"}"#),
            text("ok"),
        ]));
        assert_eq!(f.results(), [tools::read_file(&f.ws, "../x").unwrap_err()]);
    }

    #[test]
    fn error_emits_error_then_done() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![Err(LlmError::Auth("no".into()))]));
        assert!(matches!(
            &f.host.events[..],
            [Event::Error(LlmError::Auth(_)), Event::Done]
        ));
        f.assert_history_valid();
    }

    #[test]
    fn max_turns_stops() {
        let count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&count);
        let llm =
            script(vec![call("list_dir", r#"{"path":"."}"#); MAX_TURNS + 5]).on_reply(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            });
        let mut f = Fixture::new(&[]);
        f.run(&llm);
        assert_eq!(count.load(Ordering::Relaxed), MAX_TURNS);
        assert!(matches!(
            &f.host.events[f.host.events.len() - 2..],
            [Event::Text(t), Event::Done] if t == "\n[Stopped after 25 steps]"
        ));
        assert_eq!(f.done_count(), 1);
        f.assert_history_valid();
    }

    #[test]
    fn cancel_keeps_history_valid() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let llm = script(vec![
            calls(&[("edit_file", EDIT), ("run_command", ECHO)]),
            text("never"),
        ])
        .on_reply(move || flag.store(true, Ordering::Relaxed));
        let mut f = Fixture::new(&[Decision::Allow, Decision::Allow]);
        f.run_with(&llm, Some("go".into()), &cancel);
        assert!(f.host.asked.is_empty());
        assert_eq!(f.file(), "hello world");
        assert_eq!(f.results(), ["Cancelled.", "Cancelled."]);
        assert!(matches!(&f.host.events[..], [Event::Done]));
        f.assert_history_valid();
    }

    #[test]
    fn cancel_while_asking_applies_nothing() {
        for (name, args) in [("edit_file", EDIT), ("run_command", ECHO)] {
            let cancel = Arc::new(AtomicBool::new(false));
            let mut f = Fixture::new(&[Decision::AllowSession]);
            f.host.stop_on_approve = Some(Arc::clone(&cancel));
            f.run_with(&script(vec![call(name, args)]), Some("go".into()), &cancel);
            assert_eq!(f.file(), "hello world");
            assert!(!f.ws.root().join("ran.txt").exists());
            assert_eq!(f.results(), ["Cancelled."]);
            assert_eq!(f.done_count(), 1);
            f.assert_history_valid();
        }
    }

    #[test]
    fn cancelled_stream_is_not_an_error() {
        let mut f = Fixture::new(&[]);
        f.run(&script(vec![Err(LlmError::Cancelled)]));
        assert!(matches!(&f.host.events[..], [Event::Done]));
    }

    #[test]
    fn scripted_llm_loads_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.json");
        fs::write(
            &path,
            r#"[{"role":"assistant","content":"from file","tool_calls":[]}]"#,
        )
        .unwrap();
        let mut f = Fixture::new(&[]);
        f.run(&ScriptedLlm::from_json_file(&path).unwrap());
        assert_eq!(f.agent.history.last().unwrap().content, "from file");
        fs::write(&path, "nope").unwrap();
        assert!(ScriptedLlm::from_json_file(&path).is_err());
    }

    #[test]
    fn trim_drops_oldest_tool_output_first() {
        let big = "x".repeat(1000);
        let history = vec![
            Message::system("s"),
            Message::tool("1", &big),
            Message::assistant("a"),
            Message::tool("2", &big),
            Message::tool("3", &big),
            Message::assistant("b"),
        ];
        let mut trimmed = history.clone();
        trim_history(&mut trimmed, 1500);
        assert_eq!(trimmed[1].content, "[output dropped]");
        assert_eq!(trimmed[0], history[0]);
        assert_eq!(trimmed[2..], history[2..]);

        // Stops as soon as the total fits.
        let mut longer = history.clone();
        longer.extend(vec![Message::user("u"); 4]);
        trim_history(&mut longer, 2500);
        assert_eq!(longer[1].content, "[output dropped]");
        assert_eq!(longer[3].content, big);
    }
}
