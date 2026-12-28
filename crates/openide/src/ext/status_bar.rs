//! Items of extensions in the status bar. They get the room that our own leave, and each says whose it is.

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use rune::{El, Tx, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit};
use serde_json::Value;

use super::CALM;
use super::messages::one_line;
use super::services::ALLOWED;
use crate::agent_panel::visible;
use crate::app::Ide;
use crate::problems::{Severity, color};

/// Of all extensions together.
const MAX_ITEMS: usize = 50;
/// Of the id that the host has for an item, in bytes.
const MAX_ID: usize = 1000;
/// Of the arguments of a command as JSON, in bytes. The host keeps larger ones itself and sends a number.
const MAX_ARGS: usize = 10_000;
/// Characters.
const MAX_TEXT: usize = 100;
const MAX_TOOLTIP: usize = 500;
const MAX_TOOLTIP_LINES: usize = 10;
const MAX_FAILURE: usize = 300;
/// How much of a text is looked at, in bytes: icons are taken out before it is cut.
const MAX_SEEN: usize = 5000;
/// However often an extension changes its items, the window is drawn again for them only so often.
const REDRAW: Duration = Duration::from_millis(100);

/// Its texts are fit to be shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    /// The host's.
    id: String,
    pub text: String,
    /// Below the name of the extension.
    tooltip: String,
    /// For a screen reader, if the extension gives something else than the text.
    spoken: String,
    /// The extension's name.
    from: String,
    danger: Option<Severity>,
    /// This and the priority stay as they were first.
    left: bool,
    priority: f64,
    command: Option<(String, Vec<Value>)>,
}

struct Shown {
    /// Never used again, also not by the next host.
    n: u64,
    item: Item,
    /// From where to where it went across the window, and since when. Those of the last `CALM`, and the one before.
    places: Vec<([f32; 2], Instant)>,
}

#[derive(Default)]
pub struct StatusItems {
    /// Higher priority first, else as they came.
    all: Vec<Shown>,
    made: u64,
    /// The user was told of the limit. Belongs to the host.
    is_full: bool,
    changed: bool,
    drawn: Option<Instant>,
}

impl StatusItems {
    /// `None` if there is no room.
    fn put(&mut self, mut item: Item) -> Option<()> {
        if let Some(old) = self.all.iter_mut().find(|s| s.item.id == item.id) {
            (item.left, item.priority) = (old.item.left, old.item.priority);
            self.changed |= old.item != item;
            old.item = item;
            return Some(());
        }
        if self.all.len() >= MAX_ITEMS {
            return None;
        }
        let at = (self.all.iter()).position(|s| s.item.priority < item.priority);
        self.made += 1;
        let new = Shown {
            n: self.made,
            item,
            places: Vec::new(),
        };
        self.all.insert(at.unwrap_or(self.all.len()), new);
        self.changed = true;
        Some(())
    }

    fn remove(&mut self, id: &str) {
        let before = self.all.len();
        self.all.retain(|s| s.item.id != id);
        self.changed |= self.all.len() != before;
    }

    /// The host is gone.
    pub fn clear(&mut self) {
        self.all.clear();
        self.is_full = false;
    }

    /// Whether to draw the window again for them, and when to call this again.
    pub fn tick(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let due = self.drawn.map_or(now, |at| at + REDRAW);
        if !self.changed || now < due {
            return (false, self.changed.then_some(due));
        }
        self.changed = false;
        self.drawn = Some(now);
        (true, None)
    }

    fn moved(&mut self, n: u64, place: [f32; 2], now: Instant) {
        let Some(shown) = self.all.iter_mut().find(|s| s.n == n) else {
            return;
        };
        let places = &mut shown.places;
        let is_old = |at: Instant| now.saturating_duration_since(at) >= CALM;
        let old = places.iter().filter(|(_, at)| is_old(*at)).count();
        places.drain(..old.saturating_sub(1));
        places.push((place, now));
    }

    /// What a press there runs, and for whom, if it was meant for this item: extensions move items under the pointer.
    /// So it has to have been under `x` for all of `CALM`. `None` for a key.
    fn pressed(&self, n: u64, x: Option<f32>, now: Instant) -> Option<(&Item, bool)> {
        let shown = self.all.iter().find(|s| s.n == n)?;
        let places = &shown.places;
        let is_old = |at: Instant| now.saturating_duration_since(at) >= CALM;
        let first = places.iter().rposition(|(_, at)| is_old(*at));
        let is_under = |[from, to]: [f32; 2]| x.is_none_or(|x| from <= x && x < to);
        let meant = first.is_some_and(|i| places[i..].iter().all(|(place, _)| is_under(*place)));
        Some((&shown.item, meant))
    }
}

/// Without the `$(icon)` in it: we do not have those yet.
pub fn plain(text: &str) -> String {
    static ICONS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$\([A-Za-z][A-Za-z0-9-]*(~[A-Za-z]+)?\)").expect("a valid pattern")
    });
    ICONS.replace_all(text, "").into_owned()
}

/// The start of what an extension says, without icons and without what would leave it blank or full of `<U+..>`: an
/// empty pattern of Braille, and what only chooses between two looks of a sign.
fn said(text: &Value) -> String {
    let text = text.as_str().unwrap_or_default();
    let text = plain(&text[..text.floor_char_boundary(MAX_SEEN)]);
    let drop = ['\u{2800}', '\u{fe0e}', '\u{fe0f}', '\u{200d}'];
    text.replace(drop, "")
}

fn line(text: &Value) -> String {
    one_line(&said(text), MAX_TEXT)
}

fn tooltip(value: &Value) -> String {
    // Markdown, or a plain text.
    let text = said(value.get("value").unwrap_or(value));
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let lines: Vec<_> = lines.take(MAX_TOOLTIP_LINES).collect();
    visible(&(lines.join("\n").chars().take(MAX_TOOLTIP)).collect::<String>())
}

impl Ide {
    /// `MainThreadStatusBar`
    pub fn take_status_call(&mut self, method: &str, args: &[Value]) -> Result<Value, String> {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let id = arg(0).as_str().unwrap_or_default();
        match method {
            "$setEntry" if id.is_empty() || id.len() > MAX_ID => {
                return Err(format!(
                    "The id of a status bar item has 1 to {MAX_ID} bytes"
                ));
            }
            "$setEntry" => self.set_entry(id, args),
            "$disposeEntry" => self.ext.items.remove(id),
            _ => self.log_missing("MainThreadStatusBar", method),
        }
        Ok(Value::Null)
    }

    /// `$setEntry(id, statusId, extensionId, name, text, tooltip, hasTooltipProvider, command, color, backgroundColor,
    /// alignLeft, priority, accessibilityInformation)`
    fn set_entry(&mut self, id: &str, args: &[Value]) {
        let arg = |i: usize| args.get(i).unwrap_or(&Value::Null);
        let extension = arg(2).as_str().unwrap_or_default().to_lowercase();
        let known = self.ext.installed.iter().find(|e| e.id == extension);
        let from = known.map_or("unknown", |e| &e.name).to_owned();
        let texts = [line(arg(4)), line(arg(3)), "Extension".into()];
        let text = texts.into_iter().find(|text| !text.is_empty());

        let command = arg(7);
        let own = command["arguments"].as_array().cloned().unwrap_or_default();
        let size = serde_json::to_string(&own).map_or(0, |all| all.len());
        let command = command["id"].as_str().filter(|_| size <= MAX_ARGS);
        let item = Item {
            id: id.to_owned(),
            text: text.unwrap_or_default(),
            tooltip: tooltip(arg(5)),
            spoken: line(&arg(12)["label"]),
            from,
            danger: match arg(9)["id"].as_str() {
                Some("statusBarItem.errorBackground") => Some(Severity::Error),
                Some("statusBarItem.warningBackground") => Some(Severity::Warning),
                _ => None,
            },
            left: arg(10) == true,
            priority: (arg(11).as_f64().filter(|p| p.is_finite())).unwrap_or(0.0),
            command: command.map(|id| (id.to_owned(), own)),
        };
        if self.ext.items.put(item).is_none() && !self.ext.items.is_full {
            self.ext.items.is_full = true;
            let said = format!("Status bar items were left out: there are {MAX_ITEMS} already");
            self.log_host("", &said, false);
        }
    }

    /// `x`: where the pointer was across the window.
    fn press_item(&mut self, n: u64, x: Option<f32>, now: Instant) {
        let Some((item, true)) = self.ext.items.pressed(n, x, now) else {
            return;
        };
        let (Some((id, args)), from) = (item.command.clone(), item.from.clone()) else {
            return;
        };
        self.ext.pressed = Some(now);
        let then = move |s: &mut Ide, got: Result<Value, String>| {
            if let Err(why) = got {
                // The reason is the extension's words, and must not pass for ours.
                let why = one_line(&why, MAX_FAILURE);
                s.add_notice(format!("Extension {from}: {why}"));
            }
        };
        if self.knows_command(&id) {
            self.run_extension_command(&id, args, Box::new(then));
        } else if ALLOWED.contains(&id.as_str()) {
            // One of ours is answered at once, so there is no number to answer to.
            if let Some(Err(why)) = self.execute_for_extension(0, &id, &[]) {
                then(self, Err(why));
            }
        } else {
            let id = one_line(&id, MAX_TEXT);
            let said = format!("A status bar item was pressed, but there is no command {id}");
            self.log_host("", &said, false);
        }
    }

    pub fn extension_items(&self, left: bool, k: &Kit) -> Vec<El> {
        let all = self.ext.items.all.iter().filter(|s| s.item.left == left);
        all.map(|shown| view(shown, k)).collect()
    }
}

fn view(shown: &Shown, k: &Kit) -> El {
    let (n, item) = (shown.n, &shown.item);
    let from = format!("Extension: {}", item.from);
    let spoken = match item.spoken.is_empty() {
        true => &item.text,
        false => &item.spoken,
    };
    let name = format!("{from}: {spoken}");
    let help = match item.tooltip.is_empty() {
        true => from,
        false => format!("{from}\n{}", item.tooltip),
    };
    let danger = item.danger.map(|severity| color(severity, k));
    let label = text(item.text.clone()).truncate().shrink();
    let el = match item.command {
        Some(_) => Button::new(name)
            .label_with(move |font, color| label.font(font).color(danger.unwrap_or(color)))
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Small)
            .help(help)
            .on_press(move |s: &mut Ide, tx: &mut Tx| {
                let x = tx.press_point().map(|p| p.window_x);
                s.press_item(n, x, Instant::now());
                s.run_effects(tx);
            })
            .build(k)
            // As for `status/changes`.
            .keyboard_focus_only()
            .preserve_focus_on_press(true),
        None => row()
            .px(8.0)
            .child(
                label
                    .font(k.ty.small)
                    .color(danger.unwrap_or(k.c.text_muted)),
            )
            .label(name)
            .help(help),
    };
    el.key(format!("status/ext-{n}"))
        .shrink()
        .min_w(24.0)
        .max_w(240.0)
        .on_layout_tx(move |s: &mut Ide, [x, _, w, _], tx| {
            s.ext.items.moved(n, [x, x + w], Instant::now());
            tx.live_only();
        })
}

#[cfg(test)]
mod tests {
    use rune::{Key, KeyEvent, Mods, Runtime};
    use serde_json::json;

    use super::*;
    use crate::app::{EDITOR, Overlay};
    use crate::ext::commands::tests::{Talk, extension, running};
    use crate::ext::host::{FromHost, ToHost};
    use crate::testing::{Fixture, click, live_window};

    const SERVICE: &str = "MainThreadStatusBar";

    fn host(ide: &mut Ide) -> Talk {
        let commands = &[("first.go", "Go")];
        running(
            ide,
            vec![extension("me.first", "First", commands, json!({}))],
        )
    }

    /// What `$setEntry` gets, on the right.
    fn entry(id: &str, text: &str, priority: Value) -> Value {
        json!([
            id,
            "me.first",
            "Me.First",
            "First (Extension)",
            text,
            null,
            false,
            null,
            null,
            null,
            false,
            priority,
            null
        ])
    }

    fn with(mut entry: Value, i: usize, value: Value) -> Value {
        entry[i] = value;
        entry
    }

    fn set(host: &Talk, ide: &mut Ide, entry: Value) -> Result<Value, String> {
        host.call(ide, SERVICE, "$setEntry", entry);
        host.answers().remove(0).1
    }

    fn texts(ide: &Ide) -> Vec<&str> {
        let all = ide.ext.items.all.iter();
        all.map(|s| &*s.item.text).collect()
    }

    fn key(ide: &Ide, i: usize) -> String {
        format!("status/ext-{}", ide.ext.items.all[i].n)
    }

    /// As if the items had been where they are for a while.
    fn calm(rt: &mut Runtime<Ide>) {
        let all = rt.state.ext.items.all.iter_mut();
        for (_, at) in all.flat_map(|s| &mut s.places) {
            *at = at.checked_sub(CALM).unwrap();
        }
    }

    /// Until the items are drawn as they are now.
    fn draw(rt: &mut Runtime<Ide>) {
        std::thread::sleep(REDRAW);
        rt.update(|_, _| ());
        rt.frame(0.3);
    }

    fn calls(host: &Talk) -> Vec<(&'static str, Value)> {
        let sent = host.fake.sent.try_iter();
        let calls = sent.filter_map(|m| match m {
            ToHost::Call { method, args, .. } => Some((method, Value::Array(args))),
            _ => None,
        });
        calls.collect()
    }

    fn log(ide: &mut Ide) -> String {
        ide.output.log(crate::output::EXTENSIONS).text()
    }

    #[test]
    fn icons_are_taken_out() {
        for (text, shown) in [
            ("$(broadcast) Go Live", " Go Live"),
            ("$(sync~spin)", ""),
            ("cost $(5)", "cost $(5)"),
            ("$(", "$("),
            ("$(git-branch)main$(x)", "main"),
        ] {
            assert_eq!(plain(text), shown);
        }
    }

    #[test]
    fn items_are_in_order() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for (id, priority) in [
            ("a", json!(1)),
            ("b", json!(100)),
            ("c", Value::Null),
            ("d", json!(1.0)),
            ("e", json!(-f64::MAX)),
            ("f", json!(f64::MAX)),
        ] {
            set(&host, &mut f.ide, entry(id, id, priority)).unwrap();
        }
        assert_eq!(texts(&f.ide), ["f", "b", "a", "d", "c", "e"]);
        let left = with(entry("g", "g", json!(0)), 10, json!(true));
        set(&host, &mut f.ide, left).unwrap();
        let rt = live_window(f.ide);
        let x = |i| rt.find(&key(&rt.state, i)).unwrap().0;
        let g = texts(&rt.state).iter().position(|t| *t == "g").unwrap();
        let right: Vec<_> = (0..7).filter(|i| *i != g).map(x).collect();
        assert!(right.is_sorted() && x(g) < right[0]);
        let (follow, _) = rt.find("status/follow").unwrap();
        assert!(right[5] < follow);
    }

    #[test]
    fn an_update_keeps_its_place() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for id in ["a", "b", "c"] {
            set(&host, &mut f.ide, entry(id, id, json!(0))).unwrap();
        }
        let n = f.ide.ext.items.all[1].n;
        let other = with(entry("b", "B", json!(50)), 10, json!(true));
        set(&host, &mut f.ide, other).unwrap();
        assert_eq!(texts(&f.ide), ["a", "B", "c"]);
        let item = &f.ide.ext.items.all[1];
        assert!(item.n == n && !item.item.left);
        // Not so one that went and comes again.
        host.call(&mut f.ide, SERVICE, "$disposeEntry", json!(["b"]));
        host.call(&mut f.ide, SERVICE, "$disposeEntry", json!(["b"]));
        set(&host, &mut f.ide, entry("b", "b", json!(0))).unwrap();
        assert_eq!(texts(&f.ide), ["a", "c", "b"]);
        assert!(f.ide.ext.items.all[2].n > n);
    }

    #[test]
    fn items_are_bounded() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let mut long = entry("0", &"x".repeat(5000), json!(f64::NAN));
        long[5] = json!({ "value": "y\n".repeat(5000) });
        long[7] = json!({ "id": "first.go", "arguments": ["z".repeat(20_000)] });
        set(&host, &mut f.ide, long).unwrap();
        for i in 1..=60 {
            set(&host, &mut f.ide, entry(&i.to_string(), "a", json!(0))).unwrap();
        }
        assert_eq!(texts(&f.ide).len(), MAX_ITEMS);
        let first = &f.ide.ext.items.all[0].item;
        assert_eq!((first.text.len(), first.priority), (MAX_TEXT, 0.0));
        assert_eq!(first.tooltip.lines().count(), MAX_TOOLTIP_LINES);
        assert!(first.command.is_none());
        assert_eq!(log(&mut f.ide).matches("were left out").count(), 1);
        // Those that are there can still change.
        set(&host, &mut f.ide, entry("1", "b", json!(0))).unwrap();
        assert_eq!(texts(&f.ide)[1], "b");
    }

    #[test]
    fn nothing_blank_and_nothing_hidden() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for (text, shown) in [
            ("$(sync~spin)", "First (Extension)"),
            ("\u{2800} \u{2800}", "First (Extension)"),
            ("", "First (Extension)"),
            ("a\u{202e}\n b", "a<U+202E> b"),
            ("\u{26a1}\u{fe0f} fast", "\u{26a1} fast"),
        ] {
            set(&host, &mut f.ide, entry("a", text, json!(0))).unwrap();
            assert_eq!(texts(&f.ide), [shown]);
        }
        let none = with(entry("a", "\u{2800}", json!(0)), 3, json!("\u{2800}"));
        set(&host, &mut f.ide, none).unwrap();
        assert_eq!(texts(&f.ide), ["Extension"]);
    }

    #[test]
    fn few_arguments_do_no_harm() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        for args in [
            json!([]),
            json!([1]),
            json!([""]),
            json!(["x".repeat(1001)]),
        ] {
            assert!(set(&host, &mut f.ide, args).is_err());
        }
        host.call(&mut f.ide, SERVICE, "$disposeEntry", json!([]));
        assert!(texts(&f.ide).is_empty());
        set(&host, &mut f.ide, json!(["a"])).unwrap();
        assert_eq!(texts(&f.ide), ["Extension"]);
        host.call(&mut f.ide, SERVICE, "$other", json!([]));
        assert!(log(&mut f.ide).contains("Not implemented in OpenIDE: MainThreadStatusBar.$other"));
    }

    #[test]
    fn a_press_runs_the_command_with_its_arguments() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let host = host(&mut f.ide);
        let command = json!({ "id": "first.go", "arguments": [1, "b"], "title": "Buy" });
        let item = with(entry("a", "Go Live", json!(0)), 7, command);
        set(&host, &mut f.ide, item).unwrap();
        let mut rt = live_window(f.ide);
        let at = key(&rt.state, 0);
        // Nobody can have seen it yet.
        click(&mut rt, &at);
        assert!(calls(&host).is_empty() && rt.state.ext.pressed.is_none());
        calm(&mut rt);
        click(&mut rt, &at);
        assert!(rt.state.ext.pressed.is_some());
        let event = ("$activateByEvent", json!(["onCommand:first.go", 0]));
        assert_eq!(calls(&host), [event]);
        for (id, result) in [(1, Ok(Value::Null)), (2, Err("no\u{202e}".into()))] {
            host.fake.say.send(FromHost::Reply { id, result }).unwrap();
            rt.state.pump_ext();
            if id == 1 {
                let run = ("$executeContributedCommand", json!(["first.go", 1, "b"]));
                assert_eq!(calls(&host), [run]);
            }
        }
        assert_eq!(
            rt.state.notice.as_deref(),
            Some("Extension First: no<U+202E>")
        );
        // The keyboard stays in the editor.
        let event = KeyEvent {
            key: Key::Text("x".into()),
            mods: Mods::NONE,
        };
        rt.key(event);
        rt.frame(0.1);
        let within = std::cell::Cell::new(false);
        rt.update(|_, tx| within.set(tx.focus_within(EDITOR)));
        assert!(within.get() && rt.state.docs[0].text.text.contains('x'));
    }

    #[test]
    fn a_press_cannot_reach_other_commands() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let settings = "workbench.action.openSettings";
        for (id, runs) in [
            ("openide.agent.allow", false),
            ("workbench.action.closeWindow", false),
            ("workbench.action.showCommands", false),
            ("no.such", false),
            (settings, true),
        ] {
            let item = with(entry(id, "a", json!(0)), 7, json!({ "id": id }));
            set(&host, &mut f.ide, item).unwrap();
            let last = f.ide.ext.items.all.last_mut().unwrap();
            last.places = vec![([0.0, 9.0], Instant::now())];
            let n = last.n;
            f.ide.press_item(n, Some(1.0), Instant::now() + CALM);
            assert!(calls(&host).is_empty(), "{id}");
            assert_eq!(f.ide.effects.is_empty(), !runs, "{id}");
            assert_eq!(matches!(f.ide.overlay, Overlay::Settings), runs, "{id}");
            assert_eq!(log(&mut f.ide).contains(id), !runs);
        }
    }

    #[test]
    fn a_click_does_not_hit_what_moved_under_it() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let command = json!({ "id": "first.go" });
        for (id, text) in [("a", "one item"), ("b", "another item"), ("c", "clock 1")] {
            let item = with(entry(id, text, json!(0)), 7, command.clone());
            set(&host, &mut f.ide, item).unwrap();
        }
        let mut rt = live_window(f.ide);
        calm(&mut rt);
        let (a, b) = (key(&rt.state, 0), key(&rt.state, 1));
        // `a` moves to the right by the width of `c`, to where `b` was, and that away.
        host.call(&mut rt.state, SERVICE, "$disposeEntry", json!(["b"]));
        draw(&mut rt);
        assert!(rt.find(&b).is_none());
        host.answers();
        click(&mut rt, &a);
        assert!(calls(&host).is_empty() && rt.state.ext.pressed.is_none());
        calm(&mut rt);
        click(&mut rt, &a);
        assert_eq!(calls(&host).len(), 1);
        // One beside it that changes all the time does not keep it from being pressed.
        for text in ["clock 10", "clock 1", "clock 10"] {
            let item = with(entry("c", text, json!(0)), 7, command.clone());
            set(&host, &mut rt.state, item).unwrap();
            draw(&mut rt);
        }
        assert!(rt.state.ext.items.all[0].places.len() > 2);
        click(&mut rt, &a);
        assert_eq!(calls(&host).len(), 1);
    }

    #[test]
    fn a_flood_is_drawn_seldom() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let mut now = Instant::now();
        let mut drawn = 0;
        f.ide.tick_ext(now);
        for i in 0..1000 {
            let args = entry("a", &i.to_string(), json!(0));
            let Value::Array(args) = args else { panic!() };
            let call = FromHost::Call {
                req: i,
                service: SERVICE,
                method: "$setEntry".into(),
                args,
            };
            host.fake.say.send(call).unwrap();
            drawn += usize::from(f.ide.pump_ext());
            now += Duration::from_millis(1);
            drawn += usize::from(f.ide.tick_ext(now).0);
            host.answers();
        }
        assert_eq!(drawn, 10);
        assert_eq!(texts(&f.ide), ["999"]);
        // The last change shows too, and one that is none costs nothing.
        let next = f.ide.tick_ext(now).1.unwrap();
        assert!(f.ide.tick_ext(next).0);
        set(&host, &mut f.ide, entry("a", "999", json!(0))).unwrap();
        assert_eq!(f.ide.tick_ext(next + REDRAW), (false, None));
    }

    #[test]
    fn our_items_keep_their_room() {
        let mut f = Fixture::new(&["a.txt"]);
        f.open("a.txt");
        let host = host(&mut f.ide);
        for size in [(1200.0, 760.0), (700.0, 500.0)] {
            host.call(&mut f.ide, SERVICE, "$disposeEntry", json!(["0"]));
            let env = rune::Env::new(true, 1.0);
            let mut rt = Runtime::new(f.ide, crate::app::view, size, env);
            rt.frame(0.3);
            let ours = |rt: &Runtime<Ide>| {
                let keys = ["problems", "place", "language", "follow", "model"];
                let all = rt.elements();
                keys.map(|key| {
                    let key = Some(format!("status/{key}"));
                    all.iter().find(|e| e.key == key).unwrap().rect
                })
            };
            let before = ours(&rt);
            for i in 0..50 {
                let item = entry(&i.to_string(), &"wide ".repeat(20), json!(-i));
                let item = with(item, 10, json!(i % 2 == 0));
                set(&host, &mut rt.state, item).unwrap();
            }
            draw(&mut rt);
            assert_eq!(ours(&rt), before);
            for i in 0..50 {
                host.call(
                    &mut rt.state,
                    SERVICE,
                    "$disposeEntry",
                    json!([i.to_string()]),
                );
            }
            host.answers();
            f.ide = rt.state;
        }
    }

    #[test]
    fn an_item_says_whose_it_is() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        let mut item = entry("a", "0 errors", json!(0));
        item[5] = json!({ "value": "$(x) Mine\n\nmore" });
        item[7] = json!({ "id": "first.go" });
        set(&host, &mut f.ide, item).unwrap();
        let mut item = entry("b", "$(x)", json!(0));
        item[2] = json!("open.ide");
        item[12] = json!({ "label": "spoken" });
        set(&host, &mut f.ide, item).unwrap();
        let rt = live_window(f.ide);
        let all = rt.elements();
        let of = |i| {
            let key = key(&rt.state, i);
            let el = all.iter().find(|e| e.key.as_ref() == Some(&key)).unwrap();
            (el.label.clone().unwrap(), el.help.clone().unwrap())
        };
        let first = ("Extension: First: 0 errors", "Extension: First\nMine\nmore");
        assert_eq!(of(0), (first.0.into(), first.1.into()));
        let other = ("Extension: unknown: spoken", "Extension: unknown");
        assert_eq!(of(1), (other.0.into(), other.1.into()));
    }

    #[test]
    fn items_go_with_the_host() {
        let mut f = Fixture::new(&[]);
        let host = host(&mut f.ide);
        set(&host, &mut f.ide, entry("a", "a", json!(0))).unwrap();
        let n = f.ide.ext.items.all[0].n;
        let closed = FromHost::Closed("x".into());
        host.fake.say.send(closed).unwrap();
        f.ide.pump_ext();
        assert!(texts(&f.ide).is_empty());
        let host = self::host(&mut f.ide);
        set(&host, &mut f.ide, entry("a", "a", json!(0))).unwrap();
        // A press on the old one.
        assert!(f.ide.ext.items.all[0].n > n);
        f.ide.press_item(n, None, Instant::now() + CALM);
        assert!(f.ide.ext.pressed.is_none());
    }
}
