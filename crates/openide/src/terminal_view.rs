//! The panel at the bottom: a tab for each terminal, and the active one's screen and input.

use std::path::Path;
use std::rc::Rc;

use rune::{
    Drag, El, GridRow, Ime, ImePurpose, Key, KeyEvent, Mods, Phase, Span, TextDecoration,
    TextStyle, Tx, WheelEvent, col, el, grid, row, text,
};
use rune_kit::shell::{TabItem, TabOrientation, TabStrip};
use rune_kit::{AnsiColor, AnsiPalette, IconButton, IconButtonVariant, Kit};
use rune_theme_opencode::icons;

use crate::app::{Effect, Ide, run_command};
use crate::terminal::{Color, Run, Terminal, encode_key, encode_paste};

/// The element that has the keyboard while the user types into a terminal.
pub const VIEW: &str = "terminal/view";
pub const KILL: &str = "workbench.action.terminal.kill";

/// A cell of the theme's monospace font, IBM Plex Mono: 0.6 wide and 1.3 high for each point of
/// size. That height lets box drawing join up.
const FONT: f32 = 13.0;
const CELL_W: f32 = FONT * 0.6;
const CELL_H: f32 = 17.0;
/// Rows for one notch of the mouse wheel.
const NOTCH: f32 = 3.0;

impl Ide {
    pub fn toggle_terminal(&mut self) {
        if self.panel_open {
            self.panel_open = false;
            self.focus_editor();
        } else if self.terminals.is_empty() {
            self.new_terminal();
        } else {
            self.panel_open = true;
            self.effects.push(Effect::Focus(VIEW));
        }
    }

    /// Starts the user's shell in the open folder. A terminal stays where it was started when
    /// another folder is opened.
    pub fn new_terminal(&mut self) {
        let cwd = self
            .folder
            .clone()
            .or_else(std::env::home_dir)
            .unwrap_or_default();
        let (cols, rows) = self.terminal_size;
        match Terminal::spawn(&cwd, cols, rows, self.wake_handle()) {
            Ok(terminal) => self.add_terminal(terminal),
            Err(e) => self.notice = Some(format!("Could not start a terminal: {e}")),
        }
    }

    pub fn add_terminal(&mut self, terminal: Terminal) {
        self.terminals.push(terminal);
        self.show_terminal(self.terminals.len() - 1);
    }

    fn show_terminal(&mut self, i: usize) {
        self.active_terminal = i;
        self.panel_open = true;
        self.effects.push(Effect::Focus(VIEW));
    }

    pub fn kill_terminal(&mut self) {
        self.close_terminal(self.active_terminal);
    }

    /// Ends the terminal and what runs in it. The panel closes with the last one.
    pub fn close_terminal(&mut self, i: usize) {
        if i >= self.terminals.len() {
            return;
        }
        let terminal = self.terminals.remove(i);
        // Killing takes a moment. If no thread can be had, this drops it here.
        std::thread::Builder::new()
            .spawn(move || drop(terminal))
            .ok();
        if self.active_terminal > i || self.active_terminal == self.terminals.len() {
            self.active_terminal = self.active_terminal.saturating_sub(1);
        }
        if self.terminals.is_empty() {
            self.panel_open = false;
            self.focus_editor();
        } else if self.panel_open {
            self.effects.push(Effect::Focus(VIEW));
        }
    }

    pub fn focus_editor(&mut self) {
        self.effects.push(match self.active {
            Some(_) => Effect::Focus("editor/code"),
            None => Effect::Blur,
        });
    }

    pub fn copy_terminal_selection(&mut self) {
        let selected = self.terminal().and_then(|t| t.selected());
        self.effects.extend(selected.map(Effect::Copy));
    }

    pub fn paste_into_terminal(&mut self) {
        let id = self.terminal().map(|t| t.id);
        self.effects.extend(id.map(Effect::PasteIntoTerminal));
    }

    /// The clipboard arrives later, so this names the terminal that was asked about.
    pub fn pasted(&mut self, id: u64, text: &str) {
        if let Some(t) = self.terminals.iter_mut().find(|t| t.id == id)
            && !text.is_empty()
        {
            let bytes = encode_paste(text, t.bracketed_paste());
            t.write(&bytes);
        }
    }

    fn terminal(&mut self) -> Option<&mut Terminal> {
        self.terminals.get_mut(self.active_terminal)
    }

    pub fn pump_terminals(&mut self) -> bool {
        // Not `any`: each has to be asked, or it does not wake the window again.
        let changed = self.terminals.iter().filter(|t| t.take_changed()).count();
        changed > 0 && self.panel_open
    }

    /// Opens a file named in the output, as the user would. False if there is no such file.
    fn open_terminal_link(&mut self, path: &str, line: Option<u32>) -> bool {
        let started_in = self.terminal().map(|t| t.cwd.clone());
        let bases = started_in.into_iter().chain(self.folder.clone());
        let Some(file) = bases.map(|b| b.join(path)).find(|p| p.is_file()) else {
            return false;
        };
        self.open_for_user(&file);
        if self.notice.is_none()
            && let Some(line) = line
        {
            self.go_to(line as usize, 1);
        }
        true
    }

    fn terminal_drag(&mut self, d: &Drag) {
        let at = cell(d.x, d.y);
        let right = (d.x / CELL_W).fract() > 0.5;
        let Some(t) = self.terminal() else { return };
        match d.phase {
            Phase::Down => t.select(at, right, d.clicks),
            Phase::Move => t.select_to(at, right),
            Phase::Up => {
                let click = d.clicks == 1 && !d.cancelled() && t.selected().is_none();
                if click && let Some((path, line)) = t.link_at(at.0, at.1) {
                    self.open_terminal_link(&path, line);
                }
            }
        }
    }

    fn terminal_wheel(&mut self, w: WheelEvent) {
        let rows = w.ticks.map_or(w.dy / CELL_H, |n| n * NOTCH) + self.wheel_rest;
        self.wheel_rest = rows.fract();
        let (col, row) = cell(w.x, w.y);
        if let Some(t) = self.terminal()
            && rows.trunc() != 0.0
        {
            t.wheel(rows as i32, col, row);
        }
    }
}

fn cell(x: f32, y: f32) -> (u16, u16) {
    // Casting takes anything outside to the nearest number there is.
    ((x / CELL_W) as u16, (y / CELL_H) as u16)
}

/// Text from an input method. Plain typing arrives as keys.
pub fn on_ime(s: &mut Ide, ime: &Ime, tx: &mut Tx) -> bool {
    if !tx.focus_within(VIEW) {
        return false;
    }
    if let (Ime::Commit(text), Some(t)) = (ime, s.terminal()) {
        t.write(text.as_bytes());
    }
    matches!(ime, Ime::Commit(_) | Ime::Preedit(..))
}

fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(t) = s.terminal() else { return false };
    if t.exited() {
        run_command(s, KILL, tx);
        return true;
    }
    let bytes = key_bytes(ev, t.app_cursor());
    if let Some(bytes) = &bytes {
        t.write(bytes);
    }
    bytes.is_some()
}

fn key_bytes(ev: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let Mods { shift, alt, .. } = ev.mods;
    let ctrl = ev.mods.ctrl || ev.mods.cmd && !cfg!(target_os = "macos");
    if ev.mods.logo {
        return None;
    }
    let function;
    let typed;
    let name = match &ev.key {
        // Both held is AltGr: the text is what the layout makes of it.
        Key::Text(t) if ctrl == alt => return Some(t.clone().into_bytes()),
        Key::Text(t) => t,
        Key::Command(c) => {
            typed = c.to_string();
            &typed
        }
        Key::Function(n) => {
            function = format!("f{n}");
            &function
        }
        Key::Enter => "enter",
        Key::Backspace => "backspace",
        Key::Delete => "delete",
        Key::Left => "left",
        Key::Right => "right",
        Key::Up => "up",
        Key::Down => "down",
        Key::Home => "home",
        Key::End => "end",
        Key::PageUp => "pageup",
        Key::PageDown => "pagedown",
        Key::Insert => "insert",
        Key::Escape => "escape",
        Key::Tab => "tab",
        _ => return None,
    };
    encode_key(name, ctrl, alt, shift, app_cursor)
}

/// `strip_width` is what `terminal/tabs` measured last frame.
pub fn view(s: &Ide, strip_width: Option<f32>, k: &Kit) -> El {
    let Some(terminal) = s.terminals.get(s.active_terminal) else {
        return el();
    };
    if !s.panel_open {
        return el();
    }
    let screen = terminal.screen();
    let palette = AnsiPalette::from_kit(k);
    let cols = screen.rows[0].iter().map(|r| r.cols).sum();
    let cursor = screen.cursor.filter(|_| !terminal.exited());
    let rows = screen.rows.iter().enumerate().map(|(i, runs)| {
        let cursor = cursor.filter(|c| usize::from(c.1) == i).map(|c| c.0);
        Rc::new(grid_row(runs, cursor, s.terminal_focused, &palette, k))
    });
    let mut cells = grid(cols, CELL_W, CELL_H, rows.collect()).key("terminal/screen");
    if rune::is_headless() {
        // A screen reader reads the grid itself, but the tree a headless run writes leaves it out.
        let line = |r: &Vec<Run>| r.iter().map(|r| r.text.as_str()).collect::<String>();
        let lines: Vec<_> = screen.rows.iter().map(line).collect();
        cells = cells.label(lines.join("\n"));
    }
    if let Some((col, row)) = cursor {
        cells = cells.grid_caret(col, row);
        if s.terminal_focused {
            cells = cells.ime_cursor().ime_purpose(ImePurpose::Terminal);
        }
    }
    let body = col()
        .key(VIEW)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .clip_y()
        .label("Terminal")
        .focusable(true)
        .no_focus_ring()
        .on_focus_change(|s: &mut Ide, on, _| s.terminal_focused = on)
        .on_key(on_key)
        .on_drag(|s: &mut Ide, d, tx| {
            s.terminal_drag(d);
            s.run_effects(tx);
        })
        .on_wheel(|s: &mut Ide, w, _| {
            s.terminal_wheel(w);
            true
        })
        .on_layout(|s: &mut Ide, [_, _, w, h]| {
            s.terminal_size = cell(w, h);
            for t in &mut s.terminals {
                t.resize(s.terminal_size.0, s.terminal_size.1);
            }
        })
        .child(cells);
    let mut panel = col()
        .key("terminal/panel")
        .w_full()
        .h_full()
        .min_h(0.0)
        .fill(k.c.bg_base)
        .child(header(s, strip_width, k))
        .child(
            col()
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .px(12.0)
                .pb(6.0)
                .child(body),
        );
    if terminal.exited() {
        let note = text("[process exited] Press any key to close it.")
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .key("terminal/exited");
        panel = panel.child(row().w_full().px(12.0).pb(6.0).child(note));
    }
    panel
}

fn header(s: &Ide, width: Option<f32>, k: &Kit) -> El {
    let button = |icon, key, id: &'static str| {
        IconButton::new(icon)
            .variant(IconButtonVariant::GhostMuted)
            .label(s.commands.title(id))
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .key(key)
    };
    // No file is named like these ids: the editor's tabs have the same kind of key.
    let id = |t: &Terminal| format!("terminal:{}", t.id);
    let index = move |s: &Ide, tab: &str| s.terminals.iter().position(|t| id(t) == tab);
    let active = s.terminals.get(s.active_terminal).map(id);
    let tabs = s
        .terminals
        .iter()
        .map(|t| TabItem::new(id(t), tab_name(&t.title())).icon(&icons::TERMINAL));
    let strip = TabStrip::new("terminal/tabs", TabOrientation::Horizontal)
        .tabs(tabs)
        .active(active.as_deref())
        .viewport_width(width)
        .label("Terminals")
        .on_select(move |s: &mut Ide, tab, tx| {
            if let Some(i) = index(s, tab) {
                s.show_terminal(i);
                s.run_effects(tx);
            }
        })
        .on_close(move |s: &mut Ide, tab, tx| {
            if let Some(i) = index(s, tab) {
                s.close_terminal(i);
                s.run_effects(tx);
            }
        })
        .build(k);
    row()
        .w_full()
        .h(36.0)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .child(row().grow(1.0).min_w(0.0).child(strip))
        .child(button(
            &icons::PLUS,
            "terminal/new",
            "workbench.action.terminal.new",
        ))
        .child(button(&icons::TRASH, "terminal/kill", KILL))
}

/// Shells put their own path or the current folder in the title: the last part says enough.
fn tab_name(title: &str) -> String {
    let last = Path::new(title.trim()).file_name();
    last.map_or_else(|| "Terminal".into(), |n| n.to_string_lossy().into_owned())
}

/// `cursor` is the column of the cursor, if it is in this row.
fn grid_row(
    runs: &[Run],
    cursor: Option<u16>,
    focused: bool,
    palette: &AnsiPalette,
    k: &Kit,
) -> GridRow {
    let resolve = |c: Color| {
        palette.resolve(match c {
            Color::Indexed(i) => AnsiColor::Indexed(i),
            Color::Rgb(r, g, b) => AnsiColor::Rgb(r, g, b),
        })
    };
    let style = TextStyle::new(FONT, 400.0).mono().lh(CELL_H);
    let (mut line, mut spans, mut strikes) = (String::new(), Vec::new(), Vec::new());
    let (mut fills, mut cells) = (Vec::new(), Vec::new());
    let mut col = 0;
    for run in runs {
        let mut fg = run.fg.map_or(palette.default_fg, resolve);
        let mut bg = run.bg.map(resolve);
        if run.inverse {
            (fg, bg) = (bg.unwrap_or(palette.default_bg), Some(fg));
        }
        if run.dim {
            fg = fg.alpha(fg.a * palette.dim_alpha);
        }
        let end = col + run.cols;
        fills.extend(bg.map(|c| (col, end, c)));
        if run.selected {
            fills.push((col, end, k.c.text_accent.alpha(0.3)));
        }
        if cursor == Some(col) {
            if focused {
                fills.push((col, end, palette.default_fg));
                fg = palette.default_bg;
            } else {
                fills.push((col, end, palette.default_fg.alpha(0.3)));
            }
        }
        let styled = |start: usize| {
            let mut span = Span::new(start, start + run.text.len()).color(fg);
            if run.bold {
                span = span.bold();
            }
            if run.italic {
                span = span.italic();
            }
            if run.underline {
                span = span.underline(fg);
            }
            span
        };
        if run.alone {
            cells.push((col, run, styled(0), fg));
            line.extend(std::iter::repeat_n(' ', run.cols.into()));
        } else {
            let start = line.len();
            line.push_str(&run.text);
            spans.push(styled(start));
            if run.strikeout {
                strikes.push(TextDecoration::strikethrough(start..line.len()));
            }
        }
        col = end;
    }
    let mut row = GridRow::new(line, spans, style)
        .byte_order(true)
        .text_decorations(strikes);
    for (start, end, color) in fills {
        row = row.fill(start, end, color);
    }
    for (col, run, span, fg) in cells {
        if run.text != " " || run.underline {
            row = row.cell_rich(col, run.cols, run.text.clone(), vec![span], style, fg);
        }
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Commands, stays_with_app};
    use std::ffi::OsStr;

    fn key(key: Key, mods: Mods) -> KeyEvent {
        KeyEvent { key, mods }
    }

    #[test]
    fn keys_go_to_the_program_except_a_few() {
        let c = Commands::default_set();
        let app = |keys: &str, in_terminal| {
            let id = c
                .for_keys(keys)
                .unwrap_or_else(|| panic!("{keys} is not bound"));
            stays_with_app(id, in_terminal)
        };
        for keys in [
            "mod+w", "mod+b", "mod+o", "mod+s", "mod+p", "mod+k", "mod+f", "mod+g", "f3",
        ] {
            assert!(!app(keys, true), "{keys}");
            assert!(app(keys, false), "{keys}");
        }
        for keys in ["mod+`", "mod+1"] {
            assert!(app(keys, true) && app(keys, false), "{keys}");
        }
        // Elsewhere these belong to whatever has the keyboard.
        for keys in ["mod+shift+c", "mod+shift+v"] {
            assert!(app(keys, true) && !app(keys, false), "{keys}");
        }
        let ctrl = Mods::CTRL | Mods::CMD;
        for (c, byte) in [('c', 3), ('w', 23), ('b', 2), ('v', 22)] {
            assert_eq!(
                key_bytes(&key(Key::Command(c), ctrl), false),
                Some(vec![byte])
            );
        }
        let alt_gr = ctrl | Mods::ALT;
        assert_eq!(
            key_bytes(&key(Key::Text("@".into()), alt_gr), false).unwrap(),
            b"@"
        );
        assert_eq!(
            key_bytes(&key(Key::Text("d".into()), Mods::ALT), false).unwrap(),
            b"\x1bd"
        );
        assert_eq!(
            key_bytes(&key(Key::Escape, Mods::NONE), false).unwrap(),
            b"\x1b"
        );
    }

    fn start(ide: &mut Ide, dir: &Path) {
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let t = Terminal::spawn_program(OsStr::new(program), &[], dir, 80, 24, ide.wake_handle());
        ide.add_terminal(t.unwrap());
    }

    #[test]
    fn terminals_open_close_and_share_the_panel() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        for _ in 0..3 {
            start(&mut ide, dir.path());
        }
        assert!(ide.panel_open && ide.active_terminal == 2);
        let ids: Vec<_> = ide.terminals.iter().map(|t| t.id).collect();
        ide.close_terminal(0);
        assert_eq!(ide.terminals[ide.active_terminal].id, ids[2]);
        assert!(Commands::run(&mut ide, KILL));
        assert_eq!(ide.terminals[ide.active_terminal].id, ids[1]);

        ide.effects.clear();
        let toggle = "workbench.action.terminal.toggleTerminal";
        assert!(Commands::run(&mut ide, toggle));
        assert!(!ide.panel_open && ide.effects == [Effect::Blur]);
        assert!(Commands::run(&mut ide, toggle));
        assert!(ide.panel_open && ide.effects.last() == Some(&Effect::Focus(VIEW)));
        assert_eq!(ide.terminals.len(), 1);
        assert!(Commands::run(&mut ide, KILL));
        assert!(ide.terminals.is_empty() && !ide.panel_open);
        assert!(Commands::run(&mut ide, KILL));
    }

    #[test]
    fn a_named_file_opens_at_its_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\n").unwrap();
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        start(&mut ide, dir.path());
        assert!(!ide.open_terminal_link("missing.txt", Some(1)));
        assert!(ide.docs.is_empty() && ide.notice.is_none());
        assert!(ide.open_terminal_link("a.txt", Some(2)));
        assert_eq!(ide.docs[0].text.focus, 4);
    }

    #[test]
    fn titles_are_shortened() {
        for (title, name) in [("", "Terminal"), ("/", "Terminal"), ("vim", "vim")] {
            assert_eq!(tab_name(title), name);
        }
    }
}
