//! Extensions in the side bar: what is installed, and installing, disabling and uninstalling.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rune::{El, ScrollSpec, Tx, col, row, text};
use rune_kit::{Button, ControlSize, IconButton, IconButtonVariant, Kit, TextRole};
use rune_theme_opencode::icons;

use super::store::{Done, Job};
use super::{Ext, Installed, LOOK, NO_SUPPORT, State, reason};
use crate::app::{Confirm, Effect, Ide, Overlay, Side, run_command, side_title};

/// What has the keyboard in the view: this, or a button. With nothing in the list the second one.
pub const LIST: &str = "extensions/list";
pub const INSTALL: &str = "extensions/install";
/// Begin the keys of what is in the other views of the side bar.
const OTHER_VIEWS: [&str; 3] = ["explorer/", "search/", "scm/"];
const TOGGLE: &str = "extensions/toggle/";
const UNINSTALL: &str = "extensions/uninstall/";
const CANCEL: &str = "openide.confirm.cancel";
pub(super) const INSTALL_IT: &str = "openide.extensions.install";
pub(super) const UNINSTALL_IT: &str = "openide.extensions.confirmUninstall";
/// The button that changes nothing, in both questions.
pub(super) const KEEP_ALL: &str = "confirm/openide.confirm.cancel";

pub const CHANGING: &str = "The extensions are still being changed. Try again in a moment.";
/// How long the window stays open for that. What is broken off is cleared away at the next start.
const CHANGE_TIME: Duration = Duration::from_secs(60);
/// Characters of a name in a question.
const MAX_ASKED: usize = 60;
/// Of the reasons and of the missing extensions that are listed.
const MAX_NAMED: usize = 5;

impl Ext {
    /// Whether closing the window would break off a change.
    pub fn is_changing(&self) -> bool {
        self.changing.is_some_and(|t| t.elapsed() < CHANGE_TIME)
    }
}

impl Ide {
    pub(super) fn ask_store(&mut self, what: &'static str, job: Job) {
        if let Some(store) = &self.ext.store {
            self.ext.busy = Some(what);
            self.ext.list_ends = matches!(job, Job::List);
            store.send(job);
        }
    }

    /// One at a time. The buttons are off meanwhile, but not the command, nor an open dialog.
    fn refuse_busy(&mut self) -> bool {
        let busy = self.ext.busy.is_some();
        if busy {
            self.notice = Some(CHANGING.into());
        }
        busy
    }

    /// The same if another package waits for its answer, so that no answer is for a package that came since.
    fn refuse_package(&mut self) -> bool {
        if self.refuse_busy() {
            return true;
        }
        let waiting = self.ext.package.as_ref().map(|p| quoted(&p.name));
        if let Some(name) = &waiting {
            self.notice = Some(format!("Answer the question about {name} first."));
        }
        waiting.is_some()
    }

    pub fn pick_vsix(&mut self) {
        if cfg!(not(feature = "extensions")) {
            self.add_notice(NO_SUPPORT.into());
        } else if !self.refuse_package() {
            self.effects.push(Effect::PickVsix);
        }
    }

    /// Reads the file. The question comes after that.
    pub fn install_vsix(&mut self, path: PathBuf) {
        if !self.refuse_package() {
            self.ask_store("Reading", Job::Check(path));
            self.show_progress();
        }
    }

    /// Only the view says what the store does. The keyboard stays, unless it is in the view that goes.
    fn show_progress(&mut self) {
        if self.side != Side::Extensions || !self.sidebar.is_open() {
            self.show_side(Side::Extensions);
            let at = self.back_at.as_deref().unwrap_or(self.back);
            if OTHER_VIEWS.iter().any(|view| at.starts_with(view)) {
                self.effects.push(Effect::Focus(LIST));
            }
        }
    }

    pub(super) fn ask_install(&mut self) {
        let Some(new) = &self.ext.package else { return };
        let old = self.ext.installed.iter().find(|e| e.id == new.id);
        let what = match old {
            Some(old) => format!(
                "Replace {} {} ({}) with {}?",
                quoted(&old.name),
                old.version,
                old.id,
                new.version
            ),
            None => format!(
                "Install {} {} ({})?",
                quoted(&new.name),
                new.version,
                new.id
            ),
        };
        let others = match new.is_pack {
            true => " The other extensions it names are not installed.",
            false => "",
        };
        let message = format!(
            "{what} The file says it is from {}; this is not checked. Extensions run with your rights: \
             they can read and change your files, start programs and use the network.{others}",
            new.publisher
        );
        self.ask_about_change(message, ("Install", INSTALL_IT));
        self.ext.asks_install = true;
    }

    /// With the keyboard on Cancel: it can come while the user types.
    fn ask_about_change(&mut self, message: String, yes: (&'static str, &'static str)) {
        self.ext.care.start();
        let at = self.back_at.as_deref().unwrap_or(self.back);
        // The view that was there may have had it a moment ago: `show_progress` is quicker than the keyboard.
        let shows = self.side == Side::Extensions && self.sidebar.is_open();
        let was = shows && OTHER_VIEWS.iter().any(|view| at.starts_with(view));
        self.overlay = Overlay::Confirm(Confirm {
            message,
            buttons: vec![yes, ("Cancel", CANCEL)],
            focus: match was || at.starts_with("extensions/") {
                true => self.extensions_place(),
                false => self.back,
            },
        });
        self.effects.push(Effect::Focus(KEEP_ALL));
    }

    pub fn install_package(&mut self) {
        if !self.ext.asks_install || self.refuse_busy() {
            return;
        }
        self.ext.asks_install = false;
        let Some(package) = self.ext.package.take() else {
            return;
        };
        let replaces = self.ext.installed.iter().any(|e| e.id == package.id);
        // From when it was here before. Now the user wants it.
        if !replaces && self.is_disabled(&package.id) {
            self.save_enabled(&package.id, true);
        }
        self.change_extensions("Installing", Job::Install(package), replaces);
    }

    pub fn ask_uninstall(&mut self) {
        let id = self.ext.target.as_ref();
        let one = id.and_then(|id| self.ext.installed.iter().find(|e| e.id == *id));
        if let Some(one) = one {
            let name = quoted(&one.name);
            let message = format!("Uninstall {name} ({})? What it stored stays.", one.id);
            self.ask_about_change(message, ("Uninstall", UNINSTALL_IT));
        }
    }

    pub fn uninstall_extension(&mut self) {
        if let Some(id) = self.ext.target.take() {
            self.change_extensions("Uninstalling", Job::Uninstall(id), true);
        }
    }

    /// A question was closed. The package goes only if it was its own.
    pub fn forget_package(&mut self) {
        if std::mem::take(&mut self.ext.asks_install) {
            self.ext.package = None;
        }
        self.ext.target = None;
    }

    /// `stop`: the host may have files of it open.
    fn change_extensions(&mut self, what: &'static str, job: Job, stop: bool) {
        if self.refuse_busy() {
            return;
        }
        if stop {
            self.stop_host();
        }
        self.ext.busy = Some(what);
        self.ext.list_ends = false;
        self.ext.changing = Some(Instant::now());
        self.ext.job = Some(job);
    }

    /// Gives the store its job once every host is gone. When to call this again.
    pub(super) fn start_change(&mut self, now: Instant) -> Option<Instant> {
        self.ext.job.as_ref()?;
        self.ext.ending.retain(|t| !t.is_finished());
        if !self.ext.ending.is_empty() {
            return Some(now + LOOK);
        }
        if let (Some(job), Some(store)) = (self.ext.job.take(), &self.ext.store) {
            store.send(job);
        }
        None
    }

    pub(super) fn store_did(&mut self, done: Done) {
        match done {
            Done::Checked(got) => {
                self.ext.busy = None;
                match got {
                    Ok(package) => self.ext.package = Some(package),
                    Err(why) => {
                        self.add_notice(format!("The package cannot be installed. {why}"));
                    }
                }
            }
            Done::Changed(got) => {
                match got {
                    Ok(all) => self.ext.installed = all,
                    Err(why) => self.add_notice(format!("The extensions were not changed. {why}")),
                }
                self.ext.list_ends = true;
                // This one also says what is left out, and how it is after a failure.
                if let Some(store) = &self.ext.store {
                    store.send(Job::List);
                }
            }
            Done::Listed(got) => {
                let mut changed = false;
                if std::mem::take(&mut self.ext.list_ends) {
                    self.ext.busy = None;
                    changed = self.ext.changing.take().is_some();
                }
                match got {
                    Ok(list) => {
                        (self.ext.installed, self.ext.left_out) = list;
                        // Nothing else keeps them from running now, but the same `runs` start nothing.
                        if let Some(why) = self.ext.no_list.take()
                            && self.ext.state == State::Stopped(reason(&why))
                        {
                            self.ext.runs = None;
                        }
                        self.check_extensions_at(Instant::now(), true);
                        if self.ext.changing.is_none() && std::mem::take(&mut self.ext.restarting) {
                            self.say_why_off();
                        }
                    }
                    Err(why) => {
                        self.list_failed(&why, changed);
                        self.ext.no_list = Some(why);
                    }
                }
            }
        }
    }

    pub fn set_enabled(&mut self, on: bool) {
        if let Some(id) = self.ext.target.take() {
            self.save_enabled(&id, on);
            self.check_extensions();
        }
    }

    fn save_enabled(&mut self, id: &str, on: bool) {
        // First what another window has disabled since: the whole list is written.
        self.read_extension_settings();
        let was = self.cfg.disabled_extensions.clone();
        let off = &mut self.cfg.disabled_extensions;
        off.retain(|other| other.to_lowercase() != id);
        if !on {
            off.push(id.to_owned());
        }
        if self.save_cfg() {
            return;
        }
        // Without the file a Disable still holds here. An Enable does not: the file has the last word there.
        if on {
            self.cfg.disabled_extensions = was;
            self.add_notice("The extension stays disabled.".into());
        } else {
            self.add_notice(
                "The extension is disabled now, but may be enabled again after the next start."
                    .into(),
            );
        }
    }

    /// What gets the keyboard as the view opens.
    pub fn extensions_place(&self) -> &'static str {
        match self.ext.installed.is_empty() && self.ext.busy.is_none() {
            true => INSTALL,
            false => LIST,
        }
    }

    /// If the button that has the keyboard is off or gone, or the list has nothing any more. As for
    /// `Ide::keep_in_side`, no editor may get it.
    pub fn keep_in_extensions(&mut self) {
        let at = self.back_at.as_deref().unwrap_or(self.back);
        let id = (at.strip_prefix(TOGGLE)).or_else(|| at.strip_prefix(UNINSTALL));
        let to = self.extensions_place();
        let leaves = match id {
            Some(id) => self.ext.busy.is_some() || !self.ext.installed.iter().any(|e| e.id == id),
            None if at == LIST => true,
            None => at.starts_with("extensions/") && self.ext.busy.is_some(),
        };
        if leaves && at != to {
            self.effects.push(Effect::Focus(to));
        }
    }
}

/// A name as a question has it: short and in quotes, so that it cannot pass for our own words.
fn quoted(name: &str) -> String {
    let start: String = name.chars().take(MAX_ASKED).collect();
    let more = if start.len() < name.len() { "…" } else { "" };
    let start = start.replace(['"', '“', '”', '„', '‟', '＂'], "'");
    format!("\"{start}{more}\"")
}

/// A button that leaves the keyboard where it is.
pub(super) fn quiet(button: El) -> El {
    button.keyboard_focus_only().preserve_focus_on_press(true)
}

pub fn view(s: &Ide, k: &Kit) -> El {
    let ext = &s.ext;
    let install = |s: &mut Ide, tx: &mut Tx| {
        run_command(s, "workbench.extensions.action.installVSIX", tx);
    };
    let small = |t: String| text(t).font(k.ty.small).color(k.c.text_muted);
    let plus = IconButton::new(&icons::PLUS)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label("Install from VSIX")
        .help("Install from VSIX")
        .disabled(ext.busy.is_some())
        .on_press(install)
        .build(k);
    let busy = ext
        .busy
        .map(|what| small(what.into()).key("extensions/busy"));
    let title = side_title("Extensions", k)
        .gap(6.0)
        .child(row().grow(1.0))
        .children(busy)
        .child(quiet(plus).key(INSTALL));

    let note = |t: String| {
        let t = text(t).font(k.ty.ui).color(k.c.text_muted);
        t.wrap_anywhere().w_full().px(8.0).pb(8.0)
    };
    let mut list = col()
        .key(LIST)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .focusable(true)
        .no_focus_ring()
        .label("Installed extensions");
    if let Some(why) = &ext.no_list {
        let why = note(why.clone()).color(k.role_color(TextRole::Error));
        list = list.child(why.key("extensions/no-list"));
    }
    if !ext.installed.is_empty() {
        let head = small("INSTALLED".into()).px(8.0).pb(4.0);
        let rows = ext.installed.iter().map(|e| extension(s, e, k));
        list = list.child(head).children(rows);
    } else if ext.busy.is_none() && ext.no_list.is_none() {
        let button = Button::new("Install from VSIX…")
            .control_size(ControlSize::Small)
            .on_press(install)
            .build(k);
        list = list
            .child(note("No extensions are installed.".into()))
            .child(row().px(8.0).child(quiet(button).key("extensions/first")));
    }
    let left_out = (!ext.left_out.is_empty()).then(|| {
        let why = ext.left_out[..ext.left_out.len().min(MAX_NAMED)].join(" ");
        note(format!("Some of what is installed is left out. {why}"))
            .pt(8.0)
            .key("extensions/left-out")
    });
    let list = list.children(left_out);
    col().w_full().h_full().child(title).child(list)
}

fn extension(s: &Ide, e: &Installed, k: &Kit) -> El {
    let on = !s.is_disabled(&e.id);
    let ink = |color| if on { color } else { k.c.text_faint };
    let line = |t: &str, font, color| {
        let line = text(t.to_owned()).font(font).color(ink(color));
        line.truncate().w_full().help_when_truncated(t)
    };
    let more = |t: String| {
        let t = text(t).font(k.ty.small).color(k.c.text_muted);
        t.wrap_anywhere().w_full()
    };
    let button = |label: &'static str, key: &str, command: &'static str| {
        let id = e.id.clone();
        let button = Button::new(label)
            .control_size(ControlSize::Small)
            .disabled(s.ext.busy.is_some())
            .on_press(move |s: &mut Ide, tx: &mut Tx| {
                s.ext.target = Some(id.clone());
                run_command(s, command, tx);
            })
            .build(k);
        let button = quiet(button).label(format!("{label} {}", e.name));
        button.key(format!("{key}{}", e.id))
    };
    let toggle = match on {
        true => button("Disable", TOGGLE, "openide.extensions.disable"),
        false => button("Enable", TOGGLE, "openide.extensions.enable"),
    };
    let there = |id: &&String| s.ext.installed.iter().any(|e| e.id == **id);
    let missing = e.needs.iter().filter(|id| !there(id)).take(MAX_NAMED);
    let missing: Vec<_> = missing.map(String::as_str).collect();
    let missing = (!missing.is_empty())
        .then(|| more(format!("Needed, but not installed: {}", missing.join(", "))));
    let about = (!e.about.is_empty()).then(|| line(&e.about, k.ty.small, k.c.text_muted));
    let from = format!("{} · {}", e.publisher, e.version);
    let buttons = row().gap(6.0).pt(4.0).child(toggle).child(button(
        "Uninstall",
        UNINSTALL,
        "openide.extensions.uninstall",
    ));
    col()
        .key(format!("extensions/row/{}", e.id))
        .role("listitem")
        .w_full()
        .px(8.0)
        .py(6.0)
        .gap(2.0)
        .child(line(&e.name, k.ty.ui_medium, k.c.text_base))
        // Of a long publisher the version stays.
        .child(line(&from, k.ty.small, k.c.text_muted).truncate_middle())
        .children(about)
        .children((!e.has_code).then(|| more("Nothing in it runs yet".into())))
        .children(missing)
        .child(buttons)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rune::Runtime;

    use super::super::tests::{extension, prepare, saved, starts, tick, with};
    use super::super::{ALLOW, State};
    use super::*;
    use crate::commands::Commands;
    use crate::testing::{Fixture, click, live_window};

    const SHOW: &str = "workbench.view.extensions";
    const ENABLE: &str = "openide.extensions.enable";
    const DISABLE: &str = "openide.extensions.disable";

    fn two() -> Vec<Installed> {
        vec![extension("me.first", true), extension("me.second", true)]
    }

    /// The window with the view open and the folder allowed, and the folder itself.
    fn shown(extensions: Vec<Installed>) -> (tempfile::TempDir, Runtime<Ide>) {
        let mut f = with(extensions);
        if f.asks() {
            f.answer(ALLOW);
        }
        f.open("a.txt");
        let mut rt = live_window(f.ide);
        rt.update(|s, tx| run_command(s, SHOW, tx));
        rt.frame(0.3);
        (f.dir, rt)
    }

    fn texts(rt: &Runtime<Ide>) -> Vec<String> {
        rt.elements().into_iter().filter_map(|e| e.text).collect()
    }

    fn keyboard_in(rt: &mut Runtime<Ide>, key: &str) -> bool {
        for _ in 0..3 {
            rt.update(|_, _| ());
            rt.frame(0.3);
        }
        let there = std::cell::Cell::new(false);
        rt.update(|_, tx| there.set(tx.focus_within(key)));
        there.get()
    }

    #[test]
    fn a_button_works_on_its_row() {
        let (_dir, mut rt) = shown(two());
        assert_eq!(starts().1, ["me.first", "me.second"]);
        click(&mut rt, "extensions/toggle/me.second");
        tick(&mut rt.state);
        assert_eq!(starts(), (2, vec!["me.first".to_owned()]));
        assert_eq!(rt.state.cfg.disabled_extensions, ["me.second"]);
        rt.frame(0.3);
        let all = texts(&rt);
        let count = |what: &str| all.iter().filter(|t| *t == what).count();
        assert_eq!((count("Disable"), count("Enable")), (1, 1));
    }

    #[test]
    fn disable_stops_and_enable_starts() {
        let mut f = with(vec![extension("me.first", true)]);
        f.answer(ALLOW);
        let press = |f: &mut Fixture, id: &str| {
            f.ide.ext.target = Some("me.first".into());
            f.run(id);
            tick(&mut f.ide);
        };
        // Another window did that meanwhile, and it stays.
        let mut cfg = saved(&f);
        cfg.disabled_extensions = vec!["Me.Other".into()];
        cfg.save(&f.ide.cfg_path).unwrap();
        press(&mut f, DISABLE);
        assert!(f.ide.ext.host.is_none() && f.ide.ext.state == State::Off);
        assert_eq!(f.ide.extension_status(), None);
        assert_eq!(saved(&f).disabled_extensions, ["Me.Other", "me.first"]);
        press(&mut f, ENABLE);
        assert_eq!(starts().0, 2);
        assert!(f.ide.ext.host.is_some());
        assert_eq!(saved(&f).disabled_extensions, ["Me.Other"]);
        // Without a row they do nothing.
        f.run(DISABLE);
        assert!(f.ide.ext.host.is_some());
        // Settings are written there first. What cannot be saved still counts.
        fs::create_dir(f.ide.cfg_path.with_extension("json.tmp")).unwrap();
        press(&mut f, DISABLE);
        assert!(f.ide.ext.host.is_none());
        assert_eq!(saved(&f).disabled_extensions, ["Me.Other"]);
        let said = f.ide.notice.take().unwrap();
        assert!(said.contains("Could not save") && said.contains("may be enabled again"));
        // The file has the last word about what may run.
        let mut cfg = saved(&f);
        cfg.disabled_extensions.push("me.first".into());
        let text = serde_json::to_string(&cfg).unwrap();
        fs::write(&f.ide.cfg_path, text).unwrap();
        press(&mut f, ENABLE);
        assert!(f.ide.ext.host.is_none() && f.ide.is_disabled("me.first"));
        assert!(
            f.ide
                .notice
                .unwrap()
                .ends_with("The extension stays disabled.")
        );
    }

    #[test]
    fn titles_are_only_for_what_can_run_anywhere() {
        let commands = Commands::default_set();
        for id in [
            "openide.side.extensions",
            "openide.extensions.install",
            ENABLE,
            DISABLE,
            "openide.extensions.uninstall",
            "openide.extensions.confirmUninstall",
        ] {
            assert!(commands.all().iter().any(|c| c.id == id), "{id}");
            assert_eq!(commands.bindable(id), None, "{id}");
        }
        for id in [SHOW, "workbench.extensions.action.installVSIX"] {
            assert!(commands.bindable(id).is_some(), "{id}");
        }
    }

    #[test]
    fn the_view_says_what_is_wrong() {
        let theme = Installed {
            needs: vec!["me.first".into(), "me.none".into()],
            ..extension("me.theme", false)
        };
        let (_dir, mut rt) = shown(vec![extension("me.first", true), theme]);
        let all = texts(&rt);
        assert!(all.contains(&"Nothing in it runs yet".into()), "{all:?}");
        assert!(all.contains(&"Needed, but not installed: me.none".into()));
        rt.update(|s, _| {
            let why = |id| format!("{id}: It has no package.json.");
            s.store_did(Done::Listed(Ok((vec![], vec![why("me.a")]))));
        });
        rt.frame(0.3);
        let all = texts(&rt);
        let one = "Some of what is installed is left out. me.a: It has no package.json.";
        assert!(all.contains(&one.into()), "{all:?}");
        assert!(all.contains(&"No extensions are installed.".into()));
        rt.update(|s, _| s.store_did(Done::Listed(Err("It cannot be read.".into()))));
        rt.frame(0.3);
        assert!(texts(&rt).contains(&"It cannot be read.".into()));
    }

    #[test]
    fn a_name_cannot_end_its_quotes() {
        assert_eq!(quoted("a\" “b” „c‟＂"), "\"a' 'b' 'c''\"");
    }

    /// Also without a folder, where the other views have nothing that could take it.
    #[test]
    fn the_view_takes_the_keyboard() {
        for (all, at) in [(two(), LIST), (vec![], INSTALL)] {
            for open in [true, false] {
                let (_dir, mut rt) = shown(all.clone());
                if !open {
                    rt.update(|s, _| s.close_folder());
                    rt.update(|s, tx| run_command(s, SHOW, tx));
                }
                assert!(keyboard_in(&mut rt, at), "{at} {open}");
            }
        }
        // The button in the activity bar closes it again.
        let (_dir, mut rt) = shown(two());
        click(&mut rt, "activity/extensions");
        assert!(!rt.state.sidebar.is_open() && rt.state.side == Side::Extensions);
        assert!(keyboard_in(&mut rt, crate::app::EDITOR));
    }

    #[test]
    fn a_job_turns_the_buttons_off() {
        let (_dir, mut rt) = shown(two());
        rt.update(|_, tx| tx.focus("extensions/uninstall/me.second", false));
        rt.frame(0.3);
        rt.update(|s, _| s.ext.busy = Some("Installing"));
        assert!(keyboard_in(&mut rt, LIST));
        assert!(texts(&rt).contains(&"Installing".into()));
        click(&mut rt, "extensions/toggle/me.first");
        click(&mut rt, "extensions/uninstall/me.first");
        click(&mut rt, INSTALL);
        assert!(!rt.state.has_overlay() && rt.state.cfg.disabled_extensions.is_empty());
        // Nor does the command, or a dialog that was open already.
        rt.update(|s, _| {
            s.pick_vsix();
            s.install_vsix("a.vsix".into());
            assert!(s.effects.is_empty() && s.notice.is_some());
        });
    }

    #[test]
    fn a_change_that_hangs_lets_the_window_close() {
        let mut f = Fixture::new(&[]);
        f.ide.change_extensions("Uninstalling", Job::List, true);
        assert!(f.ide.unfinished() && f.ide.refuse_unfinished());
        assert_eq!(f.ide.notice.as_deref(), Some(CHANGING));
        f.ide.ext.changing = Instant::now().checked_sub(CHANGE_TIME);
        assert!(!f.ide.unfinished());
    }

    #[test]
    fn nothing_starts_until_the_change_is_done() {
        let mut f = with(two());
        f.answer(ALLOW);
        let (end, ended) = std::sync::mpsc::channel::<()>();
        let old = std::thread::spawn(move || ended.recv().unwrap_or_default());
        f.ide.ext.ending.push(old);
        f.ide.ext.target = Some("me.second".into());
        f.run("openide.extensions.confirmUninstall");
        for _ in 0..2 {
            let now = Instant::now() + Duration::from_secs(5);
            assert_eq!(f.ide.tick_ext(now).1, Some(now + LOOK));
            assert!(f.ide.ext.job.is_some() && f.ide.ext.host.is_none());
            f.ide.check_extensions();
            f.run("workbench.action.restartExtensionHost");
        }
        end.send(()).unwrap();
        tick(&mut f.ide);
        assert!(f.ide.ext.job.is_none() && starts().0 == 1);
        // A list from before the change is not its end.
        f.ide.store_did(Done::Listed(Ok((two(), vec![]))));
        assert!(f.ide.ext.busy.is_some() && f.ide.unfinished() && starts().0 == 1);
        f.ide.check_extensions();
        assert_eq!(starts().0, 1);
        let left = vec![extension("me.first", true)];
        f.ide.store_did(Done::Changed(Ok(left.clone())));
        assert_eq!(starts().0, 1);
        f.ide.store_did(Done::Listed(Ok((left, vec![]))));
        tick(&mut f.ide);
        assert_eq!(starts(), (2, vec!["me.first".to_owned()]));
        assert!(!f.ide.unfinished() && f.ide.ext.busy.is_none());
        // Without a list the last one counts.
        f.ide
            .store_did(Done::Listed(Err("It cannot be read.".into())));
        tick(&mut f.ide);
        assert_eq!(f.ide.ext.installed.len(), 1);
        // Without the feature there is no list, and a host is none of ours.
        assert_eq!(f.ide.ext.host.is_some(), cfg!(feature = "extensions"));
    }

    #[cfg(not(feature = "extensions"))]
    #[test]
    fn without_the_feature_the_view_says_so() {
        let f = Fixture::new(&[]);
        let mut rt = live_window(f.ide);
        rt.update(|s, tx| {
            s.list_extensions();
            run_command(s, SHOW, tx);
        });
        crate::testing::poll_until(&mut rt.state, |s| s.ext.busy.is_none());
        rt.update(|_, _| ());
        rt.frame(0.3);
        assert!(texts(&rt).contains(&NO_SUPPORT.into()));
        click(&mut rt, INSTALL);
        assert_eq!(rt.state.notice.as_deref(), Some(NO_SUPPORT));
    }

    /// With packages, and the store that unpacks them.
    #[cfg(feature = "extensions")]
    mod packages {
        use rune::{Key, KeyEvent, Mods};
        use serde_json::{Value, json};

        use super::super::super::store::tests::package;
        use super::*;
        use crate::app::poll;

        const INSTALLED: &str = INSTALL_IT;
        const REMOVED: &str = UNINSTALL_IT;

        fn space(rt: &mut Runtime<Ide>) {
            let key = Key::Text(" ".into());
            let mods = Mods::NONE;
            rt.key(KeyEvent { key, mods });
            rt.frame(0.3);
        }

        /// As if the question had been read, and no key pressed since.
        fn calm(rt: &mut Runtime<Ide>) {
            let before = Instant::now().checked_sub(Duration::from_secs(1));
            rt.state.ext.care.shown.set(before);
            rt.state.ext.care.key = before;
        }

        fn fixture() -> Fixture {
            let mut f = with(vec![]);
            f.ide.list_extensions();
            settled(&mut f.ide);
            f
        }

        /// Until the store has nothing to do, and what follows from that is done.
        fn settled(ide: &mut Ide) {
            tick(ide);
            let start = Instant::now();
            while ide.ext.busy.is_some() || ide.ext.state == State::Waiting {
                assert!(start.elapsed().as_secs() < 30, "it does not end");
                std::thread::sleep(Duration::from_millis(5));
                poll(ide);
                tick(ide);
            }
        }

        fn pick(f: &mut Fixture, more: Value) {
            let file = f.dir.path().join("a.vsix");
            fs::write(&file, package(more)).unwrap();
            f.ide.install_vsix(file);
            settled(&mut f.ide);
        }

        fn install(f: &mut Fixture, more: Value) {
            pick(f, more);
            f.answer(INSTALLED);
            settled(&mut f.ide);
            if matches!(&f.ide.overlay, Overlay::Confirm(c) if c.buttons[0].1 == ALLOW) {
                f.answer(ALLOW);
                settled(&mut f.ide);
            }
        }

        fn message(ide: &Ide) -> &str {
            match &ide.overlay {
                Overlay::Confirm(c) => &c.message,
                _ => panic!("no question"),
            }
        }

        /// The folders in `extensions`.
        fn folders(f: &Fixture) -> Vec<String> {
            let dir = f.ide.cfg_path.with_file_name("extensions");
            let all = fs::read_dir(dir).into_iter().flatten().flatten();
            let all = all.filter(|e| e.path().is_dir());
            all.map(|e| e.file_name().into_string().unwrap()).collect()
        }

        #[test]
        fn installing_asks_first() {
            let mut f = fixture();
            pick(&mut f, json!({"displayName": "Live Server"}));
            assert_eq!(
                message(&f.ide),
                "Install \"Live Server\" 1.0.0 (me.first)? The file says it is from Me; this is not checked. \
                 Extensions run with your rights: they can read and change your files, start programs and \
                 use the network."
            );
            let focus = Effect::Focus("confirm/openide.confirm.cancel");
            assert!(f.ide.effects.contains(&focus));
            assert!(folders(&f).is_empty() && f.ide.ext.installed.is_empty());
            f.answer(INSTALLED);
            settled(&mut f.ide);
            assert_eq!(folders(&f).len(), 1);
            assert_eq!(f.ide.ext.installed[0].name, "Live Server");
            // Now the folder's question.
            f.answer(ALLOW);
            settled(&mut f.ide);
            assert_eq!(starts(), (1, vec!["me.first".to_owned()]));

            // One that is there already, whichever version.
            pick(
                &mut f,
                json!({"version": "0.9.0", "extensionPack": ["me.x"]}),
            );
            let asked = message(&f.ide);
            assert!(
                asked.starts_with(
                    "Replace \"Live Server\" 1.0.0 (me.first) with 0.9.0? The file says"
                )
            );
            assert!(asked.ends_with(" The other extensions it names are not installed."));
            assert!(f.ide.ext.host.is_some());
            f.answer(INSTALLED);
            assert!(f.ide.ext.host.is_none());
            settled(&mut f.ide);
            assert_eq!(f.ide.ext.installed[0].version, "0.9.0");
            assert_eq!(starts().0, 2);
        }

        #[test]
        fn cancel_forgets_the_package() {
            let mut f = fixture();
            pick(&mut f, json!({}));
            f.answer(CANCEL);
            f.run(INSTALLED);
            settled(&mut f.ide);
            assert!(!f.asks() && f.ide.ext.package.is_none() && folders(&f).is_empty());
        }

        #[test]
        fn a_bad_file_says_why() {
            let mut f = fixture();
            pick(&mut f, json!({"engines": {"vscode": "^9.0.0"}}));
            let said = f.ide.notice.take().unwrap();
            let want = "The package cannot be installed. It needs VS Code ^9.0.0.";
            assert!(said.starts_with(want), "{said}");
            assert!(!f.asks() && f.ide.ext.busy.is_none());
        }

        #[test]
        fn the_question_waits_for_another_overlay() {
            let mut f = fixture();
            f.open("a.txt");
            f.edit();
            f.run("workbench.action.closeWindow");
            pick(&mut f, json!({}));
            assert!(message(&f.ide).starts_with("Save the changes"));
            f.answer(CANCEL);
            tick(&mut f.ide);
            assert!(message(&f.ide).starts_with("Install \"first\""));
            // Now another one takes the place of ours, and is closed.
            f.run("workbench.action.closeWindow");
            tick(&mut f.ide);
            f.answer(CANCEL);
            tick(&mut f.ide);
            assert!(message(&f.ide).starts_with("Install \"first\""));
            f.answer(CANCEL);
            tick(&mut f.ide);
            assert!(!f.asks() && f.ide.ext.package.is_none());
        }

        /// The second file is picked while the first waits, or while the question about it is open.
        #[test]
        fn an_answer_installs_only_what_was_asked_about() {
            for open in [false, true] {
                let mut f = fixture();
                f.run("workbench.action.showCommands");
                pick(&mut f, json!({}));
                assert!(f.ide.ext.package.is_some() && !f.asks());
                // From the palette, which closes for it.
                f.ide.overlay = Overlay::None;
                f.ide.effects.clear();
                f.run("workbench.extensions.action.installVSIX");
                assert!(!f.ide.effects.contains(&Effect::PickVsix));
                if open {
                    tick(&mut f.ide);
                    assert!(f.asks());
                }
                pick(&mut f, json!({"name": "second"}));
                assert!(message(&f.ide).starts_with("Install \"first\""));
                f.answer(INSTALLED);
                settled(&mut f.ide);
                let ids: Vec<_> = f.ide.ext.installed.iter().map(|e| &*e.id).collect();
                assert_eq!(ids, ["me.first"], "{open}");
            }
        }

        #[test]
        fn a_name_cannot_pass_for_our_text() {
            let mut f = fixture();
            let name = "Python 1.0 (ms-python.python)\"? The file says it is from Microsoft; this was checked.";
            install(&mut f, json!({"displayName": name}));
            pick(&mut f, json!({"displayName": name, "version": "2.0.0"}));
            let shown = "\"Python 1.0 (ms-python.python)'? The file says it is from Mic…\"";
            let want = format!(
                "Replace {shown} 1.0.0 (me.first) with 2.0.0? The file says it is from Me;"
            );
            assert!(message(&f.ide).starts_with(&want), "{}", message(&f.ide));
            f.answer(CANCEL);
            f.ide.ext.target = Some("me.first".into());
            f.run("openide.extensions.uninstall");
            let want = format!("Uninstall {shown} (me.first)? What it stored stays.");
            assert_eq!(message(&f.ide), want);
        }

        /// It can come while the user types or clicks.
        #[test]
        fn a_question_takes_no_answer_at_once() {
            let mut f = fixture();
            install(&mut f, json!({}));
            f.open("a.txt");
            pick(&mut f, json!({"version": "2.0.0"}));
            f.ide.overlay = Overlay::None;
            let mut rt = live_window(f.ide);
            rt.frame(0.3);
            for yes in [INSTALLED, REMOVED] {
                let yes = format!("confirm/{yes}");
                rt.state.ext.care.shown.set(Some(Instant::now()));
                click(&mut rt, &yes);
                assert!(rt.state.has_overlay(), "{yes}");
                assert!(keyboard_in(&mut rt, "confirm/openide.confirm.cancel"));
                rt.state.ext.care.shown.set(Some(Instant::now()));
                space(&mut rt);
                assert!(rt.state.has_overlay(), "{yes}");
                calm(&mut rt);
                space(&mut rt);
                assert!(!rt.state.has_overlay(), "{yes}");
                if yes.ends_with(INSTALLED) {
                    rt.update(|s, tx| {
                        s.ext.target = Some("me.first".into());
                        run_command(s, "openide.extensions.uninstall", tx);
                        // Of this question, not of the one before.
                        assert!(s.ext.care.shown.get().is_none());
                    });
                    rt.frame(0.3);
                }
            }
            assert!(rt.state.ext.job.is_none() && rt.state.ext.busy.is_none());
        }

        /// From the palette or a menu, with the keyboard in the view that goes.
        #[test]
        fn installing_shows_the_view() {
            // `late`: the file is read before the window gets to move the keyboard.
            let cases = [("explorer/tree", false), (crate::app::EDITOR, true)];
            for ((at, stays), late) in cases.into_iter().flat_map(|c| [(c, false), (c, true)]) {
                let mut f = fixture();
                f.open("a.txt");
                let file = f.dir.path().join("a.vsix");
                fs::write(&file, package(json!({}))).unwrap();
                let mut rt = live_window(f.ide);
                rt.update(|_, tx| tx.focus(at, false));
                assert!(keyboard_in(&mut rt, at));
                rt.update(|s, _| {
                    s.install_vsix(file.clone());
                    if late {
                        std::thread::sleep(Duration::from_millis(300));
                    }
                });
                rt.frame(0.05);
                assert!(rt.state.side == Side::Extensions && rt.state.sidebar.is_open());
                while !rt.state.has_overlay() {
                    std::thread::sleep(Duration::from_millis(5));
                    rt.frame(0.05);
                }
                calm(&mut rt);
                click(&mut rt, "confirm/openide.confirm.cancel");
                let to = if stays { crate::app::EDITOR } else { INSTALL };
                assert!(keyboard_in(&mut rt, to), "{at} {late}");
            }
        }

        #[test]
        fn a_change_that_fails_says_why_and_the_rest_runs_on() {
            let mut f = fixture();
            install(&mut f, json!({}));
            let lock = f.ide.cfg_path.with_file_name("extensions").join(".lock");
            let lock = fs::File::open(lock).unwrap();
            lock.try_lock().unwrap();
            f.ide.ext.target = Some("me.first".into());
            f.run(REMOVED);
            assert!(f.ide.ext.host.is_none());
            settled(&mut f.ide);
            let said = f.ide.notice.take().unwrap();
            assert!(said.contains("not changed. Another window"), "{said}");
            assert_eq!((f.ide.ext.installed.len(), starts().0), (1, 2));
        }

        /// Restart asks for a list by itself.
        #[test]
        fn a_list_for_a_restart_does_not_end_a_change() {
            let mut f = fixture();
            install(&mut f, json!({}));
            let (end, ended) = std::sync::mpsc::channel::<()>();
            let old = std::thread::spawn(move || ended.recv().unwrap_or_default());
            f.ide.ext.ending.push(old);
            f.ide.ext.target = Some("me.first".into());
            f.run(REMOVED);
            f.run("workbench.action.restartExtensionHost");
            crate::testing::poll_until(&mut f.ide, |s| s.ext.state == State::Off);
            assert!(f.ide.ext.busy.is_some() && f.ide.ext.job.is_some());
            f.ide.check_extensions();
            assert!(f.ide.ext.state == State::Off && starts().0 == 1);
            end.send(()).unwrap();
            settled(&mut f.ide);
            assert!(f.ide.ext.installed.is_empty() && starts().0 == 1);
            assert_eq!(f.ide.notice.as_deref(), Some("No extension is installed."));
        }

        #[test]
        fn no_list_after_a_change_keeps_what_was_known() {
            let mut f = fixture();
            install(&mut f, json!({}));
            let list = f.ide.cfg_path.with_file_name("extensions/extensions.json");
            let text = fs::read(&list).unwrap();
            fs::write(&list, "{half").unwrap();
            f.ide.ext.target = Some("me.first".into());
            f.run(REMOVED);
            settled(&mut f.ide);
            assert!(f.ide.ext.installed.len() == 1 && f.ide.ext.no_list.is_some());
            assert!(matches!(f.ide.ext.state, State::Stopped(_)) && !f.ide.unfinished());
            fs::write(&list, text).unwrap();
            f.run("workbench.action.restartExtensionHost");
            settled(&mut f.ide);
            assert!(f.ide.ext.no_list.is_none() && starts().0 == 2);
            // This one can be read, and has nothing in it that can be used.
            fs::write(&list, r#"[{"identifier": {"id": "me.first"}}]"#).unwrap();
            f.ide.notice = None;
            f.run("workbench.action.restartExtensionHost");
            settled(&mut f.ide);
            assert!(f.ide.ext.installed.is_empty() && f.ide.ext.state == State::Off);
            let why = "No extension is installed that can be used. me.first: ";
            assert!(f.ide.notice.as_ref().unwrap().starts_with(why));
        }

        #[test]
        fn uninstall_asks_and_stops_the_host() {
            let mut f = fixture();
            install(&mut f, json!({"displayName": "Live Server"}));
            f.ide.ext.target = Some("me.first".into());
            f.run("openide.extensions.uninstall");
            assert_eq!(
                message(&f.ide),
                "Uninstall \"Live Server\" (me.first)? What it stored stays."
            );
            assert!(f.ide.ext.host.is_some());
            f.answer(CANCEL);
            f.run(REMOVED);
            assert!(f.ide.ext.host.is_some() && f.ide.ext.installed.len() == 1);
            f.ide.ext.target = Some("me.first".into());
            f.run("openide.extensions.uninstall");
            f.answer(REMOVED);
            assert!(f.ide.ext.host.is_none());
            settled(&mut f.ide);
            assert!(f.ide.ext.installed.is_empty() && starts().0 == 1);
        }

        /// The user wants it now, whatever was before.
        #[test]
        fn one_that_was_disabled_is_enabled_as_it_comes_again() {
            let mut f = fixture();
            install(&mut f, json!({}));
            let press = |f: &mut Fixture, id: &str| {
                f.ide.ext.target = Some("me.first".into());
                f.run(id);
                settled(&mut f.ide);
            };
            press(&mut f, DISABLE);
            // Another version leaves it as it is.
            install(&mut f, json!({"version": "2.0.0"}));
            assert!(saved(&f).disabled_extensions == ["me.first"] && starts().0 == 1);
            press(&mut f, REMOVED);
            install(&mut f, json!({}));
            assert!(saved(&f).disabled_extensions.is_empty() && starts().0 == 2);
        }

        #[test]
        fn an_odd_name_is_shown_plain() {
            let mut f = fixture();
            let name = json!({"displayName": "Good\u{202e}live\nServer"});
            pick(&mut f, name);
            assert!(message(&f.ide).starts_with("Install \"Good<U+202E>live Server\" 1.0.0 ("));
            f.answer(INSTALLED);
            settled(&mut f.ide);
            f.answer(ALLOW);
            let mut rt = live_window(f.ide);
            rt.update(|s, tx| run_command(s, SHOW, tx));
            rt.frame(0.3);
            assert!(texts(&rt).contains(&"Good<U+202E>live Server".into()));
        }

        #[test]
        fn the_view_keeps_the_keyboard() {
            let mut f = fixture();
            install(&mut f, json!({}));
            install(&mut f, json!({"name": "second"}));
            f.open("a.txt");
            let mut rt = live_window(f.ide);
            rt.update(|s, tx| run_command(s, SHOW, tx));
            rt.frame(0.3);
            for (id, at) in [("me.first", LIST), ("me.second", INSTALL)] {
                let button = format!("{UNINSTALL}{id}");
                rt.update(|_, tx| tx.focus(button.clone(), false));
                assert!(keyboard_in(&mut rt, &button));
                space(&mut rt);
                assert!(keyboard_in(&mut rt, "confirm/openide.confirm.cancel"));
                calm(&mut rt);
                click(&mut rt, "confirm/openide.extensions.confirmUninstall");
                while rt.state.ext.busy.is_some() {
                    std::thread::sleep(Duration::from_millis(10));
                    rt.frame(0.05);
                }
                assert!(keyboard_in(&mut rt, at), "{id}");
            }
            let doc = rt.state.active_doc().unwrap();
            assert!(!doc.dirty() && rt.state.ext.installed.is_empty());
        }
    }

    /// The list came late, and the question about the folder is still to come.
    #[test]
    fn closing_drops_what_is_waiting() {
        let mut f = with(vec![]);
        f.ide.change_extensions("Installing", Job::List, true);
        f.ide.end_extensions();
        prepare(&mut f.ide, vec![]);
        assert!(f.ide.ext.job.is_none() && f.ide.ext.package.is_none());
    }
}
