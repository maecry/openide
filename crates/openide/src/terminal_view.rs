//! The panel at the bottom: a tab for each terminal, and the active one's screen and input.

use std::path::Path;
use std::rc::Rc;

use rune::{
    Drag, El, GridRow, Ime, ImePurpose, Key, KeyEvent, Mods, Phase, Span, TextDecoration,
    TextStyle, Tx, WheelEvent, col, el, grid, row, text,
};
use rune_kit::shell::{TabItem, TabOrientation, TabOverflow, TabStrip};
use rune_kit::{
    AnsiColor, AnsiPalette, Badge, Button, ButtonVariant, ControlSize, Dialog, IconButton,
    IconButtonVariant, Kit,
};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, FIELDS, Ide, Panel, run_command};
use crate::editor::leaves_keyboard;
use crate::output;
use crate::problems;
use crate::terminal::{
    Color, Paste, Run, Terminal, Theme, check_paste, encode_key, encode_paste, mark_agreed_paste,
};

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
/// Characters of a paste that the question about it shows.
const SHOWN: usize = 20_000;

impl Ide {
    pub fn toggle_terminal(&mut self) {
        if self.panel_open && self.panel == Panel::Terminal {
            self.close_panel();
        } else {
            self.show_terminals();
        }
    }

    /// Shows the terminals in the panel, and starts one if there is none.
    pub fn show_terminals(&mut self) {
        if self.terminals.is_empty() {
            self.new_terminal();
        } else {
            self.show_terminal(self.active_terminal);
        }
    }

    /// Closes the panel, or opens it with what it showed last.
    pub fn toggle_panel(&mut self) {
        if self.panel_open {
            self.close_panel();
        } else {
            match self.panel {
                Panel::Problems => self.show_problems(),
                Panel::Output => self.show_output(None),
                Panel::Terminal => self.show_terminals(),
            }
        }
    }

    pub fn close_panel(&mut self) {
        self.panel_open = false;
        // Elsewhere it stays, with a name being typed in the tree.
        if (in_panel(self.keyboard) || self.keyboard == EDITOR) && !FIELDS.contains(&self.back) {
            self.focus_editor();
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
        self.panel = Panel::Terminal;
        self.panel_open = true;
        self.effects.push(Effect::Focus(VIEW));
    }

    /// A strip that is too narrow for all does not do this for a tab that no click chose.
    pub fn show_terminal_tab(&self, tx: &mut Tx) {
        if let Some(t) = self.terminals.get(self.active_terminal) {
            tx.scroll_into_view_in("terminal/tabs-scroll", format!("t-{}", tab_id(t)));
        }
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
        if self.panel != Panel::Terminal {
            // The panel has something else to show, and the keyboard is not in it for this one.
        } else if self.terminals.is_empty() {
            self.close_panel();
        } else if self.panel_open {
            self.effects.push(Effect::Focus(VIEW));
        }
    }

    /// Without a document nothing gets the keyboard.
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
        if let Some(t) = self.terminals.iter().find(|t| t.id == id) {
            let bracketed = t.bracketed_paste();
            // Looking for one takes a moment.
            let has_child = bracketed && t.has_child();
            self.send_or_ask(id, check_paste(text, bracketed, has_child));
        }
    }

    /// Text from an input method is typed, so no program is told that it was pasted.
    fn composed(&mut self, text: &str) {
        let Some(t) = self.terminal() else { return };
        let id = t.id;
        let typed = match text {
            "\n" | "\r" | "\r\n" => Paste::Send(b"\r".to_vec()),
            _ => check_paste(text, false, false),
        };
        self.send_or_ask(id, typed);
    }

    fn send_or_ask(&mut self, id: u64, paste: Paste) {
        if let Some(t) = self.terminals.iter_mut().find(|t| t.id == id)
            && t.asked_paste.is_none()
            && !t.exited()
        {
            match paste {
                Paste::Send(bytes) => t.write(&bytes),
                Paste::Ask(text) => {
                    t.asked_paste = Some(text);
                    self.effects.push(Effect::Focus("terminal/paste-cancel"));
                }
            }
        }
    }

    fn answer_paste(&mut self, send: bool) {
        if let Some(t) = self.terminal()
            && let Some(text) = t.asked_paste.take()
            && send
        {
            // Asked again: the program may be another one by now.
            let bytes = encode_paste(&text, mark_agreed_paste(t.bracketed_paste(), t.reader()));
            t.write(&bytes);
        }
        self.effects.push(Effect::Focus(VIEW));
    }

    fn terminal(&mut self) -> Option<&mut Terminal> {
        self.terminals.get_mut(self.active_terminal)
    }

    pub fn pump_terminals(&mut self) -> bool {
        // Not `any`: each has to be asked, or it does not wake the window again.
        let changed = self.terminals.iter().filter(|t| t.take_changed()).count();
        if self
            .terminals
            .iter_mut()
            .filter_map(|t| t.take_lost().then_some(()))
            .count()
            > 0
        {
            self.notice = Some(
                "The program in the terminal does not read its input. Some of it was lost.".into(),
            );
            return true;
        }
        changed > 0 && self.panel_open && self.panel == Panel::Terminal
    }

    /// Opens a file named in the output, as the user would. False if there is no such file.
    fn open_terminal_link(&mut self, path: &str, line: Option<u32>) -> bool {
        let started_in = self.terminal().map(|t| t.cwd.clone());
        let bases = started_in.into_iter().chain(self.folder.clone());
        let Some(file) = bases.map(|b| b.join(path)).find(|p| p.is_file()) else {
            return false;
        };
        if self.preview_for_user(&file)
            && let Some(line) = line
        {
            self.go_to(line as usize, 1);
        }
        true
    }

    /// Selects. A click with Ctrl opens the file named there: what a program prints is not to be
    /// opened by a click that only gives the terminal the keyboard.
    fn terminal_drag(&mut self, d: &Drag, ctrl: bool) {
        let at = cell(d.x, d.y);
        let right = (d.x / CELL_W).fract() > 0.5;
        let Some(t) = self.terminal() else { return };
        match d.phase {
            Phase::Down => t.select(at, right, d.clicks),
            Phase::Move => t.select_to(at, right),
            Phase::Up => {
                let click = ctrl && d.clicks == 1 && !d.cancelled() && t.selected().is_none();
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
    if s.chord_ime(ime) {
        return true;
    }
    // As a key does.
    s.ext.pressed = None;
    if !tx.focus_within(VIEW) || s.terminal().is_none_or(|t| t.asked_paste.is_some()) {
        return false;
    }
    if let Ime::Commit(text) = ime {
        s.composed(text);
    }
    matches!(ime, Ime::Commit(_) | Ime::Preedit(..))
}

fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(t) = s.terminal() else { return false };
    if t.asked_paste.is_some() {
        return false;
    }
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

/// Whether this element is one of the panel's views.
pub fn in_panel(key: &str) -> bool {
    [VIEW, problems::TREE, problems::NONE, output::VIEW].contains(&key)
}

/// The panel, with the view that it shows. `strip_width` is what `terminal/tabs` measured last frame.
pub fn view(s: &Ide, strip_width: Option<f32>, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let palette = AnsiPalette::from_kit(k);
    let theme = theme(&palette);
    for t in &s.terminals {
        t.set_theme(theme);
    }
    if !s.panel_open {
        return el();
    }
    let body = match s.panel {
        Panel::Problems => vec![problems::view(s, k)],
        Panel::Output => vec![output::view(s, k)],
        Panel::Terminal => match s.terminals.get(s.active_terminal) {
            Some(terminal) => terminal_body(s, terminal, &palette, k),
            None => return el(),
        },
    };
    col()
        .key("terminal/panel")
        .w_full()
        .h_full()
        .min_h(0.0)
        // The header needs more room than a narrow window has for it.
        .clip_x()
        .fill(k.c.bg_base)
        .child(header(s, strip_width, k, layer))
        .children(body)
}

fn terminal_body(s: &Ide, terminal: &Terminal, palette: &AnsiPalette, k: &Kit) -> Vec<El> {
    let screen = terminal.screen();
    let cols = screen.rows[0].iter().map(|r| r.cols).sum();
    let cursor = screen.cursor.filter(|_| !terminal.exited());
    let rows = screen.rows.iter().enumerate().map(|(i, runs)| {
        let cursor = cursor.filter(|c| usize::from(c.1) == i).map(|c| c.0);
        Rc::new(grid_row(runs, cursor, s.terminal_focused, palette, k))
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
    let mut body = col()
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
            let mods = tx.mods();
            s.terminal_drag(d, mods.ctrl || mods.cmd);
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
    if let Some(text) = &terminal.asked_paste {
        let mut layer = Vec::new();
        ask_paste(text, k, &mut layer);
        // Owned by the terminal, so that the app's shortcuts stay off as they are in it.
        body = layer
            .into_iter()
            .fold(body, |body, el| body.portal("window", el));
    }
    let body = col()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(6.0)
        .child(body);
    let mut parts = vec![body];
    if terminal.exited() {
        let note = text("[process exited] Press any key to close it.")
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .key("terminal/exited");
        parts.push(row().w_full().px(12.0).pb(6.0).child(note));
    }
    parts
}

fn what_runs(pasted: &str) -> String {
    let lines = match pasted.matches('\n').count() {
        1 => "1 line".to_owned(),
        n => format!("{n} lines"),
    };
    if pasted.ends_with('\n') {
        format!("{lines} may run.")
    } else {
        format!("{lines} may run, and the last one would wait for Enter.")
    }
}

/// Asks before a paste that a program would take as several commands.
fn ask_paste(pasted: &str, k: &Kit, layer: &mut Vec<El>) {
    let button = |label, variant, key: &'static str, send| {
        Button::new(label)
            .variant(variant)
            .on_press(move |s: &mut Ide| s.answer_paste(send))
            .build(k)
            .key(key)
    };
    let shown = &pasted[..pasted.floor_char_boundary(SHOWN)];
    let mut about = format!(
        "The program in the terminal takes each line end as Enter. {}",
        what_runs(pasted)
    );
    if shown.len() < pasted.len() {
        about += &format!(
            " Only the start is shown: {} more characters follow.",
            pasted[shown.len()..].chars().count()
        );
    }
    Dialog::new("terminal/paste", "Paste several lines?")
        .description(about)
        .fit()
        .width(560.0)
        .open(true)
        .body_padded(true)
        .body_scrollable(true)
        .child(
            text(visible(shown))
                .font(TextStyle::new(FONT, 400.0).mono().lh(CELL_H))
                .color(k.c.text_base)
                // Nothing may stick out of sight.
                .wrap_anywhere()
                .w_full()
                .key("terminal/paste-text"),
        )
        .on_close(|s: &mut Ide| s.answer_paste(false))
        .footer(
            row()
                .gap(8.0)
                .child(button(
                    "Cancel",
                    ButtonVariant::Neutral,
                    "terminal/paste-cancel",
                    false,
                ))
                .child(button(
                    "Paste",
                    ButtonVariant::Contrast,
                    "terminal/paste-send",
                    true,
                )),
        )
        .build(k, layer);
}

fn theme(palette: &AnsiPalette) -> Theme {
    let rgb = |c: rune::Color| {
        let hex = u32::from_str_radix(&c.hex()[1..7], 16).unwrap_or_default();
        let [_, r, g, b] = hex.to_be_bytes();
        [r, g, b]
    };
    Theme {
        fg: rgb(palette.default_fg),
        bg: rgb(palette.default_bg),
        ansi: palette.colors.map(rgb),
    }
}

/// The panel's tabs, and what its view needs.
fn header(s: &Ide, width: Option<f32>, k: &'static Kit, layer: &mut Vec<El>) -> El {
    let button = |icon, key, id: &'static str, label: &'static str| {
        IconButton::new(icon)
            .variant(IconButtonVariant::GhostMuted)
            .label(label)
            .help(label)
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .key(key)
            .keyboard_focus_only()
            // Else a name being typed in the tree is taken before the command runs.
            .preserve_focus_on_press(true)
    };
    let index = move |s: &Ide, tab: &str| s.terminals.iter().position(|t| tab_id(t) == tab);
    let active = s.terminals.get(s.active_terminal).map(tab_id);
    let tabs = s
        .terminals
        .iter()
        // Else a name being typed in the tree is taken before the terminal shows.
        .map(|t| {
            let tab = TabItem::new(tab_id(t), tab_name(&t.title())).icon(&icons::TERMINAL);
            tab.decorate(|mut tab, _| {
                leaves_keyboard(&mut tab, "pill");
                tab
            })
        });
    let strip = TabStrip::new("terminal/tabs", TabOrientation::Horizontal)
        .tabs(tabs)
        .active(active.as_deref())
        .viewport_width(width)
        // As wide as the name.
        .overflow(TabOverflow::Scroll { fade_width: 16.0 })
        .fill(k.c.bg_base)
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
        .build(k)
        .preserve_focus_on_press(true);
    // In VS Code's order.
    let views = [
        (
            Panel::Problems,
            "panel/tab-problems",
            "PROBLEMS",
            "openide.panel.problems",
        ),
        (
            Panel::Output,
            "panel/tab-output",
            "OUTPUT",
            "openide.panel.output",
        ),
        (
            Panel::Terminal,
            "panel/tab-terminal",
            "TERMINAL",
            "openide.panel.terminal",
        ),
    ];
    // In a narrow panel their names give way to the list of channels, which cannot be opened without room.
    let gives_way = |el: El| match s.panel {
        Panel::Output => el.shrink().min_w(0.0),
        _ => el,
    };
    let views = views.map(|(view, key, name, id)| {
        let shown = s.panel == view;
        let ink = if shown { k.c.text_base } else { k.c.text_muted };
        let line = el().key("panel-line").h(1.0).fill(k.c.text_accent);
        let line = line.pin(Some(0.0), None, Some(0.0), Some(0.0));
        let badge = (view == Panel::Problems && !s.problems.tree.is_empty()).then(|| {
            let n = Badge::new(s.problems.listed().to_string()).build(k);
            n.key("panel/problems-count")
        });
        let button = Button::new(name)
            .label_with(move |_, _| {
                let name = text(name).font(k.ty.small).color(ink);
                name.truncate().shrink().min_w(0.0)
            })
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::Small)
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .key(key)
            .keyboard_focus_only()
            .preserve_focus_on_press(true)
            .children(badge);
        let tab = row().h_full().center_y().child(gives_way(button));
        gives_way(tab).children(shown.then_some(line))
    });
    let terminals = s.panel == Panel::Terminal;
    // One is no list.
    let strip = (terminals && s.terminals.len() > 1).then_some(strip);
    let buttons = terminals.then(|| {
        [
            button(
                &icons::PLUS,
                "terminal/new",
                "workbench.action.terminal.new",
                "New Terminal",
            ),
            button(&icons::TRASH, "terminal/kill", KILL, "Kill Terminal"),
        ]
    });
    let output = (s.panel == Panel::Output).then(|| {
        let clear = button(&icons::TRASH, "output/clear", output::CLEAR, "Clear Output");
        [output::picker(s, k, layer), clear]
    });
    row()
        .w_full()
        .h(35.0)
        .px(6.0)
        .gap(4.0)
        .center_y()
        .children(views)
        .child(row().grow(1.0).min_w(0.0).clip_x().children(strip))
        .children(buttons.into_iter().flatten())
        .children(output.into_iter().flatten())
        .child(button(
            &icons::XMARK_SMALL,
            "panel/close",
            "workbench.action.closePanel",
            "Close Panel",
        ))
}

/// No file is named like this: the editor's tabs have the same kind of key.
fn tab_id(t: &Terminal) -> String {
    format!("terminal:{}", t.id)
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
    use crate::commands::{Commands, Place, applies};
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
            applies(
                id,
                if in_terminal {
                    Place::Terminal
                } else {
                    Place::Editor
                },
            )
        };
        for keys in [
            "mod+w", "mod+o", "mod+s", "mod+n", "mod+f", "mod+g", "mod+i", "f3", "alt+z",
        ] {
            assert!(!app(keys, true), "{keys}");
            assert!(app(keys, false), "{keys}");
        }
        for keys in [
            "mod+`",
            "mod+1",
            "mod+2",
            "mod+b",
            "mod+p",
            "mod+j",
            "f1",
            "mod+shift+p",
            "mod+shift+`",
            "mod+shift+e",
            "mod+shift+f",
            "mod+shift+g",
            "mod+tab",
            "mod+pageup",
            "mod+pagedown",
        ] {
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
    fn a_terminals_tab_is_as_wide_as_its_name() {
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        for _ in 0..2 {
            start(&mut f.ide, f.dir.path());
        }
        let mut rt = crate::testing::window(f.ide);
        rt.frame(0.3);
        let id = format!("t-terminal:{}", rt.state.terminals[0].id);
        let all = rt.elements();
        let tab = all.iter().find(|e| e.key.as_deref() == Some(&id)).unwrap();
        assert!(tab.rect[2] < 150.0, "{:?}", tab.rect);
        // The one in front is in sight, however many there are.
        for _ in 0..8 {
            rt.update(|s, tx| {
                start(s, f.dir.path());
                s.run_effects(tx);
            });
            rt.frame(0.3);
        }
        rt.frame(0.5);
        let last = format!("t-terminal:{}", rt.state.terminals[9].id);
        let all = rt.elements();
        let rect = |key: &str| {
            all.iter()
                .find(|e| e.key.as_deref() == Some(key))
                .unwrap()
                .rect
        };
        let (tab, strip) = (rect(&last), rect("terminal/tabs"));
        assert!(
            tab[0] + tab[2] <= strip[0] + strip[2] + 1.0,
            "{tab:?} {strip:?}"
        );
    }

    #[test]
    fn closing_the_panel_leaves_the_keyboard_unless_it_is_in_it() {
        use crate::testing::{click, place, window};
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        f.open("a.txt");
        start(&mut f.ide, f.dir.path());
        f.ide.effects.clear();
        let mut rt = window(f.ide);
        for (from, to) in [
            ("agent/input", "agent/input"),
            ("explorer/tree", "explorer/tree"),
            ("editor/code", "editor/code"),
            (VIEW, "editor/code"),
        ] {
            rt.update(|s, _| s.panel_open = true);
            rt.frame(0.3);
            rt.update(|_, tx| tx.focus(from, false));
            rt.frame(0.3);
            click(&mut rt, "panel/close");
            assert!(!rt.state.panel_open);
            place(&mut rt);
            rt.update(|_, tx| assert!(tx.focus_within(to), "{from}"));
        }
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
    fn closing_the_panel_leaves_a_field_the_keyboard() {
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        f.open("a.txt");
        f.ide.side = crate::app::Side::Search;
        start(&mut f.ide, f.dir.path());
        let mut rt = crate::testing::live_window(f.ide);
        let toggle = "workbench.action.terminal.toggleTerminal";
        for (field, id) in [
            ("search/include", toggle),
            ("agent/input", toggle),
            ("search/exclude", KILL),
            ("agent/input", KILL),
        ] {
            if rt.state.terminals.is_empty() {
                let dir = f.dir.path().to_owned();
                rt.update(move |s, _| start(s, &dir));
            }
            rt.update(|s, _| s.panel_open = true);
            rt.frame(0.3);
            rt.update(move |_, tx| tx.focus(field, false));
            rt.frame(0.3);
            rt.update(move |s, tx| run_command(s, id, tx));
            rt.frame(0.3);
            assert!(!rt.state.panel_open, "{field} {id}");
            rt.update(move |_, tx| assert!(tx.focus_within(field), "{field} {id}"));
        }
    }

    #[test]
    fn a_terminals_tab_takes_no_half_typed_name() {
        let mut f = crate::testing::Fixture::new(&["a.txt"]);
        for _ in 0..2 {
            start(&mut f.ide, f.dir.path());
        }
        let tab = format!("t-{}", tab_id(&f.ide.terminals[0]));
        f.ide.effects.clear();
        assert!(Commands::run(&mut f.ide, "explorer.newFile"));
        let mut rt = crate::testing::window(f.ide);
        rt.hooks.on_key_capture = Some(crate::app::on_key);
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.3);
        let (key, mods) = (Key::Text("half".into()), Mods::NONE);
        rt.key(KeyEvent { key, mods });
        rt.frame(0.3);
        assert!(rt.state.files.editing().is_some());
        crate::testing::click(&mut rt, &tab);
        rt.frame(0.3);
        assert_eq!(
            (rt.state.active_terminal, rt.state.files.editing()),
            (0, None)
        );
        assert!(!f.dir.path().join("work/half").exists());
    }

    #[test]
    fn several_lines_are_pasted_only_after_a_yes() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        start(&mut ide, dir.path());
        let id = ide.terminals[0].id;
        let shows = |ide: &Ide, what: &str| {
            let rows = ide.terminals[0].screen().rows;
            let line = |r: &Vec<Run>| r.iter().map(|r| r.text.as_str()).collect::<String>();
            rows.iter().any(|r| line(r).contains(what))
        };
        // The programs print the word in one piece, the typed lines do not have it so.
        let cut = if cfg!(windows) { "^-" } else { "\\-" };
        let lines = |word: &str| format!("echo {word}{cut}1\r\necho {word}{cut}2\r\n");
        ide.effects.clear();
        ide.pasted(id, &lines("no"));
        assert!(ide.terminals[0].asked_paste.is_some());
        assert_eq!(ide.effects, [Effect::Focus("terminal/paste-cancel")]);
        // Neither replaces the question nor gets past it.
        ide.pasted(id, "x");
        ide.answer_paste(false);
        assert!(ide.terminals[0].asked_paste.is_none());
        assert_eq!(ide.effects.last(), Some(&Effect::Focus(VIEW)));

        ide.pasted(id, &lines("yes"));
        ide.answer_paste(true);
        let start = std::time::Instant::now();
        while !shows(&ide, "yes-2") {
            assert!(start.elapsed().as_secs() < 10, "nothing was pasted");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(shows(&ide, "yes-1") && !shows(&ide, "no") && !shows(&ide, "xecho"));
    }

    #[test]
    fn composed_text_is_checked_like_a_paste() {
        let dir = tempfile::tempdir().unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        start(&mut ide, dir.path());
        // As a key, Ctrl+C would throw the line away.
        ide.composed("echo com\x03posed-ok");
        assert!(ide.terminals[0].asked_paste.is_none());
        ide.composed("\n");
        wait_for(|| {
            let rows = ide.terminals[0].screen().rows;
            let line = |r: &Vec<Run>| r.iter().map(|r| r.text.as_str()).collect::<String>();
            rows.iter().any(|r| line(r).starts_with("composed-ok"))
        });
        ide.composed("a\nb");
        assert_eq!(ide.terminals[0].asked_paste.as_deref(), Some("a\nb"));
    }

    #[test]
    fn the_question_says_what_runs() {
        assert_eq!(what_runs("a\nb\n"), "2 lines may run.");
        assert_eq!(
            what_runs("a\nb"),
            "1 line may run, and the last one would wait for Enter."
        );
    }

    #[test]
    fn a_leftover_paste_mode_does_not_skip_the_question() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mode.txt"), "\x1b[?2004h").unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        start(&mut ide, dir.path());
        let id = ide.terminals[0].id;
        let print: &[u8] = if cfg!(windows) {
            b"type mode.txt\r"
        } else {
            b"cat mode.txt\r"
        };
        ide.terminals[0].write(print);
        wait_for(|| ide.terminals[0].bracketed_paste());
        // On other systems `cat` may still be ending.
        wait_for(|| !ide.terminals[0].has_child());
        ide.pasted(id, "echo a\necho b\n");
        assert!(ide.terminals[0].asked_paste.is_some());
        ide.answer_paste(false);

        // With a program in the shell the mode counts.
        let wait: &[u8] = if cfg!(windows) {
            b"ping -n 60 127.0.0.1\r"
        } else {
            b"sleep 60\r"
        };
        ide.terminals[0].write(wait);
        wait_for(|| ide.terminals[0].has_child());
        assert!(ide.terminals[0].bracketed_paste());
        ide.pasted(id, "a\nb\n");
        assert!(ide.terminals[0].asked_paste.is_none());
    }

    #[test]
    fn a_shell_in_the_shell_is_no_program() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mode.txt"), "\x1b[?2004h").unwrap();
        let mut ide = Ide::new(dir.path().join("config.json"));
        start(&mut ide, dir.path());
        let id = ide.terminals[0].id;
        let [nest, print, wait]: [&[u8]; 3] = if cfg!(windows) {
            [
                b"cmd /k prompt nested$G\r",
                b"type mode.txt\r",
                b"ping -n 60 127.0.0.1\r",
            ]
        } else {
            [b"PS1='nested>' sh\r", b"cat mode.txt\r", b"sleep 60\r"]
        };
        ide.terminals[0].write(nest);
        wait_for(|| {
            let rows = ide.terminals[0].screen().rows;
            let line = |r: &Vec<Run>| r.iter().map(|r| r.text.as_str()).collect::<String>();
            rows.iter().any(|r| line(r).starts_with("nested>"))
        });
        ide.terminals[0].write(print);
        wait_for(|| ide.terminals[0].bracketed_paste());
        wait_for(|| !ide.terminals[0].has_child());
        ide.pasted(id, "echo a\necho b\n");
        assert!(ide.terminals[0].asked_paste.is_some());
        ide.answer_paste(false);
        ide.terminals[0].write(wait);
        wait_for(|| ide.terminals[0].has_child());
    }

    fn wait_for(mut done: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !done() {
            assert!(start.elapsed().as_secs() < 10, "waited too long");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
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
        // Also with a notice about the file's language server.
        std::fs::write(dir.path().join("a.rs"), "one\ntwo\n").unwrap();
        ide.open_folder(dir.path().to_owned());
        ide.cfg.language_servers = vec![openide_agent::config::ServerConfig {
            command: "tools/x".into(),
            extensions: vec!["rs".into()],
            ..Default::default()
        }];
        assert!(ide.open_terminal_link("a.rs", Some(2)));
        assert!(ide.notice.is_some());
        assert_eq!(ide.active_doc().unwrap().text.focus, 4);
        // The file before was only looked at.
        assert!(ide.docs.len() == 1 && ide.docs[0].is_preview());
    }

    #[test]
    fn titles_are_shortened() {
        for (title, name) in [("", "Terminal"), ("/", "Terminal"), ("vim", "vim")] {
            assert_eq!(tab_name(title), name);
        }
    }
}
