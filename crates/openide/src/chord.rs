//! Keys as they are written, "ctrl+s", or in two steps, "ctrl+k ctrl+s", and the wait for the second.

use std::time::{Duration, Instant};

use rune::{Chord, ChordKey, ChordMod, Ime, Key, KeyEvent, KeyPlatform, PhysicalKeyCode, Tx};

use crate::agent_panel::visible;
use crate::app::Ide;

/// How long the second step may take, and how long it shows that there is no such command.
const WAIT: Duration = Duration::from_secs(5);

const NUMPAD: [PhysicalKeyCode; 10] = {
    use PhysicalKeyCode::*;
    [
        Numpad0, Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9,
    ]
};

/// One key with its modifiers.
#[derive(Clone, Copy, Debug)]
pub struct Step {
    chord: Chord,
    /// The 0 of the number pad, which Rune has no name for: "ctrl+numpad0".
    numpad0: bool,
}

impl Step {
    fn parse(text: &str) -> Option<Step> {
        let lower = text.trim_end().to_ascii_lowercase();
        let pad = lower.strip_suffix("numpad0").map(|mods| format!("{mods}0"));
        Some(Step {
            chord: Chord::parse(pad.as_deref().unwrap_or(text)).ok()?,
            numpad0: pad.is_some(),
        })
    }

    /// Whether no field would type it or move with it.
    pub fn is_free(&self) -> bool {
        let mut mods = self.chord.mods_on(KeyPlatform::current()).into_iter();
        mods.any(|m| matches!(m, ChordMod::Primary | ChordMod::Ctrl | ChordMod::Alt))
            || matches!(self.chord.key(), ChordKey::Function(_))
    }

    fn same(&self, other: &Step) -> bool {
        self.numpad0 == other.numpad0 && self.chord.same_keys(&other.chord, KeyPlatform::current())
    }

    pub fn matches(&self, ev: &KeyEvent, tx: &Tx) -> bool {
        // With AltGr, which is Ctrl+Alt to Windows, it is a character being typed.
        if ev.mods.ctrl && ev.mods.alt && matches!(&ev.key, Key::Text(t) if t != " ") {
            return false;
        }
        // Shift types no other character with the space bar, so Ctrl+Space is not Ctrl+Shift+Space.
        if self.chord.key() == ChordKey::Char(' ') {
            let mods = self.chord.mods_on(KeyPlatform::current());
            if mods.contains(&ChordMod::Shift) != ev.mods.shift {
                return false;
            }
        }
        let code = tx.physical_key();
        // Alt and digits there are the code of a character: Alt+0233. With NumLock off the same keys
        // are arrows.
        let digit = matches!(ev.key, Key::Text(_) | Key::Command(_));
        if ev.mods.alt && digit && code.is_some_and(|c| NUMPAD.contains(&c)) {
            return false;
        }
        let pad = code == Some(PhysicalKeyCode::Numpad0);
        let zero = self.chord.key() == ChordKey::Char('0');
        self.chord.matches_tx(ev, tx) && (!zero || pad == self.numpad0)
    }

    pub fn label(&self) -> String {
        let label = self.chord.label();
        match label.strip_suffix('0') {
            Some(mods) if self.numpad0 => format!("{mods}NumPad0"),
            _ => label,
        }
    }
}

/// What a command is bound to: one step or two.
#[derive(Clone, Copy, Debug)]
pub struct Keys {
    pub first: Step,
    pub second: Option<Step>,
}

impl Keys {
    /// Two steps have a space between them, but "ctrl + s" is one.
    pub fn parse(text: &str) -> Option<Keys> {
        let one = Step::parse(text).map(|first| Keys {
            first,
            second: None,
        });
        one.or_else(|| {
            text.match_indices(' ').find_map(|(at, _)| {
                Some(Keys {
                    first: Step::parse(&text[..at])?,
                    second: Some(Step::parse(&text[at..])?),
                })
            })
        })
    }

    /// Whether one of the two is in the other's way: the same keys, or the first step of the other.
    pub fn overlaps(&self, other: &Keys) -> bool {
        self.first.same(&other.first)
            && match (&self.second, &other.second) {
                (Some(a), Some(b)) => a.same(b),
                _ => true,
            }
    }

    /// The step that `ev` has to be now, given what was pressed before.
    pub fn next(&self, before: Option<&Step>) -> Option<&Step> {
        match before {
            None => Some(&self.first),
            Some(first) => self.second.as_ref().filter(|_| self.first.same(first)),
        }
    }

    /// Which never gets there: it ends the wait.
    pub fn ends_in_escape(&self) -> bool {
        let alone = Chord::new(ChordKey::Escape);
        (self.second).is_some_and(|s| s.chord.same_keys(&alone, KeyPlatform::current()))
    }

    pub fn label(&self) -> String {
        let steps = [Some(self.first), self.second].into_iter().flatten();
        steps.map(|s| s.label()).collect::<Vec<_>>().join(" ")
    }
}

/// A pressed key as a label: "Ctrl+X".
fn label_of(ev: &KeyEvent) -> String {
    let key = match &ev.key {
        Key::Text(t) if t == " " => "Space".to_owned(),
        Key::Text(t) => visible(t),
        Key::Command(c) => c.to_string(),
        Key::Function(n) => format!("F{n}"),
        // "PageUp"
        key => format!("{key:?}"),
    };
    let m = ev.mods;
    let held = [
        (m.cmd, "mod+"),
        (m.ctrl && !m.cmd, "ctrl+"),
        (m.alt, "alt+"),
        (m.shift, "shift+"),
    ];
    let held: String = held.iter().filter(|h| h.0).map(|h| h.1).collect();
    Chord::parse(&(held + &key)).map_or(key, |c| c.label())
}

/// The state between the two steps of a chord, and what the status bar says of it.
#[derive(Default)]
pub struct Chording {
    /// The step that was pressed, while the second is awaited.
    first: Option<Step>,
    /// The message, and when it goes. The wait ends with it.
    said: Option<(String, Instant)>,
    /// What had the keyboard at the first step.
    focus: Option<String>,
    /// The last key was a step. While it is held, its repeats are neither a step nor typed.
    held: bool,
}

impl Chording {
    pub fn first(&self) -> Option<Step> {
        self.first
    }

    pub fn said(&self) -> Option<&str> {
        self.said.as_ref().map(|(said, _)| said.as_str())
    }

    pub fn wait(&mut self, first: Step, tx: &Tx) {
        let said = format!(
            "({}) was pressed. Waiting for second key of chord...",
            first.label()
        );
        *self = Chording {
            first: Some(first),
            said: Some((said, Instant::now() + WAIT)),
            focus: tx.focused_path().map(str::to_owned),
            held: true,
        };
    }

    fn wrong(&mut self, key: &str) {
        let Some(first) = self.first.take() else {
            return;
        };
        let said = format!(
            "The key combination ({}, {key}) is not a command.",
            first.label()
        );
        self.said = Some((said, Instant::now() + WAIT));
    }

    pub fn end(&mut self) {
        self.first = None;
        self.said = None;
    }

    /// Ends the wait if it is over at `now`. Whether it did, and when it will be.
    pub fn due(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let until = self.said.as_ref().map(|(_, until)| *until);
        let over = until.is_some_and(|until| until <= now);
        if over {
            self.end();
        }
        (over, until.filter(|_| !over))
    }
}

impl Ide {
    /// Ends the wait for a second step if the keyboard went elsewhere, or an overlay has it. Whether
    /// it did.
    pub fn check_chord(&mut self, tx: &Tx) -> bool {
        let moved = self.chord.focus.as_deref() != tx.focused_path();
        let over = self.chord.first.is_some() && (moved || self.has_overlay());
        if over {
            self.chord.end();
        }
        over
    }

    /// What a key means to a chord before it is looked up. `None` if it means nothing to it, else
    /// whether the key is taken.
    pub fn chord_key(&mut self, ev: &KeyEvent, tx: &Tx) -> Option<bool> {
        // A modifier alone is no step.
        if matches!(ev.key, Key::Modifier { .. }) {
            return Some(false);
        }
        if tx.key_repeat() && self.chord.held {
            return Some(true);
        }
        self.chord.held = false;
        self.check_chord(tx);
        if self.chord.first.is_some() && ev.key == Key::Escape && ev.mods == rune::Mods::NONE {
            self.chord.end();
            self.chord.held = true;
            return Some(true);
        }
        None
    }

    /// The second key was pressed. `known`: it runs a command. Whether one was awaited, so that the
    /// key is taken either way.
    pub fn end_chord(&mut self, ev: &KeyEvent, known: bool) -> bool {
        let awaited = self.chord.first.is_some();
        if awaited && !known {
            self.chord.wrong(&label_of(ev));
        }
        self.chord.held = awaited;
        awaited
    }

    /// An input method's text is no step, and must not be typed either while one is awaited.
    pub fn chord_ime(&mut self, ime: &Ime) -> bool {
        let composed = matches!(ime, Ime::Commit(_) | Ime::Preedit(..));
        let take = composed && self.chord.first.is_some();
        if take && let Ime::Commit(text) = ime {
            self.chord.wrong(&visible(text));
        }
        take
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Effect, Overlay, name, on_focus, on_key, timers};
    use crate::commands::{Commands, Place};
    use crate::terminal::Terminal;
    use crate::testing::{Fixture, click, place, window};
    use rune::{Modifier, Mods, Runtime};

    const CTRL: Mods = Mods {
        ctrl: true,
        cmd: true,
        ..Mods::NONE
    };

    /// `a.txt` in the editor with the keyboard, and the keys as the app has them.
    fn editing() -> (Fixture, Runtime<Ide>) {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        let path = f.path("a.txt");
        f.ide.open_for_user(&path);
        let ide = std::mem::replace(&mut f.ide, Ide::new(path.with_file_name("no.json")));
        (f, keyed(ide))
    }

    fn keyed(ide: Ide) -> Runtime<Ide> {
        let mut rt = window(ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.poll = Some(|s: &mut Ide, _, tx| {
            let hit = timers(s, tx);
            s.run_effects(tx);
            hit
        });
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        rt
    }

    fn event(key: char, mods: Mods) -> KeyEvent {
        let key = match mods.ctrl {
            true => Key::Command(key),
            false => Key::Text(key.into()),
        };
        KeyEvent { key, mods }
    }

    fn press(rt: &mut Runtime<Ide>, key: char, mods: Mods) {
        rt.key(event(key, mods));
        rt.frame(0.1);
        // The message takes a moment to go.
        rt.frame(0.5);
    }

    fn said(rt: &Runtime<Ide>) -> Option<String> {
        let all = rt.elements();
        let chord = all
            .iter()
            .find(|e| e.key.as_deref() == Some("status/chord"));
        chord.and_then(|e| e.text.clone())
    }

    const WAITS: &str = "(Ctrl+K) was pressed. Waiting for second key of chord...";

    fn text(rt: &Runtime<Ide>) -> &str {
        &rt.state.docs[0].text.text
    }

    #[test]
    fn a_chord_runs_its_command_and_a_wrong_second_key_says_so() {
        let (f, mut rt) = editing();
        press(&mut rt, 'z', Mods::NONE);
        press(&mut rt, 'k', CTRL);
        assert_eq!(said(&rt).as_deref(), Some(WAITS));
        press(&mut rt, 's', Mods::NONE);
        assert_eq!(said(&rt), None);
        let written = std::fs::read_to_string(f.path("a.txt")).unwrap();
        assert_eq!(written, "ztext\n");
        for (key, mods, label) in [
            ('x', Mods::NONE, "X"),
            ('x', CTRL, "Ctrl+X"),
            ('x', CTRL | Mods::SHIFT, "Ctrl+Shift+X"),
            // Not the command on this key alone.
            ('b', CTRL, "Ctrl+B"),
            // With Ctrl it is another chord.
            ('u', CTRL, "Ctrl+U"),
        ] {
            press(&mut rt, 'k', CTRL);
            press(&mut rt, key, mods);
            let want = format!("The key combination (Ctrl+K, {label}) is not a command.");
            assert_eq!(said(&rt), Some(want));
        }
        assert_eq!(text(&rt), "ztext\n");
        assert!(rt.state.sidebar.is_open());
        // The message is no wait: the next key types.
        press(&mut rt, 'y', Mods::NONE);
        assert_eq!(text(&rt), "zytext\n");
        // Also with nothing that has the keyboard.
        rt.update(|_, tx| tx.blur());
        rt.frame(0.1);
        press(&mut rt, 'k', CTRL);
        assert_eq!(said(&rt).as_deref(), Some(WAITS));
        press(&mut rt, 'f', Mods::NONE);
        assert_eq!(rt.state.folder, None);
    }

    #[test]
    fn a_chord_waits_do_not_type() {
        let (_f, mut rt) = editing();
        press(&mut rt, 'k', CTRL);
        for _ in 0..3 {
            rt.repeat_key(event('k', CTRL));
        }
        assert_eq!(said(&rt).as_deref(), Some(WAITS), "a held first key");
        // Rune passes these on only if the window asks for them.
        let shift = KeyEvent {
            key: Key::Modifier {
                modifier: Modifier::ShiftLeft,
                pressed: true,
            },
            mods: Mods::SHIFT,
        };
        rt.update(|s, tx| assert!(!on_key(s, &shift, tx)));
        rt.frame(0.1);
        assert_eq!(said(&rt).as_deref(), Some(WAITS), "Shift alone");
        press(&mut rt, 'x', Mods::NONE);
        for _ in 0..3 {
            rt.repeat_key(event('x', Mods::NONE));
        }
        assert_eq!(text(&rt), "text\n", "a wrong key that is held");
        // A character typed with AltGr: neither starts a chord nor is typed in one.
        let alt_gr = |c: &str| KeyEvent {
            key: Key::Text(c.into()),
            mods: CTRL | Mods::ALT,
        };
        press(&mut rt, 'k', CTRL);
        rt.key(alt_gr("s"));
        rt.frame(0.1);
        assert!(said(&rt).unwrap().contains("is not a command"));
        assert_eq!(text(&rt), "text\n");
        rt.key(alt_gr("k"));
        rt.frame(0.1);
        assert_eq!(text(&rt), "ktext\n");
        with_keys(
            &mut rt,
            &[("ctrl+alt+q x", "workbench.action.showCommands")],
        );
        rt.key(alt_gr("q"));
        rt.frame(0.1);
        assert!(rt.state.chord.first().is_none());
        assert_eq!(text(&rt), "kqtext\n");
        // Nor is what an input method makes.
        press(&mut rt, 'k', CTRL);
        assert!(
            rt.state
                .chord_ime(&Ime::Preedit("x".into(), None, Vec::new()))
        );
        assert!(rt.state.chord_ime(&Ime::Commit("x".into())));
        assert!(!rt.state.chord_ime(&Ime::Commit("x".into())));
    }

    /// Alt and the digits of the number pad type a character by its code.
    #[test]
    fn an_alt_code_is_no_key() {
        let (f, mut rt) = editing();
        rt.update(|s, _| _ = s.open_for_user(&f.path("b.txt")));
        rt.frame(0.3);
        let alt = Mods {
            alt: true,
            ..Mods::NONE
        };
        let mut takes = |digit: char, code| {
            let taken = std::cell::Cell::new(false);
            rt.update(|s, tx| {
                tx.with_physical_key(Some(code), |tx| {
                    taken.set(on_key(s, &event(digit, alt), tx));
                });
            });
            (taken.get(), rt.state.active)
        };
        assert_eq!(takes('1', PhysicalKeyCode::Numpad1), (false, Some(1)));
        assert_eq!(takes('0', PhysicalKeyCode::Numpad0), (false, Some(1)));
        assert_eq!(takes('1', PhysicalKeyCode::Digit1), (true, Some(0)));
    }

    /// With NumLock off they are arrows, under the names of the digits all the same.
    #[test]
    fn the_number_pads_arrows_move_lines() {
        let (_f, mut rt) = editing();
        rt.state.docs[0].text = rune::TextEdit::new("one\ntwo");
        for (key, code, after) in [
            (Key::Up, PhysicalKeyCode::Numpad8, "two\none"),
            (Key::Down, PhysicalKeyCode::Numpad2, "one\ntwo"),
        ] {
            let mods = Mods::ALT;
            rt.update(|s, tx| {
                tx.with_physical_key(Some(code), |tx| on_key(s, &KeyEvent { key, mods }, tx));
            });
            assert_eq!(text(&rt), after);
        }
    }

    /// The second key does nothing of its own: this one would delete a file.
    #[test]
    fn a_wrong_second_key_deletes_nothing() {
        let (f, mut rt) = editing();
        for key in [Key::Enter, Key::Backspace, Key::Delete] {
            press(&mut rt, 'k', CTRL);
            rt.key(KeyEvent {
                key: key.clone(),
                mods: Mods::NONE,
            });
            rt.frame(0.1);
            assert_eq!(text(&rt), "text\n", "{key:?}");
            assert!(said(&rt).unwrap().contains("is not a command"));
        }
        rt.update(|s, tx| {
            s.files.select("a.txt");
            tx.focus("explorer/tree", false);
        });
        rt.frame(0.1);
        assert_eq!(place(&mut rt), Place::Explorer);
        let delete = KeyEvent {
            key: Key::Delete,
            mods: Mods::NONE,
        };
        press(&mut rt, 'k', CTRL);
        rt.key(delete.clone());
        rt.frame(0.1);
        assert!(matches!(rt.state.overlay, Overlay::None));
        assert!(f.path("a.txt").exists());
        // Without the chord it asks.
        rt.key(delete);
        rt.frame(0.1);
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
    }

    #[test]
    fn escape_ends_a_chord() {
        let (_f, mut rt) = editing();
        let start = |rt: &mut Runtime<Ide>| {
            press(rt, 'k', CTRL);
            assert_eq!(said(rt).as_deref(), Some(WAITS));
        };
        let over = |rt: &mut Runtime<Ide>, why: &str| {
            rt.frame(0.1);
            rt.frame(0.5);
            assert!(rt.state.chord.first().is_none(), "{why}");
            assert_eq!(said(rt), None, "{why}");
        };
        start(&mut rt);
        rt.key(KeyEvent {
            key: Key::Escape,
            mods: Mods::NONE,
        });
        over(&mut rt, "Escape");
        // It did nothing else: the editor has the keyboard.
        assert_eq!(place(&mut rt), Place::Editor);

        start(&mut rt);
        let now = Instant::now();
        let (hit, next) = rt.state.tick(now);
        assert!(!hit && next.is_some_and(|at| at <= now + WAIT));
        rt.update(|s, _| assert_eq!(s.tick(now + WAIT), (true, None)));
        over(&mut rt, "time");

        start(&mut rt);
        click(&mut rt, "editor/code");
        over(&mut rt, "a click where the keyboard is");
        start(&mut rt);
        click(&mut rt, "status/place");
        over(&mut rt, "a button that leaves the keyboard");
        rt.state.overlay = Overlay::None;
        rt.update(|_, tx| tx.focus("editor/code", false));
        rt.frame(0.1);

        start(&mut rt);
        rt.update(|_, tx| tx.focus("explorer/tree", false));
        over(&mut rt, "the keyboard went elsewhere");
        start(&mut rt);
        rt.update(|s, tx| on_focus(s, false, tx));
        over(&mut rt, "the window lost the keyboard");
        start(&mut rt);
        rt.update(|s, _| s.show_picker(Overlay::Palette));
        over(&mut rt, "an overlay");
        rt.state.overlay = Overlay::None;
        // With the keyboard nowhere, before and after.
        rt.update(|_, tx| tx.blur());
        rt.frame(0.1);
        start(&mut rt);
        rt.update(|s, tx| {
            s.show_picker(Overlay::GoToLine);
            assert!(s.check_chord(tx) && s.chord.first().is_none());
        });
        // And none starts under one.
        press(&mut rt, 'k', CTRL);
        assert_eq!(said(&rt), None);
    }

    fn with_keys(rt: &mut Runtime<Ide>, keys: &[(&str, &str)]) {
        let entry = |(key, id): &(&str, &str)| serde_json::json!({ "key": key, "command": id });
        let json = serde_json::Value::from_iter(keys.iter().map(entry)).to_string();
        let got = crate::keymap::read(&json, &rt.state.commands);
        assert_eq!(got.problems, [""; 0]);
        rt.state.commands.set_user_keys(got.keys);
    }

    #[test]
    fn the_user_can_bind_a_chord() {
        const WRAP: &str = "editor.action.toggleWordWrap";
        const KEYS: &str = "workbench.action.openGlobalKeybindingsFile";
        let (_f, mut rt) = editing();
        let wraps = |rt: &Runtime<Ide>| rt.state.cfg.editor.word_wrap;
        // In place of a default, beside the others.
        with_keys(&mut rt, &[("ctrl+k ctrl+s", WRAP), ("f9 x", WRAP)]);
        assert_eq!(rt.state.commands.keys_for(KEYS), None);
        press(&mut rt, 'k', CTRL);
        press(&mut rt, 's', CTRL);
        assert!(wraps(&rt));
        rt.key(KeyEvent {
            key: Key::Function(9),
            mods: Mods::NONE,
        });
        press(&mut rt, 'x', Mods::NONE);
        assert!(!wraps(&rt));
        press(&mut rt, 'k', CTRL);
        press(&mut rt, 'f', Mods::NONE);
        assert_eq!(rt.state.folder, None);
        assert_eq!(text(&rt), "text\n");

        // One key takes all chords that begin with it.
        with_keys(&mut rt, &[("ctrl+k", WRAP)]);
        press(&mut rt, 'k', CTRL);
        assert!(wraps(&rt) && said(&rt).is_none());
        press(&mut rt, 's', Mods::NONE);
        assert_eq!(text(&rt), "stext\n");
        assert_eq!(rt.state.commands.keys_for(KEYS), None);

        // And a chord takes the command on its first key.
        with_keys(&mut rt, &[("ctrl+s a", WRAP)]);
        press(&mut rt, 's', CTRL);
        assert!(said(&rt).is_some() && rt.state.docs[0].dirty());
        assert_eq!(
            rt.state.commands.keys_for("workbench.action.files.save"),
            None
        );

        // Two entries that are in each other's way.
        let json = r#"[{"key": "ctrl+k x", "command": "editor.action.toggleWordWrap"},
            {"key": "ctrl+k", "command": "workbench.action.files.save"},
            {"key": "ctrl+k x", "command": "workbench.action.files.save"},
            {"key": "ctrl+k y", "command": "workbench.action.files.save"}]"#;
        let got = crate::keymap::read(json, &rt.state.commands);
        assert_eq!((got.keys.len(), got.problems.len()), (2, 2));
    }

    #[test]
    fn ctrl_k_in_a_terminal_goes_to_the_shell() {
        let mut f = Fixture::new(&["a.txt"]);
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let (dir, wake) = (f.path(""), f.ide.wake_handle());
        let shell = Terminal::spawn_program(program.as_ref(), &[], &dir, 80, 24, wake);
        f.ide.add_terminal(shell.unwrap());
        let mut rt = keyed(f.ide);
        assert_eq!(place(&mut rt), Place::Terminal);
        // Whatever the chord is for.
        with_keys(
            &mut rt,
            &[("ctrl+k ctrl+x", "workbench.action.showCommands")],
        );
        let takes = |rt: &mut Runtime<Ide>, key, mods| {
            let taken = std::cell::Cell::new(true);
            rt.update(|s, tx| taken.set(on_key(s, &event(key, mods), tx)));
            taken.get()
        };
        for key in ['k', 'c', 'd', 'l', 'w', 'n', 's', 'f', 'g', 'z', '/', 'o'] {
            assert!(!takes(&mut rt, key, CTRL), "{key}");
            assert_eq!(said(&rt), None);
        }
        assert!(!takes(&mut rt, 'z', Mods::ALT));
        assert!(takes(&mut rt, 'p', CTRL | Mods::SHIFT));
        assert!(matches!(rt.state.overlay, Overlay::Palette(_)));
    }

    #[test]
    fn keys_are_read_and_written() {
        for (keys, label) in [
            ("mod+k mod+s", "Ctrl+K Ctrl+S"),
            ("ctrl + k s", "Ctrl+K S"),
            ("mod+shift+p", "Ctrl+Shift+P"),
            ("mod+numpad0", "Ctrl+NumPad0"),
            ("not a key", "not a key"),
        ] {
            assert_eq!(crate::commands::chord_label(keys), label);
        }
        assert!(Keys::parse("ctrl+k ctrl+s ctrl+a").is_none());
        let (one, two) = (Keys::parse("ctrl+k ctrl+s"), Keys::parse("ctrl+k  ctrl+s"));
        assert_eq!(two.unwrap().label(), "Ctrl+K Ctrl+S");
        assert!(one.unwrap().overlaps(&two.unwrap()));
        // The two zeros are two keys, and only one of them has the side bar.
        let (pad, row) = (Step::parse("ctrl+numpad0"), Step::parse("ctrl+0"));
        assert!(!pad.unwrap().same(&row.unwrap()));
        let zero = event('0', CTRL);
        assert!(row.unwrap().matches(&zero, &Tx::default()));
        assert!(!pad.unwrap().matches(&zero, &Tx::default()));
    }

    /// The Edit menu's rows send the key to the field that had the keyboard.
    #[test]
    fn undo_in_a_menu_is_for_the_field_before_it() {
        let (_f, mut rt) = editing();
        // Bound by the user, the key must still get to the field, and only once.
        with_keys(&mut rt, &[("ctrl+z", "redo"), ("ctrl+y", "undo")]);
        let run = |rt: &mut Runtime<Ide>, menu, id: &str| {
            click(rt, menu);
            rt.frame(0.3);
            click(rt, &format!("menu/{id}"));
            for _ in 0..3 {
                rt.frame(0.1);
                for id in rt.core_mut().take_after_presented() {
                    let shown = rune::PresentedOutcome::Presented(None);
                    rt.core_mut().answer_after_presented(id, shown);
                }
            }
            rt.frame(0.1);
        };
        press(&mut rt, 'q', Mods::NONE);
        assert_eq!(text(&rt), "qtext\n");
        rt.state.docs[0].edited = None;
        run(&mut rt, "menu/edit", "undo");
        assert_eq!(text(&rt), "text\n");
        assert!(rt.state.docs[0].edited.is_some());
        assert_eq!(place(&mut rt), Place::Editor);
        run(&mut rt, "menu/edit", "redo");
        assert_eq!(text(&rt), "qtext\n");
        run(&mut rt, "menu/selection", "editor.action.selectAll");
        assert_eq!(rt.state.docs[0].text.selected(), "qtext\n");
        run(&mut rt, "menu/edit", "editor.action.clipboardCutAction");
        assert_eq!(text(&rt), "");
        rt.state.docs[0].text.undo();

        // Another field, while the document stays as it is.
        rt.state.agent.input = rune::TextEdit::new("ask");
        rt.update(|_, tx| tx.focus("agent/input", false));
        rt.frame(0.1);
        run(&mut rt, "menu/selection", "editor.action.selectAll");
        run(&mut rt, "menu/edit", "editor.action.clipboardCutAction");
        assert_eq!(rt.state.agent.input.text, "");
        assert_eq!(text(&rt), "qtext\n");

        // Beside a menu, the keys are the field's own.
        press(&mut rt, 'n', Mods::NONE);
        rt.state.commands.set_user_keys(Vec::new());
        press(&mut rt, 'z', CTRL);
        assert_eq!(rt.state.agent.input.text, "");
    }

    #[test]
    fn a_terminal_gets_no_undo_from_a_menu() {
        let mut f = Fixture::new(&["a.txt"]);
        f.ide.back = crate::terminal_view::VIEW;
        for id in ["undo", "redo", "editor.action.selectAll"] {
            assert!(Commands::run(&mut f.ide, id));
        }
        assert_eq!(f.ide.effects, []);
        f.ide.back = "find/query";
        f.run("undo");
        assert_eq!(f.ide.effects, [Effect::FieldKey('z')]);
    }

    /// The tabs of the window, and which is in front.
    fn tabs(rt: &Runtime<Ide>) -> (Vec<String>, Option<usize>) {
        let names = rt.state.docs.iter().map(|d| name(&d.path));
        (names.collect(), rt.state.active)
    }

    #[test]
    fn keys_go_through_the_tabs() {
        let (f, mut rt) = editing();
        rt.update(|s, tx| {
            s.open_for_user(&f.path("b.txt"));
            s.run_effects(tx);
        });
        rt.frame(0.3);
        let key = |rt: &mut Runtime<Ide>, key, mods| {
            rt.key(KeyEvent { key, mods });
            rt.frame(0.3);
            assert_eq!(place(rt), Place::Editor);
            rt.state.active
        };
        assert_eq!(key(&mut rt, Key::Tab, CTRL), Some(0));
        assert_eq!(key(&mut rt, Key::Tab, CTRL | Mods::SHIFT), Some(1));
        assert_eq!(key(&mut rt, Key::PageUp, CTRL), Some(0));
        assert_eq!(key(&mut rt, Key::PageDown, CTRL), Some(1));
        assert_eq!(key(&mut rt, Key::Text("1".into()), Mods::ALT), Some(0));
        assert_eq!(key(&mut rt, Key::Text("7".into()), Mods::ALT), Some(0));
        assert_eq!(key(&mut rt, Key::Text("0".into()), Mods::ALT), Some(1));
        assert_eq!(key(&mut rt, Key::Function(4), CTRL), Some(0));
        assert_eq!(tabs(&rt).0, ["a.txt"]);
        assert_eq!(key(&mut rt, Key::Command('t'), CTRL | Mods::SHIFT), Some(1));
        assert_eq!(tabs(&rt).0, ["a.txt", "b.txt"]);
        assert_eq!(text(&rt), "text\n");
    }
}
