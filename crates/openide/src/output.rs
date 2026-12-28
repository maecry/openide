//! The Output view of the panel: a channel for each part of the app that says what it does. What a
//! channel gets may come from a server or a repository, so all of it goes through `Log::push`.

use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use rune::{El, Key, KeyEvent, LocalTime, Mods, TextStyle, Tx, col, text};
use rune_kit::{AnsiLog, ControlSize, Kit, LogView, Select, SelectOption, SelectState};

use crate::agent_panel::visible;
use crate::app::{Effect, Ide, Panel};

/// The element that has the keyboard while the output shows.
pub const VIEW: &str = "output/view";
pub const SHOW: &str = "workbench.action.output.toggleOutput";
pub const CLEAR: &str = "workbench.output.action.clearOutput";

/// The channels that are always there.
pub const SERVERS: &str = "Language Servers";
pub const GIT: &str = "Git";

const MAX_LINES: usize = 5_000;
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINE: usize = 4 * 1024;

/// The text without logins in addresses, without the values of `token=` and `password=`, and
/// without what follows `Authorization:`. Other secrets stay. For a text that was cut before see
/// `clean_start`.
// shortcut: a password of digits and a `/` (`me:12/x@host`) stays, as it looks like a port. Know the
// hosts if that matters.
pub fn without_logins(text: &str) -> String {
    static VALUE: LazyLock<Regex> = LazyLock::new(|| {
        let value = r#"(?i)((?:token|password)=)["']?[^\s&"'#]+"#;
        Regex::new(value).expect("a valid pattern")
    });
    static HEADER: LazyLock<Regex> = LazyLock::new(|| {
        let header = r#"(?i)(authorization["']?[ \t]*[:=][ \t]*)[^\r\n]+"#;
        Regex::new(header).expect("a valid pattern")
    });
    // One after the other: together they look at the rest of a long word again for each match.
    let mut out = String::with_capacity(text.len());
    let ends = |c: char| c.is_whitespace() || c == '\'' || c == '"';
    for word in text.split_inclusive(ends) {
        without_login(word, &mut out);
    }
    let out = VALUE.replace_all(&out, "${1}***");
    HEADER.replace_all(&out, "${1}***").into_owned()
}

/// Adds the word without the logins in its addresses. Goes through it once, however many it has.
fn without_login(mut word: &str, out: &mut String) {
    // The last `@`, counted from the end.
    let last = word.rfind('@').map(|at| word.len() - at);
    while let Some(at) = word.find("://") {
        let (scheme, rest) = word.split_at(at + 3);
        out.push_str(scheme);
        word = rest;
        let Some(last) = last.and_then(|last| rest.len().checked_sub(last)) else {
            break;
        };
        let first = rest.find(['/', ':', '@']).unwrap_or(last);
        let after = &rest[first + 1..];
        let port = after.trim_start_matches(|c: char| c.is_ascii_digit());
        let has_port = first > 0 && port.len() < after.len() && port.starts_with('/');
        let login = match rest.as_bytes()[first] {
            // A name alone, up to the last `@` before the path.
            b'@' => rest.split('/').next().and_then(|host| host.rfind('@')),
            // With a password, which may hold anything.
            b':' if !has_port => Some(last),
            _ => None,
        };
        word = &rest[login.map_or(0, |end| end + 1)..];
    }
    out.push_str(word);
}

/// The first `max` bytes of the text without logins, also if one is cut there. Looks at little more
/// than that.
pub fn clean_start(text: &str, max: usize) -> String {
    let mut seen = &text[..text.floor_char_boundary(max.saturating_add(MAX_LINE))];
    if seen.len() < text.len()
        && let Some(at) = seen.rfind("://")
        && !seen[at..].contains(char::is_whitespace)
    {
        // Whether a login begins there can no longer be told.
        seen = &seen[..at + 3];
    }
    let mut clean = without_logins(seen);
    clean.truncate(clean.floor_char_boundary(max));
    clean
}

/// Lines with the time, of which the oldest go.
pub struct Log {
    lines: AnsiLog,
    /// Of the text of `lines`.
    bytes: usize,
}

impl Log {
    fn new() -> Log {
        Log {
            lines: AnsiLog::with_max_lines(MAX_LINES),
            bytes: 0,
        }
    }

    /// Adds a text of one line or more, which may hold anything.
    pub fn push(&mut self, said: &str, error: bool) {
        self.push_clean(&clean_start(said, MAX_BYTES), error);
    }

    /// The same for a text without logins.
    pub fn push_clean(&mut self, said: &str, error: bool) {
        let ms = SystemTime::now().duration_since(UNIX_EPOCH);
        let now = LocalTime::at(ms.map_or(0, |t| t.as_millis() as i64));
        let time = format!("{:02}:{:02}:{:02}", now.hour, now.minute, now.second);
        let lines = said.lines().filter(|line| !line.trim().is_empty());
        for (i, line) in lines.take(MAX_LINES).enumerate() {
            // Set in, so that none passes for a line of ours.
            let start = if i == 0 { &time } else { " " };
            let line = visible(&line[..line.floor_char_boundary(MAX_LINE)]);
            self.add(format!("{start} {}", line.trim_end()), error);
        }
    }

    /// `line` has nothing in it that a terminal would follow.
    fn add(&mut self, mut line: String, error: bool) {
        if line.len() > MAX_LINE {
            line.truncate(line.floor_char_boundary(MAX_LINE - '\u{2026}'.len_utf8()));
            line.push('\u{2026}');
        }
        self.bytes += line.len();
        let mut gone = 0;
        while self.lines.line_count() - gone >= MAX_LINES || self.bytes > MAX_BYTES {
            let Some(first) = self.lines.line(gone) else {
                break;
            };
            self.bytes -= first.text().len();
            gone += 1;
        }
        if gone > 0 {
            self.lines
                .set_max_lines(Some(self.lines.line_count() - gone));
            self.lines.set_max_lines(Some(MAX_LINES));
        }
        let (on, off) = if error {
            ("\x1b[31m", "\x1b[0m")
        } else {
            ("", "")
        };
        self.lines.push(&format!("{on}{line}{off}\n"));
    }

    fn clear(&mut self) {
        self.lines.clear();
        self.bytes = 0;
    }
}

pub struct Channel {
    name: String,
    log: Log,
}

pub struct Output {
    /// Never empty.
    channels: Vec<Channel>,
    /// The place in `channels` of the one that shows.
    shown: usize,
    picker: SelectState,
}

impl Default for Output {
    fn default() -> Output {
        let channel = |name: &str| Channel {
            name: name.into(),
            log: Log::new(),
        };
        Output {
            channels: [SERVERS, GIT].map(channel).into(),
            shown: 0,
            picker: SelectState::default(),
        }
    }
}

impl Output {
    /// The channel with this name, a new one if there is none.
    pub fn log(&mut self, name: &str) -> &mut Log {
        let i = self.channels.iter().position(|c| c.name == name);
        let i = i.unwrap_or_else(|| {
            self.channels.push(Channel {
                name: name.into(),
                log: Log::new(),
            });
            self.channels.len() - 1
        });
        &mut self.channels[i].log
    }

    fn shown(&self) -> &Channel {
        &self.channels[self.shown]
    }
}

impl Ide {
    /// Shows this channel, or the last one, in the panel and gives it the keyboard. Starts no
    /// terminal.
    pub fn show_output(&mut self, channel: Option<&str>) {
        // The tree would take the name as it loses the keyboard.
        self.drop_typed_name();
        let output = &mut self.output;
        let named = |name| output.channels.iter().position(|c| c.name == name);
        output.shown = channel.and_then(named).unwrap_or(output.shown);
        // It may have been open as the panel went to another view.
        output.picker.close();
        self.panel = Panel::Output;
        self.panel_open = true;
        self.effects.push(Effect::Focus(VIEW));
    }

    /// The same, or closes the panel if the keyboard is in the output already.
    pub fn toggle_output(&mut self) {
        if self.shows_output() && self.keyboard == VIEW {
            self.close_panel();
        } else {
            self.show_output(None);
        }
    }

    pub fn shows_output(&self) -> bool {
        self.panel_open && self.panel == Panel::Output
    }

    /// Empties the channel that shows.
    pub fn clear_output(&mut self) {
        let shown = self.output.shown;
        self.output.channels[shown].log.clear();
    }
}

/// The list of channels, for the panel's header.
pub fn picker(s: &Ide, k: &Kit, layer: &mut Vec<El>) -> El {
    let channels = s.output.channels.iter();
    let channels = channels.map(|c| SelectOption::new(c.name.as_str(), visible(&c.name)));
    let picker = Select::options("output/channel", channels)
        .current(Some(&s.output.shown().name))
        .label("Output channel")
        .control_size(ControlSize::Small)
        .open_state(&s.output.picker, |s: &mut Ide| &mut s.output.picker)
        .on_choose(|s: &mut Ide, name, tx| {
            s.show_output(Some(name));
            s.run_effects(tx);
        })
        .build(k, layer);
    // In a narrow panel it gives way to the buttons beside it.
    picker.shrink().min_w(0.0)
}

pub fn view(s: &Ide, k: &Kit) -> El {
    let channel = s.output.shown();
    let name = visible(&channel.name);
    let body = if channel.log.lines.is_empty() {
        text(format!("Nothing has been written to {name} yet."))
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .wrap_anywhere()
            .w_full()
            .px(12.0)
    } else {
        // Builds only the lines on the screen.
        LogView::new(|s: &Ide| &s.output.shown().log.lines)
            .style(TextStyle::new(12.0, 400.0).mono().lh(18.0))
            .wrap_anywhere(true)
            .stick_bottom(true)
            .scroll_bar()
            .plain()
            .pad_x(12.0)
            .pad_y(4.0)
            .label(format!("Output of {name}"))
            .build(s, k)
            // Each has its own place.
            .key(format!("output/log/{name}"))
    };
    col()
        .key(VIEW)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .focusable(true)
        .no_focus_ring()
        .label(format!("Output: {name}"))
        .on_key(on_key)
        .child(body)
}

fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let back = ev.key == Key::Escape && ev.mods == Mods::NONE;
    if back {
        s.focus_editor();
        s.run_effects(tx);
    }
    back
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{EDITOR, on_key, poll, run_command};
    use crate::commands::Place;
    use crate::lsp::client::State;
    use crate::testing::{Fixture, click, git, hook, place, poll_until, repo, window};
    use rune::{Runtime, TextEdit};
    use serde_json::json;

    /// The lines of a channel, without the time.
    fn lines(ide: &mut Ide, channel: &str) -> Vec<String> {
        let all = ide.output.log(channel).lines.lines();
        all.map(|l| l.text().get(9..).unwrap_or_default().to_owned())
            .collect()
    }

    fn has(rt: &Runtime<Ide>, key: &str) -> bool {
        rt.find(key).is_some()
    }

    fn within(rt: &mut Runtime<Ide>, key: &'static str) -> bool {
        rt.frame(0.3);
        let hit = std::cell::Cell::new(false);
        rt.update(|_, tx| hit.set(tx.focus_within(key)));
        hit.get()
    }

    fn press(rt: &mut Runtime<Ide>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(0.3);
    }

    #[test]
    fn lines_are_bounded() {
        let mut log = Log::new();
        for i in 0..MAX_LINES + 10 {
            log.push(&format!("{i}"), false);
        }
        assert_eq!(log.lines.line_count(), MAX_LINES);
        assert!(log.lines.line(0).unwrap().text().ends_with(" 10"));
        let held = |log: &Log| log.lines.lines().map(|l| l.text().len()).sum::<usize>();
        assert_eq!(log.bytes, held(&log));

        // One line that is too long, also of characters that are spelled out.
        for long in ["é".repeat(MAX_LINE), "\u{202e}".repeat(MAX_LINE)] {
            let mut log = Log::new();
            log.push(&long, false);
            let line = log.lines.line(0).unwrap().text();
            assert!(line.len() <= MAX_LINE && line.ends_with('\u{2026}'));
        }
        for i in 0..1000 {
            log.push(&format!("{i}{}", "x".repeat(MAX_LINE)), true);
        }
        assert_eq!(log.bytes, held(&log));
        assert!(log.bytes <= MAX_BYTES && log.bytes > MAX_BYTES - 2 * MAX_LINE);
        // It goes on to take as many short ones as before.
        for _ in 0..2 * MAX_LINES {
            log.push("x", false);
        }
        assert_eq!(log.lines.line_count(), MAX_LINES);
        // One text of very many lines.
        log.push(&"y\n".repeat(MAX_BYTES), false);
        assert_eq!(log.lines.line_count(), MAX_LINES);
        assert_eq!(log.bytes, held(&log));
    }

    #[test]
    fn escape_codes_do_no_harm() {
        let mut log = Log::new();
        let bad = "\x1b[31mred\x1b[0m \x1b]8;;http://x\x07link\x1b[2K\rover \u{9b}2J \u{202e}\0";
        log.push(bad, false);
        log.push("\x1b[", false);
        log.push("\x1b]0;", true);
        log.push("last\r\n\r\n12:00:00 more", false);
        let all: Vec<_> = log.lines.lines().collect();
        assert_eq!(all.len(), 5);
        assert!(all.iter().all(|l| l.links().is_empty()));
        assert!(all[0].text().contains("\u{241b}[31mred") && all[0].is_plain());
        assert!(!all.iter().any(|l| l.text().contains(char::is_control)));
        assert!(all[1].is_plain() && !all[2].is_plain() && all[3].is_plain());
        // A line that only looks like one of ours stands apart.
        assert_eq!(all[4].text(), "  12:00:00 more");
    }

    #[test]
    fn logins_are_taken_out() {
        for (said, shown) in [
            ("to https://me:secret@host/x.git", "to https://host/x.git"),
            (
                "'ssh://token@host' https://a:p@ss@h",
                "'ssh://host' https://h",
            ),
            (
                "'https://me:se/cr@et@host/x' failed",
                "'https://host/x' failed",
            ),
            (
                "https://me:s/x@h \"https://b:t/@h\"",
                "https://h \"https://h\"",
            ),
            // Behind a port in the same word.
            (
                "http://h:80/@x,https://me:pw@h/",
                "http://h:80/@x,https://h/",
            ),
            // Not a login.
            (
                "http://localhost:5173/@vite/client",
                "http://localhost:5173/@vite/client",
            ),
            (
                "http://localhost:4873/@types/node",
                "http://localhost:4873/@types/node",
            ),
            ("https://host/a@b git@host:x", "https://host/a@b git@host:x"),
            (
                "https://x.org/@types/node a://",
                "https://x.org/@types/node a://",
            ),
            (
                "GET /x?access_token=ab%20c&y=1",
                "GET /x?access_token=***&y=1",
            ),
            (
                "?a=1&Token=x#t PASSWORD='p' q",
                "?a=1&Token=***#t PASSWORD=***' q",
            ),
            (
                "authorization: Basic abc==\nnext",
                "authorization: ***\nnext",
            ),
            (
                "{\"Authorization\": \"Bearer x y\"}",
                "{\"Authorization\": ***",
            ),
        ] {
            assert_eq!(without_logins(said), shown);
            let mut log = Log::new();
            log.push(said, false);
            let first = log.lines.lines().next().unwrap().text();
            assert_eq!(&first[9..], shown.lines().next().unwrap());
        }
    }

    #[test]
    fn taking_logins_out_takes_no_time() {
        for part in [
            "://:token=x&",
            "://:8/://:a",
            "://h:8/://:a",
            "://a@",
            "://a@/",
            "://a:b@/",
            "://a/",
            "authorization ",
            "://",
        ] {
            for end in ["", "@", " @", &format!("@{}", "x".repeat(200_000))] {
                let text = part.repeat(200_000 / part.len()) + end;
                let start = std::time::Instant::now();
                without_logins(&text);
                assert!(
                    start.elapsed().as_secs() < 2,
                    "{part} {:?}",
                    start.elapsed()
                );
            }
        }
    }

    #[test]
    fn a_login_that_is_cut_in_two_does_not_show() {
        // However much of it is left at the end.
        for secret in [10, 100, 3_000, 10_000] {
            let text = format!("see https://me:{}@host/x and more", "s".repeat(secret));
            for max in [8, 14, 16, 20, 60, 150, 5_000] {
                let start = clean_start(&text, max);
                assert!(start.len() <= max && !start.contains("me:"), "{start}");
                assert!(start.starts_with("see http"));
            }
        }
        assert_eq!(clean_start("https://host/x", 100), "https://host/x");
    }

    #[test]
    fn the_tab_and_its_command() {
        let mut f = Fixture::new(&["a.rs"]);
        f.open("a.rs");
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|_, tx| tx.focus(EDITOR, false));
        rt.frame(0.3);
        let keys = Mods::CTRL | Mods::CMD | Mods::SHIFT;
        press(&mut rt, Key::Command('u'), keys);
        assert!(rt.state.panel_open && rt.state.panel == Panel::Output);
        assert!(rt.state.terminals.is_empty() && within(&mut rt, VIEW));
        let x = |rt: &Runtime<Ide>, key: &str| rt.find(key).unwrap().0;
        assert!(x(&rt, "panel/tab-problems") < x(&rt, "panel/tab-output"));
        assert!(x(&rt, "panel/tab-output") < x(&rt, "panel/tab-terminal"));
        assert!(has(&rt, "output/channel-trigger") && has(&rt, "output/clear"));
        assert!(!has(&rt, "terminal/new"));
        let says = |rt: &Runtime<Ide>, said: &str| {
            let all = rt.elements();
            all.iter().any(|e| e.text.as_deref() == Some(said))
        };
        assert!(says(
            &rt,
            "Nothing has been written to Language Servers yet."
        ));

        // From inside the key closes it and gives the keyboard back; Escape gives only that back.
        press(&mut rt, Key::Command('u'), keys);
        assert!(!rt.state.panel_open);
        assert_eq!(place(&mut rt), Place::Editor);
        press(&mut rt, Key::Command('u'), keys);
        press(&mut rt, Key::Escape, Mods::NONE);
        assert!(rt.state.panel_open);
        assert_eq!(place(&mut rt), Place::Editor);
        // Open but without the keyboard, it gets that first.
        press(&mut rt, Key::Command('u'), keys);
        assert!(rt.state.panel_open && within(&mut rt, VIEW));
        // Text that comes does not take it away, nor does the last of it go.
        rt.update(|s, _| s.output.log(SERVERS).push("one", false));
        assert!(within(&mut rt, VIEW));
        click(&mut rt, "output/clear");
        assert!(within(&mut rt, VIEW));

        // The panel comes back with what it showed.
        click(&mut rt, "panel/close");
        assert!(!rt.state.panel_open);
        assert_eq!(place(&mut rt), Place::Editor);
        rt.update(|s, tx| run_command(s, "workbench.action.togglePanel", tx));
        assert!(rt.state.panel == Panel::Output && within(&mut rt, VIEW));
        click(&mut rt, "panel/tab-problems");
        assert!(rt.state.panel == Panel::Problems && !has(&rt, "output/clear"));
        click(&mut rt, "panel/tab-output");
        assert!(rt.state.panel == Panel::Output && within(&mut rt, VIEW));
        assert!(rt.state.terminals.is_empty());
    }

    #[test]
    fn channels_are_chosen_and_emptied_one_by_one() {
        let mut f = Fixture::new(&["a.rs"]);
        f.ide.output.log(SERVERS).push("of a server", false);
        f.ide.output.log(GIT).push("of git", false);
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|s, tx| run_command(s, "openide.panel.output", tx));
        rt.frame(0.3);
        let says = |rt: &Runtime<Ide>, said: &str| {
            let all = rt.elements();
            all.iter()
                .any(|e| e.text.as_deref().is_some_and(|t| t.contains(said)))
        };
        assert!(says(&rt, "of a server") && !says(&rt, "of git"));
        click(&mut rt, "output/channel-trigger");
        rt.frame(0.3);
        click(&mut rt, "output/channel-option-Git");
        assert!(within(&mut rt, VIEW));
        assert!(says(&rt, "of git") && !says(&rt, "of a server"));
        click(&mut rt, "output/clear");
        rt.frame(0.3);
        assert!(!says(&rt, "of git"));
        assert!(lines(&mut rt.state, GIT).is_empty());
        assert_eq!(rt.state.output.log(GIT).bytes, 0);
        assert_eq!(lines(&mut rt.state, SERVERS).len(), 1);
        // An open list goes with the view, and is not there again with it.
        click(&mut rt, "output/channel-trigger");
        rt.frame(0.3);
        assert!(has(&rt, "output/channel-option-Git"));
        rt.update(|s, tx| run_command(s, crate::problems::SHOW, tx));
        rt.frame(0.3);
        rt.update(|s, tx| run_command(s, SHOW, tx));
        rt.frame(0.3);
        assert!(!has(&rt, "output/channel-option-Git") && within(&mut rt, VIEW));
    }

    #[test]
    fn a_long_log_builds_only_what_shows_and_follows_its_end() {
        let mut f = Fixture::new(&["a.rs"]);
        for i in 0..MAX_LINES {
            f.ide.output.log(SERVERS).push(&format!("line {i}."), false);
        }
        f.ide.show_output(None);
        let mut rt = window(f.ide);
        rt.hooks.on_key_capture = Some(on_key);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        let shown = |rt: &Runtime<Ide>| -> Vec<String> {
            let all = rt.elements().into_iter().filter_map(|e| e.text);
            all.filter(|t| t.contains(" line ")).collect()
        };
        assert!(shown(&rt).last().unwrap().contains(" line 4999."));
        assert!(shown(&rt).len() < 200);
        rt.update(|s, _| s.output.log(SERVERS).push("line new.", false));
        rt.frame(0.3);
        assert!(shown(&rt).last().unwrap().ends_with("line new."));
        // Not once the user has scrolled up.
        press(&mut rt, Key::PageUp, Mods::NONE);
        rt.frame(1.0);
        press(&mut rt, Key::PageUp, Mods::NONE);
        rt.frame(1.0);
        let before = shown(&rt);
        assert!(
            !before.iter().any(|t| t.ends_with("line new.")),
            "{before:?}"
        );
        rt.update(|s, _| s.output.log(SERVERS).push("line newer.", false));
        rt.frame(0.3);
        assert_eq!(shown(&rt)[..5], before[..5]);
    }

    #[test]
    fn git_says_what_it_ran_and_why_it_failed() {
        let Some((dir, repo)) = repo() else { return };
        let write = |text| std::fs::write(dir.path().join("a.txt"), text).unwrap();
        write("one\n");
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "one"]);
        let cfg = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(cfg.path().join("config.json"));
        ide.open_folder(dir.path().to_owned());
        write("two\n");
        git(&repo, &["add", "."]);
        let run = |ide: &mut Ide, id| assert!(crate::commands::Commands::run(ide, id));
        run(&mut ide, "workbench.view.scm");
        poll_until(&mut ide, |s| s.scm.seen);
        let said = lines(&mut ide, GIT);
        let status = said.iter().find(|l| l.starts_with("> git status "));
        assert!(status.unwrap().ends_with(" ms]"), "{said:?}");
        // What only checks the settings of the repository is no command of the user's.
        assert!(!said.iter().any(|l| l.contains(" config ")), "{said:?}");

        hook(
            dir.path(),
            "pre-commit",
            "echo 'no way: https://me:secret@host/x' >&2; exit 1",
        );
        ide.scm.message = TextEdit::new("the message");
        run(&mut ide, "git.commit");
        poll_until(&mut ide, |s| s.notice.is_some());
        let said = lines(&mut ide, GIT);
        let at = said.iter().position(|l| l.contains(" commit ")).unwrap();
        assert!(said[at].ends_with("exit code 1]"), "{said:?}");
        assert_eq!(said[at + 1], "no way: https://host/x");
        let failed = ide
            .output
            .log(GIT)
            .lines
            .lines()
            .find(|l| l.text().contains("no way"));
        assert!(!failed.unwrap().is_plain());
        assert!(!said.iter().any(|l| l.contains("the message")));

        // The bars beside the lines ask with each edit.
        poll_until(&mut ide, |s| s.scm.busy.is_none());
        let head = ide.scm.head.clone();
        ide.open_file(&dir.path().canonicalize().unwrap().join("a.txt"));
        ide.tick(std::time::Instant::now());
        for _ in 0..50 {
            poll(&mut ide);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(ide.scm.head, head);
        let said = lines(&mut ide, GIT);
        assert!(!said.iter().any(|l| l.contains("cat-file")), "{said:?}");
    }

    #[test]
    fn a_server_is_heard() {
        let mut f = Fixture::new(&["a.rs"]);
        let says = |method: &str, kind, message| {
            json!({"jsonrpc": "2.0", "method": method,
                "params": {"type": kind, "message": message}})
        };
        let home = std::env::home_dir().unwrap().join("x");
        let send = json!([
            says("window/logMessage", 3, json!("loading\nmore \u{1b}[31m")),
            says("window/showMessage", 1, json!("broken")),
            says("window/logMessage", 2, json!(format!("odd {}", home.display()))),
            // Not a text, and no kind at all.
            says("window/logMessage", 3, json!([1])),
            {"jsonrpc": "2.0", "method": "window/logMessage", "params": {"message": "last"}},
        ]);
        f.ide
            .attach_fake("rs", json!({"send": send, "exit_on": "x/end"}));
        poll_until(&mut f.ide, |s| {
            s.output.channels[0].log.lines.line_count() >= 6
        });
        assert!(f.ide.lsp.clients[0].state == State::Ready);
        let said = lines(&mut f.ide, SERVERS);
        let odd = format!(
            "rust-analyzer: warning: odd ~{}x",
            std::path::MAIN_SEPARATOR
        );
        assert_eq!(said[0], "rust-analyzer: ready");
        assert_eq!(said[1], "rust-analyzer: loading");
        let second = f.ide.output.channels[0].log.lines.line(2);
        assert_eq!(second.unwrap().text(), "  more \u{241b}[31m");
        let expected = ["rust-analyzer: error: broken", &odd, "rust-analyzer: last"];
        assert_eq!(said[3..], expected);
        // It ends, and is started again.
        f.ide.lsp.clients[0].notify("x/end", serde_json::Value::Null);
        let has = |s: &Ide, said: &str| {
            let mut all = s.output.channels[0].log.lines.lines();
            all.any(|l| l.text().contains(said))
        };
        poll_until(&mut f.ide, |s| has(s, "rust-analyzer: stopped: It ended."));
        assert!(has(&f.ide, "rust-analyzer: starting"));
        // We end one.
        let mut f = Fixture::new(&["a.rs"]);
        f.ide.attach_fake("rs", json!({}));
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        f.ide.stop_servers(|_| true);
        let said = lines(&mut f.ide, SERVERS);
        assert_eq!(said, ["rust-analyzer: ready", "rust-analyzer: stopped"]);
    }

    #[test]
    fn a_chatty_server_adds_a_bounded_number_of_lines() {
        let mut f = Fixture::new(&["a.rs"]);
        let says = json!({"jsonrpc": "2.0", "method": "window/logMessage",
            "params": {"type": 3, "message": "a\n".repeat(4_096)}});
        f.ide.attach_fake("rs", json!({"send": vec![says; 400]}));
        let count = |ide: &mut Ide| {
            let lines = &ide.output.log(SERVERS).lines;
            lines.evicted_lines() as usize + lines.line_count()
        };
        let mut left_out = false;
        let start = std::time::Instant::now();
        while !left_out {
            assert!(start.elapsed().as_secs() < 10);
            let before = count(&mut f.ide);
            f.ide.pump_lsp();
            // `ready`, and what was left out.
            assert!(count(&mut f.ide) - before <= 1_000 + 2);
            left_out = lines(&mut f.ide, SERVERS)
                .iter()
                .any(|l| l.ends_with(" messages of language servers were left out."));
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let all = f.ide.output.log(SERVERS).lines.lines();
        let all: Vec<_> = all.map(|l| l.text().to_owned()).collect();
        // The first after `ready`: 50 lines, and one for the rest.
        assert!(all[1].ends_with(": a") && all[50] == "  a");
        assert_eq!(all[51], "  \u{2026}");
        assert!(all[52].ends_with(": a"));
    }
}
