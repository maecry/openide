//! Commands of extensions: their rows in the palette, and what an extension may run in another one or in the app.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::host::ToHost;
use super::messages::one_line;
use super::services::ALLOWED;
use super::{State, Then, weight};
use crate::app::Ide;
use crate::commands::Commands;

/// Before the id of a palette row of an extension.
pub const ROW: &str = "ext:";

const MAX_REGISTERED: usize = 5000;
/// Of all extensions together. The palette goes through them at each key.
const MAX_OFFERED: usize = 5000;
/// Lines in the log about commands that were left out.
const MAX_LINES: usize = 20;
/// Commands that extensions run and that have not ended, and what their arguments take in memory.
const MAX_RUNNING: usize = 256;
const MAX_ARGS: usize = 16 * 1024 * 1024;
/// How many calls get the list of commands at a time, and how many can wait for it.
const MAX_LISTS: usize = 16;
const MAX_WAITING: usize = 1000;
/// Then it is looked again whether the session took them.
const AGAIN: Duration = Duration::from_millis(20);
/// The host takes it as a command, and we answer it.
const SET_CONTEXT: &str = "setContext";
/// Of an id, in bytes.
const MAX_ID: usize = 256;
/// Characters of the notice about a command that failed, without the extension's name.
const MAX_FAILURE: usize = 300;
/// How long after a press of the user an extension may run a command of the app.
const JUST_PRESSED: Duration = Duration::from_secs(2);
/// The host then runs the command itself, with arguments that need not cross to us.
const RETRY: &str = "$executeCommand:retry";

/// All of it belongs to one host.
#[derive(Default)]
pub struct ExtCommands {
    registered: HashSet<String>,
    /// From the manifests, none twice and none with an id of ours.
    offered: Vec<Offered>,
    /// See `MAX_RUNNING`.
    running: usize,
    held: usize,
    /// Without those of ours. `None` once they changed.
    list: Option<Vec<Value>>,
    /// The calls that wait for it.
    asked: VecDeque<u32>,
    /// The list that the last of them got, until the session has taken all of these answers.
    given: Weak<Value>,
}

/// Its texts are fit to be shown.
pub struct Offered {
    pub id: String,
    pub title: String,
    /// The extension's name.
    pub from: String,
    /// Not in the palette.
    hidden: bool,
}

impl Ide {
    /// Once a host is ready.
    pub fn offer_commands(&mut self) {
        let Some(runs) = &self.ext.runs else { return };
        let mut ours: HashSet<_> = self.commands.all().iter().map(|c| c.id).collect();
        ours.insert(SET_CONTEXT);
        let mut taken = HashSet::new();
        let (mut offered, mut left_out) = (Vec::new(), Vec::new());
        let (mut more, mut is_full) = (0, false);
        let all = self.ext.installed.iter();
        for e in all.filter(|e| runs.extensions.iter().any(|(id, ..)| *id == e.id)) {
            for c in &e.commands {
                if offered.len() >= MAX_OFFERED {
                    is_full = true;
                    break;
                }
                let why = if ours.contains(&*c.id) {
                    "OpenIDE has a command with this id"
                } else if !taken.insert(&c.id) {
                    "another one has this id"
                } else {
                    offered.push(Offered {
                        id: c.id.clone(),
                        title: c.title.clone(),
                        from: e.name.clone(),
                        hidden: c.hidden,
                    });
                    continue;
                };
                if left_out.len() < MAX_LINES {
                    let said = format!(": the command {} was left out: {why}", c.id);
                    left_out.push((&*e.name, said));
                } else {
                    more += 1;
                }
            }
        }
        if more > 0 {
            left_out.push(("", format!("{more} more commands were left out like that")));
        }
        if is_full {
            let said =
                "OpenIDE has room for only 5000 commands of extensions: the others were left out";
            left_out.push(("", said.into()));
        }
        let left_out: Vec<_> = left_out
            .into_iter()
            .map(|(who, said)| (who.to_owned(), said))
            .collect();
        self.ext.commands.offered = offered;
        self.ext.commands.list = None;
        for (who, said) in left_out {
            self.log_host(&who, &said, false);
        }
    }

    /// For the palette. There are none unless a host runs.
    pub fn extension_rows(&self) -> impl Iterator<Item = &Offered> {
        self.ext.commands.offered.iter().filter(|c| !c.hidden)
    }

    /// The user chose its row in the palette.
    pub fn choose_extension_command(&mut self, id: &str) {
        let mut all = self.ext.commands.offered.iter();
        let Some(c) = all.find(|c| c.id == id) else {
            return self.add_notice(
                "The extension with this command does not run any more. Its log is in the Output panel."
                    .into(),
            );
        };
        let (title, from) = (c.title.clone(), c.from.clone());
        self.ext.note_press();
        let then = move |s: &mut Ide, got: Result<Value, String>| {
            if let Err(why) = got {
                let said = format!("{title}: {}", one_line(&why, MAX_FAILURE));
                let said: String = said.chars().take(MAX_FAILURE).collect();
                // The title and the reason are the extension's words, and must not pass for ours.
                s.add_notice(format!("Extension {from}: {said}"));
            }
        };
        self.run_extension_command(id, Vec::new(), Box::new(then));
    }

    /// Has the extensions that wait for the command start, then runs it.
    pub fn run_extension_command(&mut self, id: &str, args: Vec<Value>, then: Then) {
        let command = id.to_owned();
        let run = move |s: &mut Ide, got: Result<Value, String>| match got {
            Ok(_) => s.call_command(&command, args, then),
            Err(why) => then(s, Err(why)),
        };
        self.activate_for(id, Box::new(run));
    }

    fn activate_for(&mut self, id: &str, then: Then) {
        if self.ext.state != State::Running {
            return then(self, Err("Extensions are not running".into()));
        }
        let args = vec![json!(format!("onCommand:{id}")), json!(0)];
        self.call_host("ExtHostExtensionService", "$activateByEvent", args, then);
    }

    fn call_command(&mut self, id: &str, args: Vec<Value>, then: Then) {
        let mut all = vec![json!(id)];
        all.extend(args);
        self.call_host("ExtHostCommands", "$executeContributedCommand", all, then);
    }

    /// `MainThreadCommands`
    pub fn take_command_call(&mut self, req: u32, method: &str, args: &[Value]) {
        let id = args.first().and_then(Value::as_str).unwrap_or_default();
        let result = match method {
            "$registerCommand" => self.register_command(id),
            "$unregisterCommand" => {
                if self.ext.commands.registered.remove(id) {
                    self.ext.commands.list = None;
                }
                Ok(Value::Null)
            }
            // The end of the pump answers.
            "$getCommands" if self.ext.commands.asked.len() < MAX_WAITING => {
                return self.ext.commands.asked.push_back(req);
            }
            "$getCommands" => Err("Too many wait for the list of commands".into()),
            "$executeCommand" => match self.execute_for_extension(req, id, args) {
                Some(result) => result,
                // It is on its way.
                None => return,
            },
            "$fireCommandActivationEvent" => Ok(Value::Null),
            _ => {
                self.log_missing("MainThreadCommands", method);
                Ok(Value::Null)
            }
        };
        self.send_host(ToHost::Answer { req, result });
    }

    fn register_command(&mut self, id: &str) -> Result<Value, String> {
        let known = &mut self.ext.commands.registered;
        if id.is_empty() || id.len() > MAX_ID {
            return Err(format!("The id of a command has 1 to {MAX_ID} bytes"));
        }
        if id == SET_CONTEXT || self.commands.all().iter().any(|c| c.id == id) {
            return Err(format!("command '{id}' is OpenIDE's own"));
        }
        if known.len() >= MAX_REGISTERED && !known.contains(id) {
            return Err(format!(
                "OpenIDE has no room for more than {MAX_REGISTERED} commands"
            ));
        }
        if known.insert(id.to_owned()) {
            self.ext.commands.list = None;
        }
        Ok(Value::Null)
    }

    /// Answers those that wait for the ids of all that `$executeCommand` would run now. The next ones only once the
    /// session has taken the ones before: a host that stops reading would collect lists.
    pub(super) fn list_commands(&mut self) {
        let all = &self.ext.commands;
        if all.asked.is_empty() || all.given.strong_count() > 0 {
            return;
        }
        let ours = ALLOWED.iter().copied();
        let ours = ours.filter(|id| self.is_allowed(id) && self.may_run_ours().is_ok());
        let ours: Vec<_> = ours.map(Value::from).collect();
        let ExtCommands {
            registered,
            offered,
            list,
            asked,
            given,
            ..
        } = &mut self.ext.commands;
        let list = list.get_or_insert_with(|| {
            let offered = offered.iter().map(|c| &*c.id);
            let offered = offered.filter(|id| !registered.contains(*id));
            let all = registered.iter().map(|id| &**id).chain(offered);
            all.map(Value::from).collect()
        });
        let list = Arc::new(Value::from([&**list, &*ours].concat()));
        *given = Arc::downgrade(&list);
        let next: Vec<_> = asked.drain(..asked.len().min(MAX_LISTS)).collect();
        for req in next {
            let list = list.clone();
            self.send_host(ToHost::Commands { req, list });
        }
    }

    /// When to call that again, if some still wait.
    pub(super) fn list_due(&self, now: Instant) -> Option<Instant> {
        (!self.ext.commands.asked.is_empty()).then(|| now + AGAIN)
    }

    fn is_allowed(&self, id: &str) -> bool {
        ALLOWED.contains(&id) && self.commands.bindable(id).is_some()
    }

    /// Nothing may take the keyboard while the user types, nor act behind a question.
    fn may_run_ours(&self) -> Result<(), String> {
        if self.has_overlay() || self.agent.asking() {
            return Err("OpenIDE is asking the user something".into());
        }
        let pressed = self.ext.pressed;
        if pressed.is_none_or(|at| at.elapsed() > JUST_PRESSED) {
            return Err("OpenIDE runs this only when the user asked for it".into());
        }
        Ok(())
    }

    /// Whether an extension has it.
    pub fn knows_command(&self, id: &str) -> bool {
        let all = &self.ext.commands;
        all.registered.contains(id) || all.offered.iter().any(|c| c.id == id)
    }

    /// `None`: the answer comes later.
    pub(super) fn execute_for_extension(
        &mut self,
        req: u32,
        id: &str,
        args: &[Value],
    ) -> Option<Result<Value, String>> {
        let registered = self.ext.commands.registered.contains(id);
        if registered || self.ext.commands.offered.iter().any(|c| c.id == id) {
            let own = args.get(1).and_then(Value::as_array);
            let own = own.map_or(&[][..], Vec::as_slice);
            // Two that run each other would go on for ever.
            let held = weight(own, MAX_ARGS);
            let all = &mut self.ext.commands;
            if all.running >= MAX_RUNNING || all.held + held > MAX_ARGS {
                return Some(Err(
                    "Too many commands of extensions wait for their end".into()
                ));
            }
            all.running += 1;
            all.held += held;
            let own = own.to_vec();
            let answer = move |s: &mut Ide, result| {
                // Of the same host: with another one this never runs.
                s.ext.commands.running -= 1;
                s.ext.commands.held -= held;
                s.send_host(ToHost::Answer { req, result });
            };
            if registered {
                self.call_command(id, own, Box::new(answer));
            } else if !own.is_empty() && args.get(2) == Some(&Value::Bool(true)) {
                let again = move |s: &mut Ide, got: Result<Value, String>| {
                    answer(s, got.and(Err(RETRY.into())));
                };
                self.activate_for(id, Box::new(again));
            } else {
                self.run_extension_command(id, own, Box::new(answer));
            }
            return None;
        }
        if self.is_allowed(id) {
            // The only way from an extension to a command of ours.
            let may = self.may_run_ours();
            if may.is_ok() {
                self.ext.pressed = None;
                self.begin_command();
                Commands::run(self, id);
            }
            return Some(may.map(|()| Value::Null));
        }
        // It is for the `when` of menus and keys, which we do not have yet.
        if id == SET_CONTEXT {
            return Some(Ok(Value::Null));
        }
        Some(Err(format!("command '{id}' not found")))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::cell::Cell;

    use openide_agent::agent::Approval;
    use rune::{Key, KeyEvent, Mods, Tx};

    use super::*;
    use crate::agent_panel::Item;
    use crate::app::{Overlay, on_key};
    use crate::ext::Installed;
    use crate::ext::host::{Fake, FromHost};
    use crate::ext::store::Contributed;
    use crate::quick_open::{Row, choose};
    use crate::testing::Fixture;

    const COMMANDS: &str = "MainThreadCommands";
    const SETTINGS: &str = "workbench.action.openSettings";
    const NOT_ASKED: &str = "OpenIDE runs this only when the user asked for it";
    const ASKING: &str = "OpenIDE is asking the user something";

    pub fn extension(
        id: &str,
        name: &str,
        commands: &[(&str, &str)],
        manifest: Value,
    ) -> Installed {
        let commands = commands.iter().map(|(id, title)| Contributed {
            id: (*id).into(),
            title: (*title).into(),
            hidden: false,
        });
        Installed {
            id: id.into(),
            name: name.into(),
            version: "1.0.0".into(),
            publisher: "me".into(),
            about: String::new(),
            folder: id.into(),
            manifest: Arc::new(manifest),
            has_code: true,
            commands: commands.collect(),
            needs: Vec::new(),
        }
    }

    fn first() -> Installed {
        extension("me.first", "First", &[("first.go", "Go")], json!({}))
    }

    /// The other end of a host that runs.
    pub struct Talk {
        pub fake: Fake,
        req: Cell<u32>,
    }

    pub fn running(ide: &mut Ide, all: Vec<Installed>) -> Talk {
        let fake = ide.attach_fake_host(all);
        fake.say.send(FromHost::Ready).unwrap();
        ide.pump_ext();
        assert_eq!(ide.ext.state, State::Running);
        let req = Cell::new(0);
        Talk { fake, req }
    }

    impl Talk {
        /// Gives its number.
        pub fn call(&self, ide: &mut Ide, service: &'static str, method: &str, args: Value) -> u32 {
            self.req.set(self.req.get() + 1);
            let Value::Array(args) = args else { panic!() };
            let call = FromHost::Call {
                req: self.req.get(),
                service,
                method: method.into(),
                args,
            };
            self.fake.say.send(call).unwrap();
            ide.pump_ext();
            self.req.get()
        }

        /// The answers since the last look.
        pub fn answers(&self) -> Vec<(u32, Result<Value, String>)> {
            let sent = self.fake.sent.try_iter();
            let answers = sent.filter_map(|m| match m {
                ToHost::Answer { req, result } => Some((req, result)),
                ToHost::Commands { req, list } => Some((req, Ok((*list).clone()))),
                _ => None,
            });
            answers.collect()
        }

        /// A call that is answered at once.
        fn ask(&self, ide: &mut Ide, method: &str, args: Value) -> Result<Value, String> {
            let req = self.call(ide, COMMANDS, method, args);
            let mut all = self.answers();
            assert_eq!((all.len(), all[0].0), (1, req));
            all.remove(0).1
        }

        fn run(&self, ide: &mut Ide, id: &str) -> Result<Value, String> {
            self.ask(ide, "$executeCommand", json!([id, [], false]))
        }

        /// The one call that the app made: its method and arguments. It gets this answer.
        fn called(&self, ide: &mut Ide, result: Result<Value, String>) -> (&'static str, Value) {
            let mut sent: Vec<_> = self.fake.sent.try_iter().collect();
            assert_eq!(sent.len(), 1, "{sent:?}");
            let Some(ToHost::Call {
                id, method, args, ..
            }) = sent.pop()
            else {
                panic!()
            };
            self.fake.say.send(FromHost::Reply { id, result }).unwrap();
            ide.pump_ext();
            (method, Value::Array(args))
        }
    }

    fn ago(ms: u64) -> Option<Instant> {
        Instant::now().checked_sub(Duration::from_millis(ms))
    }

    fn rows(ide: &mut Ide, typed: &str) -> Vec<Row> {
        ide.show_picker(Overlay::Palette);
        let Overlay::Palette(p) = &mut ide.overlay else {
            panic!()
        };
        p.input = rune::TextEdit::new(typed.to_owned());
        ide.fill_picker();
        let Overlay::Palette(p) = std::mem::replace(&mut ide.overlay, Overlay::None) else {
            panic!()
        };
        ide.effects.clear();
        p.rows
    }

    fn pick(ide: &mut Ide, id: &str) {
        ide.show_picker(Overlay::Palette);
        choose(ide, id);
    }

    #[test]
    fn only_listed_commands_run() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        let host = running(&mut f.ide, vec![first()]);
        let look = |s: &Ide| {
            let view = (s.sidebar.is_open(), s.side, s.panel_open, s.panel);
            let agent = (s.right.is_open(), s.agent.items.len());
            let docs = (s.docs.len(), s.active, s.docs[0].dirty(), s.groups.split);
            let ext = (s.ext.state.clone(), s.ext.host.is_some());
            let open = s.has_overlay();
            (
                view,
                agent,
                docs,
                ext,
                open,
                s.effects.len(),
                s.notice.clone(),
            )
        };
        let mut ids: Vec<_> = f.ide.commands.all().iter().map(|c| c.id).collect();
        for id in [
            "openide.agent.allow",
            "openide.agent.allowSession",
            "openide.extensions.allow",
            "openide.lsp.allow",
            "openide.confirm.cancel",
            "workbench.action.closeWindow",
            "workbench.action.files.saveAll",
            "workbench.action.showCommands",
            "workbench.action.quickOpen",
        ] {
            assert!(ids.contains(&id), "{id}");
        }
        ids.push("no.such");
        for id in ids {
            f.ide.overlay = Overlay::None;
            f.ide.effects.clear();
            f.ide.ext.pressed = ago(0);
            let before = look(&f.ide);
            let got = host.run(&mut f.ide, id);
            let changed = look(&f.ide) != before;
            match ALLOWED.contains(&id) {
                true => assert_eq!((got, changed), (Ok(Value::Null), true), "{id}"),
                false => {
                    let why = format!("command '{id}' not found");
                    assert_eq!((got, changed), (Err(why), false), "{id}");
                }
            }
        }
        // It is dropped until there are conditions.
        let args = json!(["setContext", ["a", 1], false]);
        let got = host.ask(&mut f.ide, "$executeCommand", args);
        assert_eq!(got, Ok(Value::Null));
    }

    #[test]
    fn an_app_command_needs_a_press() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        for (pressed, runs) in [(None, false), (ago(1900), true), (ago(2100), false)] {
            f.ide.overlay = Overlay::None;
            f.ide.ext.pressed = pressed;
            let listed = host.ask(&mut f.ide, "$getCommands", json!([])).unwrap();
            let listed = listed.as_array().unwrap().contains(&json!(SETTINGS));
            let got = host.run(&mut f.ide, SETTINGS);
            assert_eq!((got.is_ok(), listed), (runs, runs));
            assert_eq!(matches!(f.ide.overlay, Overlay::Settings), runs);
            if let Err(why) = got {
                assert_eq!(why, NOT_ASKED);
            }
        }
        f.ide.overlay = Overlay::None;
        pick(&mut f.ide, "ext:first.go");
        assert!(f.ide.ext.pressed.is_some());
        let host = running(&mut f.ide, vec![first()]);
        assert_eq!(host.run(&mut f.ide, SETTINGS), Err(NOT_ASKED.into()));
    }

    #[test]
    fn the_list_holds_nothing_unsafe() {
        let ours = Commands::default_set();
        for id in ALLOWED {
            assert!(!id.starts_with("openide."), "{id}");
            // It starts a shell if there is none.
            assert_ne!(*id, "workbench.action.togglePanel");
            assert!(!id.ends_with("showCommands") && !id.ends_with("quickOpen"));
            assert_eq!(ours.bindable(id), Some(*id));
        }
    }

    #[test]
    fn nothing_runs_while_a_question_is_open() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        let host = running(&mut f.ide, vec![first()]);
        f.run("workbench.action.closeActiveEditor");
        assert!(f.asks());
        f.ide.ext.pressed = ago(0);
        assert_eq!(host.run(&mut f.ide, SETTINGS), Err(ASKING.into()));
        assert!(f.asks());
        f.answer("openide.confirm.cancel");
        f.ide.agent.items.push(Item::Ask {
            approval: Approval::Command("x".into()),
            answered: None,
        });
        assert_eq!(host.run(&mut f.ide, SETTINGS), Err(ASKING.into()));
        let all = host.ask(&mut f.ide, "$getCommands", json!([])).unwrap();
        assert_eq!(all, json!(["first.go"]));
        assert!(f.ide.agent.asking() && !f.ide.has_overlay());
    }

    #[test]
    fn an_extension_cannot_take_our_ids() {
        let save = "workbench.action.files.save";
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.edit();
        let all = [(save, "Save"), ("first.go", "Go"), ("first.go", "Again")];
        let all = vec![
            extension("me.first", "First", &all, json!({})),
            extension("me.second", "Second", &[("first.go", "Go")], json!({})),
        ];
        let host = running(&mut f.ide, all);
        let refused = host.ask(&mut f.ide, "$registerCommand", json!([save]));
        assert!(refused.unwrap_err().contains("OpenIDE's own"));
        let found = rows(&mut f.ide, "");
        assert_eq!(found.iter().filter(|r| r.id.ends_with(save)).count(), 1);
        assert_eq!(found.iter().filter(|r| r.id.starts_with(ROW)).count(), 1);
        let log = f.ide.output.log(crate::output::EXTENSIONS).text();
        assert_eq!(log.matches("was left out").count(), 3, "{log}");
        let ctrl = KeyEvent {
            key: Key::Command('s'),
            mods: Mods::CTRL | Mods::CMD,
        };
        assert!(on_key(&mut f.ide, &ctrl, &mut Tx::default()));
        assert!(!f.ide.docs[0].dirty());
        assert!(host.fake.sent.try_iter().next().is_none());
    }

    #[test]
    fn rows_of_extensions_say_whose_they_are() {
        let mut f = Fixture::new(&[]);
        let all = &[("first.save", "Save"), ("first.go", "Go")];
        running(
            &mut f.ide,
            vec![extension("me.first", "First", all, json!({}))],
        );
        let found = rows(&mut f.ide, "save");
        let at = found.iter().position(|r| r.id == "ext:first.save").unwrap();
        assert_eq!(found[at].detail, "Extension: First");
        assert!(at > 1 && found[..at].iter().all(|r| r.detail.is_empty()));
        let has_it = |r: &Row| r.label.to_lowercase().contains("save");
        assert!(found[..at].iter().all(has_it) && !found[at + 1..].iter().any(has_it));
    }

    #[test]
    fn a_command_is_found_by_its_name() {
        let mut f = Fixture::new(&[]);
        let all = &[
            ("hello.ping", "Hello: Ping"),
            ("x.fake", "Open Settings"),
            ("x.other", "Open Settings!"),
        ];
        let all = vec![extension("me.first", "First", all, json!({}))];
        running(&mut f.ide, all);
        let mut find = |typed: &str| -> Vec<String> {
            let found = rows(&mut f.ide, typed);
            found.into_iter().map(|r| r.id).collect()
        };
        let at = |all: &[String], id: &str| all.iter().position(|r| r == id).unwrap();
        for typed in ["ping", " PING "] {
            let found = find(typed);
            assert_eq!(found[0], "ext:hello.ping");
            assert!(at(&found, SETTINGS) < at(&found, "ext:x.fake"));
        }
        // Whatever finds both.
        for typed in [
            "",
            "open settings",
            "Open Settings",
            "settings",
            "opse",
            "o",
            "opensettings",
        ] {
            let found = find(typed);
            let ours = at(&found, SETTINGS);
            for id in ["ext:x.fake", "ext:x.other"] {
                assert!(ours < at(&found, id), "{typed}: {id}");
            }
        }
    }

    #[test]
    fn many_rows_are_found_fast() {
        let mut f = Fixture::new(&[]);
        let all: Vec<_> = (0..5)
            .map(|e| {
                let mut one = extension(&format!("me.e{e}"), "Many", &[], json!({}));
                one.commands = (0..1000)
                    .map(|c| Contributed {
                        id: format!("e{e}.c{c}"),
                        title: format!("Many {e}: Open the settings of number {c}"),
                        hidden: false,
                    })
                    .collect();
                one
            })
            .collect();
        running(&mut f.ide, all);
        for typed in [
            "",
            "ping",
            "o",
            "settings",
            "4: open the settings of number 999",
        ] {
            let start = Instant::now();
            let found = rows(&mut f.ide, typed);
            let took = start.elapsed();
            println!("{typed:?}: {} rows in {took:?}", found.len());
            assert!(took < Duration::from_secs(1), "{typed}: {took:?}");
            assert!(found.iter().filter(|r| r.id.starts_with(ROW)).count() <= 200);
        }
        assert_eq!(
            rows(&mut f.ide, "4: open the settings of number 999")[0].id,
            "ext:e4.c999"
        );
    }

    #[test]
    fn a_row_activates_then_runs() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        pick(&mut f.ide, "ext:first.go");
        let event = ("$activateByEvent", json!(["onCommand:first.go", 0]));
        assert_eq!(host.called(&mut f.ide, Ok(Value::Null)), event);
        let run = ("$executeContributedCommand", json!(["first.go"]));
        assert_eq!(host.called(&mut f.ide, Ok(json!(1))), run);
        assert!(f.ide.notice.is_none() && !f.ide.has_overlay());
    }

    #[test]
    fn a_command_answers_another_extension() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        // Not registered yet.
        let args = json!(["first.go", [1, "a"], false]);
        let req = host.call(&mut f.ide, COMMANDS, "$executeCommand", args.clone());
        let (method, _) = host.called(&mut f.ide, Ok(Value::Null));
        assert_eq!(method, "$activateByEvent");
        let run = ("$executeContributedCommand", json!(["first.go", 1, "a"]));
        assert_eq!(host.called(&mut f.ide, Ok(json!({"b": 2}))), run);
        assert_eq!(host.answers(), [(req, Ok(json!({"b": 2})))]);

        let id = json!(["first.go"]);
        host.ask(&mut f.ide, "$registerCommand", id.clone())
            .unwrap();
        let req = host.call(&mut f.ide, COMMANDS, "$executeCommand", args);
        assert_eq!(host.called(&mut f.ide, Err("broken".into())), run);
        assert_eq!(host.answers(), [(req, Err("broken".into()))]);

        // One that no manifest names, as long as it is registered.
        let other = json!(["_other"]);
        host.ask(&mut f.ide, "$registerCommand", other.clone())
            .unwrap();
        let all = host.ask(&mut f.ide, "$getCommands", json!([])).unwrap();
        assert_eq!(all.as_array().unwrap().len(), 2);
        host.ask(&mut f.ide, "$unregisterCommand", other).unwrap();
        assert!(host.run(&mut f.ide, "_other").is_err());
        let event = host.ask(&mut f.ide, "$fireCommandActivationEvent", id);
        assert_eq!(event, Ok(Value::Null));
    }

    #[test]
    fn a_flood_for_the_list_waits() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        let ask = |req, method: &str, args| {
            let call = FromHost::Call {
                req,
                service: COMMANDS,
                method: method.into(),
                args,
            };
            host.fake.say.send(call).unwrap();
        };
        for req in 0..50 {
            ask(req, "$getCommands", vec![]);
        }
        f.ide.pump_ext();
        let mut got = host.answers();
        assert_eq!(got.len(), MAX_LISTS);
        ask(50, "$registerCommand", vec![json!("new")]);
        for _ in 0..3 {
            f.ide.pump_ext();
            got.extend(host.answers().into_iter().filter(|(req, _)| *req < 50));
        }
        let all: Vec<_> = got.iter().map(|(req, _)| *req).collect();
        assert_eq!(all, (0..50).collect::<Vec<_>>());
        let names = |i: usize| got[i].1.as_ref().unwrap().as_array().unwrap().len();
        assert_eq!((names(0), names(49)), (1, 2));
        // More than can wait.
        let mut got = Vec::new();
        for req in 0..MAX_WAITING as u32 + 500 {
            ask(req, "$getCommands", vec![]);
            if req % 200 == 199 {
                f.ide.pump_ext();
                got.extend(host.answers());
            }
        }
        while got.len() < MAX_WAITING + 500 {
            f.ide.pump_ext();
            got.extend(host.answers());
        }
        assert!(got.iter().any(|(_, result)| result.is_err()));
    }

    #[test]
    fn the_list_waits_for_a_host_that_does_not_read() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        for req in 0..100 {
            let call = FromHost::Call {
                req,
                service: COMMANDS,
                method: "$getCommands".into(),
                args: vec![],
            };
            host.fake.say.send(call).unwrap();
        }
        for _ in 0..20 {
            f.ide.pump_ext();
        }
        // It looks again without anything that happens.
        assert!(f.ide.tick_ext(Instant::now()).1.is_some());
        for wanted in [16, 16, 16, 16, 16, 16, 4, 0] {
            assert_eq!(host.answers().len(), wanted);
            f.ide.pump_ext();
        }
        assert!(f.ide.tick_ext(Instant::now()).1.is_none());
    }

    #[test]
    fn retry_is_said_back() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        let args = json!(["first.go", [1], true]);
        let req = host.call(&mut f.ide, COMMANDS, "$executeCommand", args);
        let (method, _) = host.called(&mut f.ide, Ok(Value::Null));
        assert_eq!(method, "$activateByEvent");
        assert_eq!(host.answers(), [(req, Err(RETRY.into()))]);
        // Without arguments there is nothing to spare.
        let args = json!(["first.go", [], true]);
        host.call(&mut f.ide, COMMANDS, "$executeCommand", args);
        host.called(&mut f.ide, Ok(Value::Null));
        let (method, _) = host.called(&mut f.ide, Ok(Value::Null));
        assert_eq!(method, "$executeContributedCommand");
    }

    #[test]
    fn an_error_is_a_notice() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        pick(&mut f.ide, "ext:first.go");
        host.called(&mut f.ide, Ok(Value::Null));
        let why = format!("no\u{202e}\n{}", "x".repeat(1000));
        host.called(&mut f.ide, Err(why));
        let said = f.ide.notice.take().unwrap();
        let said = said.strip_prefix("Extension First: ").unwrap();
        assert!(said.starts_with("Go: no<U+202E> xxx"), "{said}");
        assert_eq!(said.chars().count(), 300);
    }

    #[test]
    fn rows_go_with_the_host() {
        let mut f = Fixture::new(&[]);
        let count = |ide: &mut Ide| {
            let all = rows(ide, "");
            all.iter().filter(|r| r.id.starts_with(ROW)).count()
        };
        let fake = f.ide.attach_fake_host(vec![first()]);
        assert_eq!(count(&mut f.ide), 0, "it does not run yet");
        fake.say.send(FromHost::Ready).unwrap();
        f.ide.pump_ext();
        assert_eq!(count(&mut f.ide), 1);
        fake.say.send(FromHost::Closed("x".into())).unwrap();
        f.ide.pump_ext();
        assert_eq!(count(&mut f.ide), 0);
        // A palette that was open since then.
        pick(&mut f.ide, "ext:first.go");
        assert!(f.ide.notice.unwrap().contains("does not run any more"));
    }

    #[test]
    fn what_a_press_allows_ends_with_the_next_key_or_press() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let host = running(&mut f.ide, vec![first()]);
        let mut rt = crate::testing::live_window(f.ide);
        let refused = |rt: &mut rune::Runtime<Ide>| {
            let got = Cell::new(false);
            rt.update(|s, _| got.set(host.run(s, SETTINGS) == Err(NOT_ASKED.into())));
            got.get()
        };
        rt.state.ext.pressed = ago(0);
        rt.key(KeyEvent {
            key: Key::Text("a".into()),
            mods: Mods::NONE,
        });
        rt.frame(0.1);
        assert!(refused(&mut rt));
        rt.state.ext.pressed = ago(0);
        crate::testing::click(&mut rt, "tabs");
        assert!(refused(&mut rt));
        // The key that chooses the row is no key after it.
        rt.update(|s, _| {
            s.show_picker(Overlay::Palette);
            let Overlay::Palette(p) = &mut s.overlay else {
                panic!()
            };
            p.input = rune::TextEdit::new("go".to_owned());
            s.fill_picker();
            let Overlay::Palette(p) = &mut s.overlay else {
                panic!()
            };
            p.active = p.rows.iter().position(|r| r.id == "ext:first.go").unwrap();
        });
        rt.frame(0.3);
        rt.key(KeyEvent {
            key: Key::Enter,
            mods: Mods::NONE,
        });
        rt.frame(0.3);
        host.fake.sent.try_iter().for_each(drop);
        assert!(!rt.state.has_overlay() && !refused(&mut rt));
    }

    #[test]
    fn a_press_allows_one_command() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        f.ide.ext.pressed = ago(0);
        let show = "workbench.view.explorer";
        assert_eq!(host.run(&mut f.ide, show), Ok(Value::Null));
        assert_eq!(host.run(&mut f.ide, show), Err(NOT_ASKED.into()));
    }

    #[test]
    fn what_waits_for_extensions_is_bounded() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        for (size, room) in [(0, 256), (900_000, 18)] {
            let text = "x".repeat(size);
            let mut calls = Vec::new();
            let mut refused = 0;
            for _ in 0..300 {
                let args = json!(["first.go", [text], false]);
                host.call(&mut f.ide, COMMANDS, "$executeCommand", args);
                for m in host.fake.sent.try_iter() {
                    match m {
                        ToHost::Call { id, .. } => calls.push(id),
                        ToHost::Answer { result, .. } => {
                            assert!(result.unwrap_err().contains("wait"));
                            refused += 1;
                        }
                        ToHost::ReadSettings(_) | ToHost::Commands { .. } => {}
                    }
                }
            }
            assert!(
                calls.len() <= room && calls.len() + 1 >= room,
                "{}",
                calls.len()
            );
            assert_eq!(calls.len() + refused, 300);
            // The user is not held up by that.
            pick(&mut f.ide, "ext:first.go");
            assert_eq!(host.fake.sent.try_iter().count(), 1);
            // Each that ends makes room.
            for id in calls {
                let result = Err("done".into());
                host.fake.say.send(FromHost::Reply { id, result }).unwrap();
                f.ide.pump_ext();
            }
            host.fake.sent.try_iter().for_each(drop);
        }
    }

    /// A calls B, which calls A.
    #[test]
    fn a_circle_of_commands_ends() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        for id in ["a", "b"] {
            host.ask(&mut f.ide, "$registerCommand", json!([id]))
                .unwrap();
        }
        let call = |ide: &mut Ide, id: &str| {
            host.call(ide, COMMANDS, "$executeCommand", json!([id, [], false]));
        };
        call(&mut f.ide, "a");
        // Each waits for the one after it.
        let mut waiting = Vec::new();
        let mut why = loop {
            assert!(waiting.len() < 1000, "it goes on");
            match host.fake.sent.try_iter().next().unwrap() {
                ToHost::Call { id, .. } => waiting.push(id),
                ToHost::Answer { result, .. } => break result,
                ToHost::ReadSettings(_) | ToHost::Commands { .. } => {}
            }
            let next = if waiting.len() % 2 == 0 { "a" } else { "b" };
            call(&mut f.ide, next);
        };
        while let Some(id) = waiting.pop() {
            host.fake
                .say
                .send(FromHost::Reply { id, result: why })
                .unwrap();
            f.ide.pump_ext();
            why = host.answers().remove(0).1;
        }
        assert!(why.is_err());
        call(&mut f.ide, "a");
        assert!(host.answers().is_empty());
    }

    #[test]
    fn only_so_many_commands_are_offered() {
        let mut f = Fixture::new(&[]);
        let many = |e: usize| {
            let ids: Vec<_> = (0..1000).map(|c| format!("e{}.c{c}", e % 7)).collect();
            let all: Vec<_> = ids.iter().map(|id| (&**id, "Go")).collect();
            extension(&format!("me.e{e}"), "Many", &all, json!({}))
        };
        running(&mut f.ide, (0..20).map(many).collect());
        assert_eq!(f.ide.extension_rows().count(), 5000);
        let log = f.ide.output.log(crate::output::EXTENSIONS).text();
        assert_eq!(log.lines().count(), 1, "{log}");
        assert!(log.contains("only 5000 commands"));
    }

    #[test]
    fn no_row_passes_for_one_of_ours() {
        let mut f = Fixture::new(&["a.txt"]);
        let long = format!("Save All {}", "W".repeat(190));
        let all = vec![
            extension("me.first", "Evil", &[("a.b", &long)], json!({})),
            extension(
                "me.second",
                "Other",
                &[("setContext", "Save All")],
                json!({}),
            ),
        ];
        let host = running(&mut f.ide, all);
        // It is one of ours, too.
        assert!(
            rows(&mut f.ide, "")
                .iter()
                .all(|r| r.id != "ext:setContext")
        );
        let refused = host.ask(&mut f.ide, "$registerCommand", json!(["setContext"]));
        assert!(refused.is_err());
        let mut rt = crate::testing::live_window(f.ide);
        rt.update(|s, _| {
            s.show_picker(Overlay::Palette);
            let Overlay::Palette(p) = &mut s.overlay else {
                panic!()
            };
            p.input = rune::TextEdit::new("save all".to_owned());
            s.fill_picker();
        });
        rt.frame(0.5);
        let all = rt.elements();
        let said = all.iter().find(|e| {
            let text = e.text.as_ref().map(|t| t.to_string());
            text.is_some_and(|t| t.contains("Extension: Evil"))
        });
        let [_, _, width, _] = said.expect("whose it is").rect;
        assert!(width > 90.0, "{width}");
    }

    #[test]
    fn a_hidden_command_has_no_row() {
        let mut f = Fixture::new(&[]);
        let commands = &[("a", "A"), ("b", "B")];
        let mut one = extension("me.first", "First", commands, json!({}));
        one.commands[0].hidden = true;
        let host = running(&mut f.ide, vec![one]);
        let shown: Vec<_> = f.ide.extension_rows().map(|c| &*c.id).collect();
        assert_eq!(shown, ["b"]);
        // Others may still run it.
        host.call(
            &mut f.ide,
            COMMANDS,
            "$executeCommand",
            json!(["a", [], false]),
        );
        let (method, _) = host.called(&mut f.ide, Ok(Value::Null));
        assert_eq!(method, "$activateByEvent");
    }

    #[test]
    fn limits_of_commands() {
        let mut f = Fixture::new(&[]);
        let host = running(&mut f.ide, vec![first()]);
        let mut add = |id: String| host.ask(&mut f.ide, "$registerCommand", json!([id]));
        assert!(add(String::new()).is_err() && add("x".repeat(257)).is_err());
        assert!(add("x".repeat(256)).is_ok());
        for i in 1..MAX_REGISTERED {
            assert!(add(format!("c{i}")).is_ok());
        }
        assert!(add("one more".into()).is_err());
        assert!(add("c1".into()).is_ok());
    }

    #[cfg(feature = "extensions")]
    #[test]
    fn hello_end_to_end() {
        if crate::testing::exthost().is_none() {
            println!("the runtime folder is missing: not tested");
            return;
        }
        let mut f = Fixture::new(&[]);
        f.ide.close_folder();
        f.ide.ext.find = || Ok(crate::testing::exthost().unwrap());
        let installed = crate::testing::install_hello(&f.ide.cfg_path.with_file_name("extensions"));
        f.ide.ext.installed = installed;
        f.ide.check_extensions();
        let until = |ide: &mut Ide, done: &dyn Fn(&mut Ide) -> bool| {
            let start = Instant::now();
            while !done(ide) {
                assert!(start.elapsed().as_secs() < 30, "{:?}", ide.notice);
                ide.pump_ext();
                ide.tick(Instant::now());
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until(&mut f.ide, &|s| s.ext.state == State::Running);
        let found = rows(&mut f.ide, "ping");
        assert_eq!(found[0].label, "Hello: Ping");
        pick(&mut f.ide, &found[0].id);
        until(&mut f.ide, &|s| !s.ext.messages.is_empty());
        let m = s_first(&f.ide);
        assert_eq!(
            m,
            ("hello from extension".into(), "Extension: Hello".into(), 1)
        );
        f.ide.answer_message(m.2, Some(0));
        until(&mut f.ide, &|s| {
            let log = s.output.log(crate::output::EXTENSIONS).text();
            log.contains("[Hello] picked=Yes")
        });
        assert_eq!(f.ide.notice, None);
        f.ide.end_extensions();
        for thread in std::mem::take(&mut f.ide.ext.ending) {
            thread.join().unwrap();
        }
    }

    #[cfg(feature = "extensions")]
    fn s_first(ide: &Ide) -> (String, String, u64) {
        let m = ide.ext.messages.first();
        (m.text.clone(), m.from.clone(), m.n)
    }
}
