//! A terminal: a program in a pseudo-terminal, and the screen it draws. No Rune types here.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, TermMode, point_to_viewport, viewport_to_point};
use alacritty_terminal::vte::ansi::{Color as Ansi, CursorShape, Processor, StdSyncHandler};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::app::Wake;

/// Lines kept above the screen.
const SCROLLBACK: usize = 10_000;
/// Reads waiting for the screen. When full, the program's output waits in the pseudo-terminal.
const CHUNKS: usize = 16;
const CHUNK: usize = 64 * 1024;
/// Writes waiting for a program that does not read. More are dropped.
const WRITES: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Color {
    /// 0 to 15 are the theme's, the rest xterm's.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

/// Cells next to each other in one style. A row's runs fill its whole width.
#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub cols: u16,
    /// One cell, or a wide one, that must be placed by itself: its glyph may have another width.
    pub alone: bool,
    /// None is the theme's text colour.
    pub fg: Option<Color>,
    /// None is the theme's background.
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub inverse: bool,
    pub selected: bool,
}

pub struct Screen {
    pub rows: Vec<Vec<Run>>,
    /// Column and row. None if the program hides it or it is scrolled out of sight. Its cell is a
    /// run of its own.
    pub cursor: Option<(u16, u16)>,
}

pub struct Terminal {
    /// Different for every terminal of this process.
    pub id: u64,
    /// Where it was started. The shell may have gone elsewhere since.
    pub cwd: PathBuf,
    shared: Arc<Shared>,
    writes: SyncSender<Vec<u8>>,
    size: (u16, u16),
    pid: Option<u32>,
    /// Holds the process, so that its id is not given to another one while this exists.
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// Dropping it closes the pseudo-terminal, which ends the threads.
    master: Box<dyn MasterPty + Send>,
}

struct Shared {
    term: FairMutex<Term<Events>>,
    title: Arc<Mutex<String>>,
    /// Something happened since `take_changed`. The wake is not repeated until then.
    changed: AtomicBool,
    exited: AtomicBool,
    wake: Wake,
}

impl Shared {
    fn change(&self) {
        if !self.changed.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }
}

/// What the screen model asks for. Clipboard and colour requests are not answered.
struct Events {
    writes: SyncSender<Vec<u8>>,
    title: Arc<Mutex<String>>,
}

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        let title = match event {
            // Never blocks: this runs with the screen locked.
            Event::PtyWrite(text) => return drop(self.writes.try_send(text.into_bytes())),
            Event::Title(title) => title
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect(),
            Event::ResetTitle => String::new(),
            _ => return,
        };
        *self.title.lock().unwrap_or_else(PoisonError::into_inner) = title;
    }
}

struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

fn config() -> Config {
    Config {
        scrolling_history: SCROLLBACK,
        ..Config::default()
    }
}

/// The screen model needs two columns for a wide character.
fn usable(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(2, 1000), rows.clamp(1, 1000))
}

impl Terminal {
    /// Runs the user's shell.
    pub fn spawn(cwd: &Path, cols: u16, rows: u16, wake: Wake) -> io::Result<Terminal> {
        let (name, fallback) = if cfg!(windows) {
            ("COMSPEC", "powershell.exe")
        } else {
            ("SHELL", "/bin/sh")
        };
        let shell = std::env::var_os(name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| OsString::from(fallback));
        Terminal::spawn_program(&shell, &[], cwd, cols, rows, wake)
    }

    pub fn spawn_program(
        program: &OsStr,
        args: &[&str],
        cwd: &Path,
        cols: u16,
        rows: u16,
        wake: Wake,
    ) -> io::Result<Terminal> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        #[cfg(windows)]
        heed_ctrl_c();
        let (cols, rows) = usable(cols, rows);
        let pair = native_pty_system()
            .openpty(pty_size(cols, rows))
            .map_err(io::Error::other)?;
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.cwd(cwd);
        // The builder starts from the registry's variables on Windows: take exactly ours instead.
        command.env_clear();
        for (name, value) in std::env::vars_os() {
            command.env(name, value);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");

        let mut reader = pair.master.try_clone_reader().map_err(io::Error::other)?;
        let mut writer = pair.master.take_writer().map_err(io::Error::other)?;
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(io::Error::other)?;
        let killer = child.clone_killer();
        let pid = child.process_id();
        // It would keep the pseudo-terminal open.
        drop(pair.slave);

        let (writes, to_write) = sync_channel::<Vec<u8>>(WRITES);
        let (chunk_tx, chunks) = sync_channel::<Vec<u8>>(CHUNKS);
        let title = Arc::default();
        let events = Events {
            writes: writes.clone(),
            title: Arc::clone(&title),
        };
        let size = Size {
            cols: cols.into(),
            rows: rows.into(),
        };
        let shared = Arc::new(Shared {
            term: FairMutex::new(Term::new(config(), &size, events)),
            title,
            changed: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            wake,
        });
        let terminal = Terminal {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            cwd: cwd.to_owned(),
            shared: Arc::clone(&shared),
            writes,
            size: (cols, rows),
            pid,
            killer,
            master: pair.master,
        };

        // If one of these fails, dropping `terminal` stops the rest.
        let start = |name: &str| thread::Builder::new().name(format!("terminal {name}"));
        start("read").spawn(move || {
            let mut buffer = vec![0; CHUNK];
            loop {
                match reader.read(&mut buffer) {
                    Ok(n) if n > 0 => {
                        if chunk_tx.send(buffer[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    _ => return,
                }
            }
        })?;
        start("write").spawn(move || {
            for bytes in to_write {
                if writer
                    .write_all(&bytes)
                    .and_then(|()| writer.flush())
                    .is_err()
                {
                    return;
                }
            }
        })?;
        let screen = Arc::clone(&shared);
        start("screen").spawn(move || update_screen(&chunks, &screen))?;
        // The output does not end with the program on Windows, so that says nothing.
        start("wait").spawn(move || {
            child.wait().ok();
            shared.exited.store(true, Ordering::Release);
            shared.changed.store(true, Ordering::Release);
            (shared.wake)();
        })?;
        Ok(terminal)
    }

    /// Input from the user. Shows the newest output again and drops the selection.
    pub fn write(&mut self, bytes: &[u8]) {
        {
            let mut term = self.shared.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.send(bytes.to_vec());
    }

    fn send(&self, bytes: Vec<u8>) {
        // Full only if the program has stopped reading long ago.
        self.writes.try_send(bytes).ok();
    }

    /// Does nothing if the size is the same.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        let size = usable(cols, rows);
        if size == self.size {
            return;
        }
        self.size = size;
        self.shared.term.lock().resize(Size {
            cols: size.0.into(),
            rows: size.1.into(),
        });
        // Fails only once the program is gone.
        self.master.resize(pty_size(size.0, size.1)).ok();
    }

    /// Up through the scrollback, or down if negative.
    pub fn scroll(&mut self, lines: i32) {
        self.shared.term.lock().scroll_display(Scroll::Delta(lines));
    }

    /// The mouse wheel over a cell: for the program if it wants it, else for the scrollback.
    pub fn wheel(&mut self, lines: i32, col: u16, row: u16) {
        let mode = *self.shared.term.lock().mode();
        match encode_wheel(mode, lines, col, row) {
            Some(bytes) => self.send(bytes),
            None => self.scroll(lines),
        }
    }

    pub fn screen(&self) -> Screen {
        let term = self.shared.term.lock();
        read_screen(&term)
    }

    /// What the program calls itself. Without control characters, but otherwise its own words.
    pub fn title(&self) -> String {
        let title = self.shared.title.lock();
        title.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The process started here, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.pid.filter(|_| !self.exited())
    }

    pub fn exited(&self) -> bool {
        self.shared.exited.load(Ordering::Acquire)
    }

    /// Whether the screen, the title or `exited` changed since the last call.
    pub fn take_changed(&self) -> bool {
        self.shared.changed.swap(false, Ordering::AcqRel)
    }

    /// Whether the program wants the other form of the arrow keys.
    pub fn app_cursor(&self) -> bool {
        self.shared
            .term
            .lock()
            .mode()
            .contains(TermMode::APP_CURSOR)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.shared
            .term
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE)
    }

    /// Starts a selection at a cell: by characters, or by words or lines for 2 or 3 clicks.
    pub fn select(&mut self, (col, row): (u16, u16), right_half: bool, clicks: u32) {
        let kind = match clicks {
            0 | 1 => SelectionType::Simple,
            2 => SelectionType::Semantic,
            _ => SelectionType::Lines,
        };
        let mut term = self.shared.term.lock();
        let point = point(&term, col, row);
        term.selection = Some(Selection::new(kind, point, side(right_half)));
    }

    pub fn select_to(&mut self, (col, row): (u16, u16), right_half: bool) {
        let mut term = self.shared.term.lock();
        let point = point(&term, col, row);
        if let Some(selection) = &mut term.selection {
            selection.update(point, side(right_half));
        }
    }

    pub fn selected(&self) -> Option<String> {
        let text = self.shared.term.lock().selection_to_string()?;
        (!text.is_empty()).then_some(text)
    }

    /// The file named at a cell, and its line.
    // shortcut: a path that wraps onto the next row is not found, join wrapped rows if that bothers.
    pub fn link_at(&self, col: u16, row: u16) -> Option<(String, Option<u32>)> {
        let term = self.shared.term.lock();
        let at = point(&term, col, row);
        let (mut line, mut byte) = (String::new(), 0);
        for (i, cell) in term.grid()[at.line].into_iter().enumerate() {
            if i == at.column.0 {
                byte = line.len();
            }
            if !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                line.push(cell.c);
            }
        }
        path_links(&line)
            .into_iter()
            .find(|(range, ..)| range.contains(&byte))
            .map(|(_, path, line)| (path, line))
    }
}

impl Drop for Terminal {
    /// Kills the program and what it started. Closing the pseudo-terminal then ends whatever is
    /// still attached to it.
    fn drop(&mut self) {
        if cfg!(windows)
            && let Some(pid) = self.pid()
        {
            let mut kill = Command::new("taskkill");
            kill.args(["/T", "/F", "/PID", &pid.to_string()]);
            #[cfg(windows)]
            std::os::windows::process::CommandExt::creation_flags(&mut kill, 0x0800_0000); // no window
            kill.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .ok();
        }
        self.killer.kill().ok();
    }
}

/// A program started by one that ignores Ctrl+C ignores it too, and so on down: if OpenIDE was
/// started that way, Ctrl+C would do nothing in its terminals.
#[cfg(windows)]
fn heed_ctrl_c() {
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: *const std::ffi::c_void, add: i32) -> i32;
    }
    // SAFETY: with no handler this only sets a flag of this process, the one children inherit.
    unsafe { SetConsoleCtrlHandler(std::ptr::null(), 0) };
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        ..PtySize::default()
    }
}

/// Applies the output until it ends. A program may ask to hold drawing back for a moment, so that
/// no half-drawn screen shows; if it does not say when it is done, a time limit does.
fn update_screen(chunks: &Receiver<Vec<u8>>, shared: &Shared) {
    let mut parser = Processor::<StdSyncHandler>::new();
    loop {
        let next = match parser.sync_timeout().sync_timeout() {
            Some(end) => chunks.recv_timeout(end.saturating_duration_since(Instant::now())),
            None => chunks.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        {
            let mut term = shared.term.lock();
            match &next {
                Ok(bytes) => parser.advance(&mut *term, bytes),
                Err(_) => parser.stop_sync(&mut *term),
            }
        }
        shared.change();
        if next == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

fn point<T>(term: &Term<T>, col: u16, row: u16) -> Point {
    let row = usize::from(row).min(term.screen_lines() - 1);
    let col = usize::from(col).min(term.columns() - 1);
    viewport_to_point(term.grid().display_offset(), Point::new(row, Column(col)))
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

/// Whether the theme's monospace font has the character, one cell wide.
fn in_font(c: char) -> bool {
    matches!(c, ' '..='~' | '\u{a0}'..='\u{ac}' | '\u{ae}'..='\u{17f}' | '\u{400}'..='\u{45f}' | '\u{2190}'..='\u{2199}' | '\u{2500}'..='\u{259f}')
}

fn color(color: Ansi, changed: &Colors) -> Option<Color> {
    let index = match color {
        Ansi::Spec(c) => return Some(Color::Rgb(c.r, c.g, c.b)),
        Ansi::Indexed(i) => i.into(),
        Ansi::Named(name) => name as usize,
    };
    match changed[index] {
        Some(c) => Some(Color::Rgb(c.r, c.g, c.b)),
        // Above are the default colours, which are the theme's.
        None => u8::try_from(index).ok().map(Color::Indexed),
    }
}

fn read_screen<T: EventListener>(term: &Term<T>) -> Screen {
    let content = term.renderable_content();
    let cursor = point_to_viewport(content.display_offset, content.cursor.point)
        .filter(|p| content.cursor.shape != CursorShape::Hidden && p.line < term.screen_lines())
        .map(|p| (p.column.0 as u16, p.line as u16));
    let mut rows: Vec<Vec<Run>> = vec![Vec::new(); term.screen_lines()];
    for cell in content.display_iter {
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            continue;
        }
        let row = (cell.point.line.0 + content.display_offset as i32) as usize;
        let shown = !cell.flags.contains(Flags::HIDDEN) && !cell.c.is_control();
        let marks = cell.zerowidth().filter(|m| shown && !m.is_empty());
        let wide = cell.flags.contains(Flags::WIDE_CHAR);
        let c = if shown { cell.c } else { ' ' };
        let mut run = Run {
            text: c.into(),
            cols: if wide { 2 } else { 1 },
            alone: wide
                || marks.is_some()
                || !in_font(c)
                || cursor == Some((cell.point.column.0 as u16, row as u16)),
            fg: color(cell.fg, content.colors),
            bg: color(cell.bg, content.colors),
            bold: cell.flags.contains(Flags::BOLD),
            dim: cell.flags.contains(Flags::DIM),
            italic: cell.flags.contains(Flags::ITALIC),
            underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
            strikeout: cell.flags.contains(Flags::STRIKEOUT),
            inverse: cell.flags.contains(Flags::INVERSE),
            selected: content.selection.is_some_and(|s| s.contains(cell.point)),
        };
        run.text.extend(marks.into_iter().flatten());
        match rows[row].last_mut() {
            Some(last) if last.continues(&run) => {
                last.text.push(c);
                last.cols += 1;
            }
            _ => rows[row].push(run),
        }
    }
    Screen { rows, cursor }
}

impl Run {
    fn continues(&self, next: &Run) -> bool {
        let style = |r: &Run| {
            let marks = (r.bold, r.dim, r.italic, r.underline, r.strikeout);
            (r.alone, r.fg, r.bg, marks, r.inverse, r.selected)
        };
        !self.alone && style(self) == style(next)
    }
}

/// What a terminal sends for a key: a name ("enter", "up", "f5") or the character it types.
pub fn encode_key(
    key: &str,
    ctrl: bool,
    alt: bool,
    shift: bool,
    app_cursor: bool,
) -> Option<Vec<u8>> {
    let held = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let letter = |c: char, app: bool| match (held, app) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{held}{c}"),
    };
    let number = |n: u8| match held {
        1 => format!("\x1b[{n}~"),
        _ => format!("\x1b[{n};{held}~"),
    };
    let sent = match key {
        "up" => letter('A', app_cursor),
        "down" => letter('B', app_cursor),
        "right" => letter('C', app_cursor),
        "left" => letter('D', app_cursor),
        "home" => letter('H', app_cursor),
        "end" => letter('F', app_cursor),
        "insert" => number(2),
        "delete" => number(3),
        "pageup" => number(5),
        "pagedown" => number(6),
        "f1" => letter('P', true),
        "f2" => letter('Q', true),
        "f3" => letter('R', true),
        "f4" => letter('S', true),
        "f5" => number(15),
        "f6" => number(17),
        "f7" => number(18),
        "f8" => number(19),
        "f9" => number(20),
        "f10" => number(21),
        "f11" => number(23),
        "f12" => number(24),
        "tab" if shift => "\x1b[Z".into(),
        _ => {
            let mut chars = key.chars();
            let byte = match (key, chars.next(), chars.next()) {
                ("enter", ..) => '\r',
                ("tab", ..) => '\t',
                ("escape", ..) => '\x1b',
                ("backspace", ..) => {
                    if ctrl {
                        '\x08'
                    } else {
                        '\x7f'
                    }
                }
                (_, Some(c), None) if ctrl => control(c)?,
                (_, Some(c), None) => c,
                _ => return None,
            };
            if alt {
                format!("\x1b{byte}")
            } else {
                byte.into()
            }
        }
    };
    Some(sent.into_bytes())
}

/// What Ctrl makes of a character.
fn control(c: char) -> Option<char> {
    Some(match c.to_ascii_lowercase() {
        c @ 'a'..='z' => (c as u8 - b'a' + 1) as char,
        ' ' | '@' | '2' => '\0',
        '[' => '\x1b',
        '\\' => '\x1c',
        ']' => '\x1d',
        '^' | '6' => '\x1e',
        '_' | '-' | '/' => '\x1f',
        _ => return None,
    })
}

/// Pasted text as typed input. If the program can tell a paste from typing, nothing in the text
/// can make the paste look finished.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return text.into_bytes();
    }
    // What is left after the marker goes could form another, but not without its first character.
    let text = text
        .replace("\x1b[201~", "")
        .replace(['\x1b', '\u{9b}'], "");
    format!("\x1b[200~{text}\x1b[201~").into_bytes()
}

/// The wheel as the program wants it: mouse events, or arrow keys on the alternate screen. None if
/// it does not want it.
fn encode_wheel(mode: TermMode, lines: i32, col: u16, row: u16) -> Option<Vec<u8>> {
    let up = lines > 0;
    let count = lines.unsigned_abs() as usize;
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if up { 64 } else { 65 };
        let event = if mode.contains(TermMode::SGR_MOUSE) {
            format!("\x1b[<{button};{};{}M", col + 1, row + 1).into_bytes()
        } else {
            // The old form has one byte for each number.
            let place = |n: u16| 33 + n.min(222) as u8;
            vec![0x1b, b'[', b'M', 32 + button, place(col), place(row)]
        };
        // Programs move several lines for one event.
        return Some(event.repeat(count.div_ceil(3)));
    }
    if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let key = if up { "up" } else { "down" };
        let app = mode.contains(TermMode::APP_CURSOR);
        return Some(encode_key(key, false, false, false, app)?.repeat(count));
    }
    None
}

/// Files named in a line of output: where, the path as written, and the line number after it. A
/// bare name counts only with a line number. Network paths never do.
pub fn path_links(line: &str) -> Vec<(Range<usize>, String, Option<u32>)> {
    let ends = |c: char| c.is_whitespace() || "\"'`<>|,;".contains(c);
    let mut links = Vec::new();
    for token in line.split(ends) {
        let token = token
            .trim_start_matches(['(', '[', '{'])
            .trim_end_matches([')', ']', '}', '.', ':']);
        let bytes = token.as_bytes();
        let slash = |i: usize| matches!(bytes.get(i), Some(b'/' | b'\\'));
        if slash(0) && slash(1) {
            continue;
        }
        let drive = bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && bytes.get(1) == Some(&b':')
            && slash(2);
        let from = if drive { 2 } else { 0 };
        let end = token[from..].find(':').map_or(token.len(), |i| from + i);
        let path = &token[..end];
        let digits = token[end..].trim_start_matches(':');
        let digits = digits.split(|c: char| !c.is_ascii_digit()).next();
        let number = digits.and_then(|d| d.parse().ok());

        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let file = name.rsplit_once('.').is_some_and(|(_, ext)| {
            ext.len() <= 10
                && ext.bytes().all(|b| b.is_ascii_alphanumeric())
                && ext.bytes().any(|b| b.is_ascii_alphabetic())
        });
        if file && (name.len() < path.len() || number.is_some()) {
            let start = token.as_ptr().addr() - line.as_ptr().addr();
            links.push((start..start + token.len(), path.to_owned(), number));
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use std::time::Duration;

    fn text(row: &[Run]) -> String {
        row.iter().map(|r| r.text.as_str()).collect()
    }

    fn cmd(args: &[&str], cols: u16, rows: u16) -> (tempfile::TempDir, Terminal) {
        let dir = tempfile::tempdir().unwrap();
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let wake: Wake = Arc::new(|| ());
        let t = Terminal::spawn_program(OsStr::new(program), args, dir.path(), cols, rows, wake)
            .unwrap();
        (dir, t)
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed().as_secs() < 10, "no {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn shows(t: &Terminal, what: &str) -> bool {
        t.screen().rows.iter().any(|r| text(r).contains(what))
    }

    fn alive(pid: u32) -> bool {
        use sysinfo::{Pid, ProcessesToUpdate, System};
        let pid = Pid::from_u32(pid);
        let mut system = System::new().unwrap();
        system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
        system.process(pid).is_some()
    }

    #[test]
    fn echo_roundtrip() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        // The caret keeps the typed line from matching: only the output has the word in one piece.
        t.write(if cfg!(windows) {
            b"echo openide^-ok\r\n"
        } else {
            b"echo openide\\-ok\r\n"
        });
        wait_for("echo", || shows(&t, "openide-ok"));
    }

    #[test]
    fn resize_changes_width() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        t.resize(40, 10);
        let screen = t.screen();
        assert_eq!(screen.rows.len(), 10);
        for row in &screen.rows {
            assert_eq!(row.iter().map(|r| r.cols).sum::<u16>(), 40);
        }
        // Nothing smaller than this makes sense to the screen model.
        t.resize(0, 0);
        assert_eq!(t.screen().rows.len(), 1);
    }

    #[test]
    fn exit_is_noticed() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        assert!(t.pid().is_some() && !t.exited());
        t.write(b"exit\r\n");
        wait_for("exit", || t.exited());
        assert_eq!(t.pid(), None);
    }

    #[test]
    fn ctrl_c_stops_the_program() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        t.write(if cfg!(windows) {
            b"ping -n 60 127.0.0.1\r\n"
        } else {
            b"echo 127.0.0.1:; sleep 60\r\n"
        });
        wait_for("ping", || shows(&t, "127.0.0.1:"));
        t.write(&encode_key("c", true, false, false, false).unwrap());
        t.write(if cfg!(windows) {
            b"echo back^-again\r\n"
        } else {
            b"echo back\\-again\r\n"
        });
        wait_for("prompt", || shows(&t, "back-again"));
    }

    #[test]
    fn drop_kills_child() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        let pid = t.pid().unwrap();
        // A child of the shell, which must not outlive it either.
        t.write(if cfg!(windows) {
            b"ping -n 60 127.0.0.1\r\n"
        } else {
            b"sleep 60\r\n"
        });
        let child = std::cell::Cell::new(None);
        wait_for("grandchild", || {
            use sysinfo::{Pid, ProcessesToUpdate, System};
            let mut system = System::new().unwrap();
            system.refresh_processes(ProcessesToUpdate::All, true);
            let found = system.processes().values().find(|p| {
                p.parent() == Some(Pid::from_u32(pid))
                    && !p.name().eq_ignore_ascii_case("conhost.exe")
            });
            child.set(found.map(|p| p.pid().as_u32()));
            child.get().is_some()
        });
        drop(t);
        wait_for("end of the processes", || {
            !alive(pid) && !alive(child.get().unwrap())
        });
    }

    /// Feeds a screen without any process.
    fn feed(cols: usize, rows: usize, bytes: &[u8]) -> Term<VoidListener> {
        let mut term = Term::new(config(), &Size { cols, rows }, VoidListener);
        Processor::<StdSyncHandler>::new().advance(&mut term, bytes);
        term
    }

    #[test]
    fn a_flood_is_bounded_by_the_scrollback() {
        let line = "x".repeat(100) + "\r\n";
        let term = feed(80, 24, line.repeat(12_000).as_bytes());
        assert_eq!(term.grid().total_lines(), 24 + SCROLLBACK);
    }

    #[test]
    fn screen_has_colours_wide_cells_and_cursor() {
        let term = feed(
            20,
            3,
            "\x1b[1;31mred\x1b[0m \x1b[38;2;1;2;3mtrue\x1b[0m\x1b[2;3H\u{6f22}x\x1b[48;5;200m!"
                .as_bytes(),
        );
        let screen = read_screen(&term);
        let red = &screen.rows[0][0];
        assert_eq!(
            (red.text.as_str(), red.fg, red.bold),
            ("red", Some(Color::Indexed(1)), true)
        );
        assert_eq!(screen.rows[0][2].fg, Some(Color::Rgb(1, 2, 3)));
        let row = &screen.rows[1];
        let wide = row.iter().find(|r| r.text == "\u{6f22}").unwrap();
        assert!(wide.alone && wide.cols == 2);
        assert!(
            row.iter()
                .any(|r| r.text == "!" && r.bg == Some(Color::Indexed(200)))
        );
        assert_eq!(row.iter().map(|r| r.cols).sum::<u16>(), 20);
        assert_eq!(screen.cursor, Some((6, 1)));
        let hidden = feed(20, 3, b"\x1b[?25l");
        assert_eq!(read_screen(&hidden).cursor, None);
    }

    #[test]
    fn encode_key_cases() {
        let plain = |k, app| encode_key(k, false, false, false, app);
        assert_eq!(plain("enter", false).unwrap(), b"\r");
        assert_eq!(encode_key("c", true, false, false, false).unwrap(), [3]);
        assert_eq!(plain("up", false).unwrap(), b"\x1b[A");
        assert_eq!(plain("up", true).unwrap(), b"\x1bOA");
        assert_eq!(
            encode_key("tab", false, false, true, false).unwrap(),
            b"\x1b[Z"
        );
        assert_eq!(
            encode_key("a", false, true, false, false).unwrap(),
            b"\x1ba"
        );
        assert_eq!(plain("nosuchkey", false), None);
        // Modified arrows are never the application form.
        assert_eq!(
            encode_key("left", true, false, false, true).unwrap(),
            b"\x1b[1;5D"
        );
        assert_eq!(
            encode_key("delete", false, false, true, false).unwrap(),
            b"\x1b[3;2~"
        );
        assert_eq!(plain("escape", false).unwrap(), b"\x1b");
        assert_eq!(plain("backspace", false).unwrap(), b"\x7f");
        assert_eq!(
            encode_key("backspace", true, false, false, false).unwrap(),
            [8]
        );
        assert_eq!(plain("f1", false).unwrap(), b"\x1bOP");
        assert_eq!(plain("f12", false).unwrap(), b"\x1b[24~");
        assert_eq!(plain("f13", false), None);
        assert_eq!(encode_key(" ", true, false, false, false).unwrap(), [0]);
        assert_eq!(encode_key("[", true, false, false, false).unwrap(), [0x1b]);
        assert_eq!(encode_key("1", true, false, false, false), None);
        assert_eq!(plain("\u{e9}", false).unwrap(), "\u{e9}".as_bytes());
    }

    #[test]
    fn paste_cannot_end_bracket() {
        assert_eq!(encode_paste("a\x1b[201~b", true), b"\x1b[200~ab\x1b[201~");
        // Taking the marker out must not leave another one.
        for text in ["\x1b[20\x1b[201~1~x", "\u{9b}201~x"] {
            let sent = encode_paste(text, true);
            let inner = &sent[6..sent.len() - 6];
            assert!(!inner.contains(&0x1b) && !inner.contains(&0x9b), "{sent:?}");
        }
        assert_eq!(encode_paste("a\r\nb\nc", false), b"a\rb\rc");
    }

    #[test]
    fn path_links_cases() {
        let found = |line: &str| {
            path_links(line)
                .into_iter()
                .map(|(range, path, at)| (line[range].to_owned(), path, at))
                .collect::<Vec<_>>()
        };
        let hit = |text: &str, path: &str, line| vec![(text.to_owned(), path.to_owned(), line)];
        assert_eq!(
            found("src/main.rs:12:5: error"),
            hit("src/main.rs:12:5", "src/main.rs", Some(12))
        );
        assert_eq!(
            found("  --> crates\\a\\b.rs:3"),
            hit("crates\\a\\b.rs:3", "crates\\a\\b.rs", Some(3))
        );
        assert_eq!(found("hello world"), []);
        assert_eq!(
            found("(C:\\w\\a.rs:7)."),
            hit("C:\\w\\a.rs:7", "C:\\w\\a.rs", Some(7))
        );
        assert_eq!(
            found("M \u{e9}/x.toml"),
            hit("\u{e9}/x.toml", "\u{e9}/x.toml", None)
        );
        // A click must not reach out to a server.
        for none in [
            r"\\host\share\a.rs:1",
            "//host/a.rs:1",
            "https://a.b/c.rs",
            "1.5/2.5",
            "a.txt",
            ":3",
        ] {
            assert_eq!(found(none), [], "{none}");
        }
    }

    #[test]
    fn wheel_reaches_programs_that_ask_for_it() {
        let wheel = |modes: &[u8]| encode_wheel(*feed(80, 24, modes).mode(), 1, 4, 2);
        assert_eq!(wheel(b""), None);
        assert_eq!(wheel(b"\x1b[?1049h").unwrap(), b"\x1b[A");
        assert_eq!(wheel(b"\x1b[?1000h\x1b[?1006h").unwrap(), b"\x1b[<64;5;3M");
        assert_eq!(wheel(b"\x1b[?1000h").unwrap(), b"\x1b[M\x60\x25\x23");
    }
}
