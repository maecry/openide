//! The Editor page of the settings screen. The settings are in `Ide::cfg`; each counts at once and
//! is saved at once, and none of them changes a text by itself.

use std::fmt::Display;
use std::ops::RangeInclusive;
use std::str::FromStr;

use openide_agent::config::{AutoSave, EditorConfig};
use rune::{El, TextEdit, Tx, col, row, text};
use rune_kit::{Field, Kit, SegmentedControl, Switch, TextInput};

use crate::app::Ide;

/// What is typed in the number fields. Only a number in range gets into the settings.
#[derive(Default)]
pub struct Numbers {
    font_size: TextEdit,
    tab_size: TextEdit,
    auto_save_delay: TextEdit,
    /// A number counts already and is not in the file yet.
    unsaved: bool,
}

impl Numbers {
    pub fn new(e: &EditorConfig) -> Numbers {
        Numbers {
            font_size: TextEdit::new(e.font_size.to_string()),
            tab_size: TextEdit::new(e.tab_size.to_string()),
            auto_save_delay: TextEdit::new(e.auto_save_delay_ms.to_string()),
            unsaved: false,
        }
    }
}

fn number<T: FromStr + PartialOrd>(typed: &TextEdit, range: &RangeInclusive<T>) -> Option<T> {
    let n = typed.text.trim().parse().ok()?;
    range.contains(&n).then_some(n)
}

impl Ide {
    pub fn set_editor(&mut self, set: impl FnOnce(&mut EditorConfig)) {
        if self.cfg.change_editor(set) {
            self.following.set_wrap(self.cfg.editor.word_wrap);
            self.scm.diff.set_wrap(self.cfg.editor.word_wrap);
            self.settings.numbers.unsaved = false;
            self.save_cfg();
        }
    }

    /// Saves the numbers typed so far: on Enter, on leaving a field, and before the page or the
    /// window goes. Not with each key, as saving waits for the disk.
    pub fn save_numbers(&mut self) {
        if std::mem::take(&mut self.settings.numbers.unsaved) {
            self.save_cfg();
        }
    }
}

struct NumberField<T: 'static> {
    label: &'static str,
    key: &'static str,
    range: RangeInclusive<T>,
    typed: fn(&mut Numbers) -> &mut TextEdit,
    set: fn(&mut EditorConfig, T),
}

impl<T: FromStr + PartialOrd + Display + Clone> NumberField<T> {
    fn build(self, typed: &TextEdit, k: &Kit) -> El {
        let NumberField {
            label, key, range, ..
        } = self;
        let error = (number(typed, &range).is_none())
            .then(|| format!("Type a number from {} to {}.", range.start(), range.end()));
        let input = TextInput::new(typed)
            .label(label)
            .width(Some(200.0))
            .invalid(error.is_some())
            .on_edit(move |s: &mut Ide| (self.typed)(&mut s.settings.numbers))
            .on_change(move |s: &mut Ide, _: &mut Tx| {
                if let Some(n) = number((self.typed)(&mut s.settings.numbers), &range) {
                    s.settings.numbers.unsaved |= s.cfg.change_editor(|e| (self.set)(e, n));
                }
            })
            .on_submit(|s: &mut Ide, _: &mut Tx| s.save_numbers())
            .on_focus_change(|s: &mut Ide, focused: bool, _: &mut Tx| {
                if !focused {
                    s.save_numbers();
                }
            })
            .build(k)
            .key(key);
        Field::new()
            .label(label)
            .control(input)
            .error_opt(error)
            .build(k)
            .key(format!("{key}/field"))
    }
}

fn option(
    label: &str,
    about: &str,
    key: &'static str,
    get: fn(&mut EditorConfig) -> &mut bool,
    s: &Ide,
    k: &Kit,
) -> El {
    let on = *get(&mut { s.cfg.editor });
    let switch = Switch::new(on)
        .label(label)
        .hide_label()
        .key(key)
        .on_toggle(move |s: &mut Ide| s.set_editor(|e| *get(e) = !on))
        .build(k);
    let line = |t: &str, font, color| text(t.to_owned()).font(font).color(color).wrap().w_full();
    row()
        .key(format!("{key}/row"))
        .w_full()
        .gap(12.0)
        .center_y()
        .child(switch)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(line(label, k.ty.ui_medium, k.c.text_base))
                .child(line(about, k.ty.ui, k.c.text_muted)),
        )
}

fn auto_save(s: &Ide, k: &Kit) -> El {
    let ways = [
        (AutoSave::Off, "Off", "You save files yourself."),
        (
            AutoSave::AfterDelay,
            "After a delay",
            "Once you stop typing, as it is: nothing below is done to it.",
        ),
        (
            AutoSave::OnFocusChange,
            "When leaving the editor",
            "Also when you go to another window.",
        ),
    ];
    let at = ways.iter().position(|w| w.0 == s.cfg.editor.auto_save);
    let pick = SegmentedControl::new(&ways.map(|w| w.1), at)
        .label("Auto save")
        .on_pick(move |s: &mut Ide, i, _| s.set_editor(|e| e.auto_save = ways[i].0))
        .width(Some(600.0))
        .key("settings/auto-save")
        .build(k);
    let line = |t: &'static str, color| text(t).font(k.ty.ui).color(color).wrap().w_full();
    let about = at.map(|i| line(ways[i].2, k.c.text_muted));
    let not =
        "Leaves alone what has no file yet, and a file that another program changed or deleted.";
    let not = (at != Some(0)).then(|| line(not, k.c.text_muted));
    col()
        .key("settings/auto-save/field")
        .w_full()
        .gap(6.0)
        .child(text("Auto save").font(k.ty.ui_medium).color(k.c.text_base))
        .child(pick)
        .children(about)
        .children(not)
}

pub fn view(s: &Ide, k: &Kit) -> El {
    let e = &s.cfg.editor;
    let font_size = NumberField {
        label: "Font size",
        key: "settings/font-size",
        range: EditorConfig::FONT_SIZE,
        typed: |n| &mut n.font_size,
        set: |e, n| e.font_size = n,
    };
    let tab_size = NumberField {
        label: "Spaces for each Tab",
        key: "settings/tab-size",
        range: EditorConfig::TAB_SIZE,
        typed: |n| &mut n.tab_size,
        set: |e, n| e.tab_size = n,
    };
    let delay = NumberField {
        label: "Milliseconds after the last key",
        key: "settings/auto-save-delay",
        range: EditorConfig::AUTO_SAVE_DELAY,
        typed: |n| &mut n.auto_save_delay,
        set: |e, n| e.auto_save_delay_ms = n,
    };
    let numbers = &s.settings.numbers;
    let delay =
        (e.auto_save == AutoSave::AfterDelay).then(|| delay.build(&numbers.auto_save_delay, k));
    // Not shown for tab characters, which Rune's editor draws four columns wide whatever this says.
    let tab_size = (e.insert_spaces).then(|| tab_size.build(&numbers.tab_size, k));
    col()
        .w_full()
        .gap(16.0)
        .child(font_size.build(&numbers.font_size, k))
        .child(option(
            "Tab key inserts spaces",
            "Text that is there keeps its tabs and spaces. A tab character shows four columns wide.",
            "settings/spaces",
            |e| &mut e.insert_spaces,
            s,
            k,
        ))
        .children(tab_size)
        .child(option(
            "Wrap long lines",
            "Only on the screen: the text stays as it is.",
            "settings/wrap",
            |e| &mut e.word_wrap,
            s,
            k,
        ))
        .child(auto_save(s, k))
        .children(delay)
        .child(option(
            "Remove spaces at the ends of lines on save",
            "In the whole file, when you save it.",
            "settings/trim",
            |e| &mut e.trim_trailing_whitespace,
            s,
            k,
        ))
        .child(option(
            "End files with a line break on save",
            "Adds one if the last line has none, when you save the file.",
            "settings/final-newline",
            |e| &mut e.insert_final_newline,
            s,
            k,
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Commands;
    use crate::settings::Page;
    use crate::testing::{Fixture, click, window};
    use openide_agent::config::Config;
    use rune::{Key, KeyEvent, Mods, Runtime};
    use std::fs;

    fn key(rt: &mut Runtime<Ide>, key: Key) {
        let mods = Mods::NONE;
        rt.key(KeyEvent { key, mods });
        rt.frame(0.05);
    }

    /// The window with `a.txt` open and the Editor page in front.
    fn page(f: &mut Fixture) -> Runtime<Ide> {
        f.open("a.txt");
        f.run("workbench.action.openSettings");
        f.run("openide.settings.editor");
        f.ide.effects.clear();
        let ide = std::mem::replace(&mut f.ide, Ide::new("none".into()));
        window(ide)
    }

    fn type_number(rt: &mut Runtime<Ide>, field: fn(&mut Numbers) -> &mut TextEdit, text: &str) {
        // As typing over all of it does.
        let edit = field(&mut rt.state.settings.numbers);
        edit.set_selection(0, edit.text.len());
        edit.insert(&text[..text.len() - 1]);
        key(rt, Key::Text(text[text.len() - 1..].into()));
    }

    fn saved(f: &Fixture) -> EditorConfig {
        let path = f.dir.path().join("cfg/config.json");
        Config::load(&path).unwrap().editor
    }

    #[test]
    fn a_number_counts_and_is_saved_only_if_it_is_one_in_range() {
        let mut f = Fixture::new(&["a.txt"]);
        let mut rt = page(&mut f);
        rt.update(|_, tx| tx.focus("settings/font-size", false));
        rt.frame(0.1);
        for (typed, size) in [
            ("18", 18.0),
            ("13.5", 13.5),
            ("0", 13.5),
            ("10000", 13.5),
            ("NaN", 13.5),
            ("inf", 13.5),
            ("-9", 13.5),
            ("1x", 13.5),
            (" 40", 40.0),
        ] {
            type_number(&mut rt, |n| &mut n.font_size, typed);
            assert_eq!(rt.state.settings.numbers.font_size.text, typed);
            assert_eq!(rt.state.cfg.editor.font_size, size, "{typed}");
            // Each key would wait for the disk.
            if typed == "13.5" {
                assert_eq!(saved(&f).font_size, 18.0);
            }
            key(&mut rt, Key::Enter);
            assert_eq!(saved(&f).font_size, size, "{typed}");
        }
        type_number(&mut rt, |n| &mut n.font_size, "21");
        assert_eq!(rt.state.cfg.editor.font_size, 21.0);
        assert_eq!(saved(&f).font_size, 40.0);
        rt.update(|_, tx| tx.focus("settings/tab-size", false));
        rt.frame(0.1);
        // Leaving the field saves too.
        assert_eq!(saved(&f).font_size, 21.0);
        for (typed, size) in [("2", 2), ("0", 2), ("17", 2), ("2.5", 2), ("16", 16)] {
            type_number(&mut rt, |n| &mut n.tab_size, typed);
            key(&mut rt, Key::Enter);
            assert_eq!(saved(&f).tab_size, size, "{typed}");
        }
        assert!(!rt.state.docs[0].dirty());
        // The page shows what counts when it comes up again.
        type_number(&mut rt, |n| &mut n.tab_size, "7");
        type_number(&mut rt, |n| &mut n.tab_size, "99");
        for id in ["openide.settings.models", "openide.settings.editor"] {
            assert!(Commands::run(&mut rt.state, id));
        }
        assert_eq!(rt.state.settings.numbers.tab_size.text, "7");
        assert_eq!(saved(&f).tab_size, 7);
    }

    #[test]
    fn auto_save_is_chosen_and_its_delay_kept_in_range() {
        let mut f = Fixture::new(&["a.txt"]);
        let mut rt = page(&mut f);
        assert!(rt.find("settings/auto-save-delay").is_none());
        // Its segments have no keys that could be clicked one by one here.
        let (x, y) = rt.find("settings/auto-save").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(0.3);
        assert_eq!(saved(&f).auto_save, AutoSave::AfterDelay);
        rt.update(|_, tx| tx.focus("settings/auto-save-delay", false));
        rt.frame(0.1);
        for (typed, delay) in [
            ("300", 300),
            ("199", 300),
            ("0", 300),
            ("-5", 300),
            ("NaN", 300),
            ("60001", 300),
            ("99999999999999999999999", 300),
            ("60000", 60_000),
        ] {
            type_number(&mut rt, |n| &mut n.auto_save_delay, typed);
            assert_eq!(rt.state.cfg.editor.auto_save_delay_ms, delay, "{typed}");
            key(&mut rt, Key::Enter);
            assert_eq!(saved(&f).auto_save_delay_ms, delay, "{typed}");
        }
    }

    #[test]
    fn every_setting_is_saved_and_changes_no_text() {
        let mut f = Fixture::new(&["a.txt"]);
        fs::write(f.path("a.txt"), "\ta  \nb").unwrap();
        let mut rt = page(&mut f);
        for (key, get) in [
            (
                "settings/spaces",
                (|e| e.insert_spaces) as fn(EditorConfig) -> bool,
            ),
            ("settings/wrap", |e: EditorConfig| e.word_wrap),
            ("settings/trim", |e: EditorConfig| {
                e.trim_trailing_whitespace
            }),
            ("settings/final-newline", |e: EditorConfig| {
                e.insert_final_newline
            }),
        ] {
            let before = get(saved(&f));
            click(&mut rt, key);
            assert_eq!(get(saved(&f)), !before, "{key}");
            assert_eq!(rt.state.cfg.editor, saved(&f), "{key}");
        }
        // Without spaces their number has no meaning.
        assert!(rt.find("settings/tab-size").is_none());
        let doc = &rt.state.docs[0];
        assert!(!doc.dirty() && !doc.text.has_history());
        assert_eq!(fs::read(f.path("a.txt")).unwrap(), b"\ta  \nb");
        assert!(rt.state.notice.is_none());
    }

    #[test]
    fn the_tab_key_inserts_what_is_set() {
        for (spaces, size, want) in [(true, 2, "  text\n"), (true, 4, "    text\n")]
            .into_iter()
            .chain([(false, 2, "\ttext\n")])
        {
            let mut f = Fixture::new(&["a.txt"]);
            f.ide.cfg.editor.insert_spaces = spaces;
            f.ide.cfg.editor.tab_size = size;
            f.ide.open_for_user(&f.path("a.txt"));
            let mut rt = window(f.ide);
            rt.update(|s, tx| s.run_effects(tx));
            rt.frame(0.1);
            key(&mut rt, Key::Tab);
            assert_eq!(rt.state.docs[0].text.text, want);
        }
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let text = r#"{"providers":1}"#;
        fs::write(&path, text).unwrap();
        let mut ide = Ide::new(path.clone());
        assert_eq!(ide.cfg.editor, EditorConfig::default());
        ide.set_editor(|e| e.word_wrap = true);
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert!(ide.notice.is_some() && ide.notice == ide.cfg_error);
    }

    #[test]
    fn an_unknown_auto_save_shows_as_off_and_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        fs::write(&path, r#"{"editor":{"auto_save":"sometimes"}}"#).unwrap();
        let mut ide = Ide::new(path.clone());
        assert!(ide.cfg_error.is_none() && ide.notice.is_none());
        ide.open_settings();
        ide.show_settings_page(Page::Editor);
        let mut rt = window(ide);
        click(&mut rt, "settings/wrap");
        let shown: Vec<_> = rt.elements().iter().map(|e| e.text.clone()).collect();
        assert!(format!("{shown:?}").contains("You save files yourself."));
        let file = || fs::read_to_string(&path).unwrap();
        assert!(file().contains("sometimes") && file().contains("\"word_wrap\": true"));
        rt.state
            .set_editor(|e| e.auto_save = AutoSave::OnFocusChange);
        assert!(file().contains("on_focus_change") && !file().contains("sometimes"));
    }

    #[test]
    fn opening_the_settings_starts_with_the_models() {
        let mut f = Fixture::new(&[]);
        f.run("workbench.action.openSettings");
        f.run("openide.settings.editor");
        assert!(f.ide.settings.page == Page::Editor);
        f.run("openide.settings.close");
        f.run("workbench.action.openSettings");
        assert!(f.ide.settings.page == Page::Models);
    }
}
