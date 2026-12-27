//! A terminal: a program in a pseudo-terminal, and the screen it draws. No Rune types here.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Instant;

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, VoidListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{Config, TermMode, point_to_viewport, viewport_to_point};
use alacritty_terminal::vte::ansi::{
    Color as Ansi, CursorShape, Handler, NamedColor, Processor, Rgb, StdSyncHandler,
};
use openide_agent::tools;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

use crate::app::Wake;

/// Lines kept above the screen.
const SCROLLBACK: usize = 10_000;
/// Reads waiting for the screen. When full, the program's output waits in the pseudo-terminal.
const CHUNKS: usize = 16;
const CHUNK: usize = 64 * 1024;
/// Writes waiting for a program that does not read. More are dropped.
const WRITES: usize = 1024;
/// Bytes kept of one OSC string. The screen model stores titles and links whole, many times over.
const OSC_MAX: usize = 4096;
/// Accents and the like kept on one character.
const MARKS: usize = 32;
/// The widest and the tallest screen.
const MAX_SIDE: u16 = 1000;
/// Tab stops on it.
const MAX_TABS: u32 = MAX_SIDE as u32 / 8;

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
    /// Whether input was dropped, and whether anyone was told.
    lost: (bool, bool),
    /// A paste that waits for the user's consent.
    pub asked_paste: Option<String>,
    size: (u16, u16),
    pid: Option<u32>,
    /// Holds the process, so that its id is not given to another one while this exists.
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// Dropping it closes the pseudo-terminal, which ends the threads.
    master: Box<dyn MasterPty + Send>,
}

/// The colours of the theme, for programs that ask.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Theme {
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub ansi: [[u8; 3]; 16],
}

impl Theme {
    /// By the screen model's numbers. The upper ones of the 256 are xterm's.
    fn color(&self, index: usize) -> Option<Rgb> {
        const FG: usize = NamedColor::Foreground as usize;
        const BG: usize = NamedColor::Background as usize;
        const CURSOR: usize = NamedColor::Cursor as usize;
        let step = |n: usize| if n == 0 { 0 } else { 55 + 40 * n as u8 };
        let [r, g, b] = match index {
            0..16 => self.ansi[index],
            16..232 => {
                let i = index - 16;
                [step(i / 36), step(i / 6 % 6), step(i % 6)]
            }
            232..256 => [8 + 10 * (index - 232) as u8; 3],
            FG | CURSOR => self.fg,
            BG => self.bg,
            _ => return None,
        };
        Some(Rgb { r, g, b })
    }
}

struct Shared {
    term: FairMutex<Term<Events>>,
    events: Events,
    writes: SyncSender<Vec<u8>>,
    theme: Mutex<Theme>,
    title: Mutex<String>,
    /// Something happened since `take_changed`. The wake is not repeated until then.
    changed: AtomicBool,
    exited: AtomicBool,
    wake: Wake,
}

impl Shared {
    fn new(size: &Size, writes: SyncSender<Vec<u8>>, wake: Wake) -> Shared {
        let events = Events::default();
        Shared {
            term: FairMutex::new(Term::new(config(), size, events.clone())),
            events,
            writes,
            theme: Mutex::default(),
            title: Mutex::default(),
            changed: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            wake,
        }
    }

    fn change(&self) {
        if !self.changed.swap(true, Ordering::AcqRel) {
            (self.wake)();
        }
    }

    /// Draws `bytes`, or what was held back if there are none, and answers what they ask.
    fn apply(&self, output: &mut Output, bytes: Option<&[u8]>) {
        let mut term = self.term.lock();
        match bytes {
            Some(bytes) => output.apply(&mut *term, bytes),
            None => output.parser.stop_sync(&mut *term),
        }
        let Asked { replies, title } = std::mem::take(&mut *lock(&self.events.0));
        if let Some(title) = title {
            let shown = title.chars().filter(|c| !c.is_control()).take(200);
            *lock(&self.title) = shown.collect();
        }
        for event in replies {
            let reply = match event {
                Event::PtyWrite(text) => text,
                Event::ColorRequest(index, format) => {
                    // The program's own colour, if it has set one.
                    let own = term.colors()[index];
                    match own.or_else(|| lock(&self.theme).color(index)) {
                        Some(color) => format(color),
                        None => continue,
                    }
                }
                _ => continue,
            };
            // Never blocks: this runs with the screen locked.
            self.writes.try_send(reply.into_bytes()).ok();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the screen model asks for. Clipboard requests are not answered.
// shortcut: on Windows 11 its console host answers DA1 and drops colour queries before they get here
// (checked on build 26300), ship a newer conpty.dll if programs there must know the theme.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Asked>>);

#[derive(Default)]
struct Asked {
    /// Queries, in order.
    replies: Vec<Event>,
    /// The newest title, if there is one. Empty is none.
    title: Option<String>,
}

impl EventListener for Events {
    fn send_event(&self, event: Event) {
        let mut asked = lock(&self.0);
        match event {
            Event::Title(title) => asked.title = Some(title),
            Event::ResetTitle => asked.title = Some(String::new()),
            Event::PtyWrite(_) | Event::ColorRequest(..) if asked.replies.len() < WRITES => {
                asked.replies.push(event);
            }
            _ => {}
        }
    }
}

/// The way of the program's output to the screen model.
#[derive(Default)]
struct Output {
    filter: Filter,
    parser: Processor<StdSyncHandler>,
}

impl Output {
    fn apply<T: EventListener>(&mut self, term: &mut Term<T>, bytes: &[u8]) {
        // Output that is held back may still change the mode.
        if self.parser.sync_bytes_count() == 0 {
            self.filter.no_wrap = !term.mode().contains(TermMode::LINE_WRAP);
        }
        self.parser.advance(term, &self.filter.pass(bytes));
    }
}

/// Takes out what the screen model would store without a limit: long OSC strings, links (which are
/// not used here), and marks beyond `MARKS` on a character. Marks count only right after their
/// character, with nothing but colours between: once the cursor may have moved, they could pile up
/// on any cell. Without line wrapping, a wide character gets only what the one before it left.
///
/// And what would hold the screen for long: sequences that repeat something far too often.
///
/// It follows the parser, which knows only the two-byte forms of the OSC introducer and terminator:
/// treating the one-character forms alike would eat plain text.
struct Filter {
    state: State,
    /// The start of a character.
    partial: Vec<u8>,
    marks_left: usize,
    /// `marks_left` for after a change of colour.
    marks_held: usize,
    /// The parser's last character is a mark, which a program can have repeated.
    after_mark: bool,
    /// Wide characters may not be drawn for want of room, so that marks go to the one before.
    no_wrap: bool,
    /// Tells how wide the screen model takes a character to be.
    probe: Term<VoidListener>,
}

enum State {
    Text,
    Escape,
    /// Until a byte from `end` to `~`. `seven`: there is a 7 in it, as in the mode for wrapping.
    /// `number` is the last one, or an earlier one above `MAX_TABS`.
    Sequence {
        end: u8,
        seven: bool,
        number: u32,
    },
    Osc {
        len: usize,
        eight: bool,
    },
    /// Another kind of string, which the parser skips.
    Skipped,
}

impl Default for Filter {
    fn default() -> Filter {
        let config = Config {
            scrolling_history: 0,
            ..Config::default()
        };
        Filter {
            state: State::Text,
            partial: Vec::new(),
            marks_left: 0,
            marks_held: 0,
            after_mark: false,
            no_wrap: false,
            probe: Term::new(config, &Size { cols: 4, rows: 1 }, VoidListener),
        }
    }
}

impl Filter {
    fn pass(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            if !byte.is_ascii() && !matches!(self.state, State::Escape | State::Osc { .. }) {
                self.part(byte, &mut out);
            } else {
                self.cut_short(&mut out);
                out.extend(self.ascii(byte));
            }
        }
        out
    }

    /// Any byte outside of text, and ASCII there.
    fn ascii(&mut self, byte: u8) -> Option<u8> {
        if matches!(self.state, State::Text) && matches!(byte, b' '..=b'~') {
            self.printed(1);
            return Some(byte);
        }
        let marks = std::mem::take(&mut self.marks_left);
        if byte == 0x1b {
            self.marks_held = marks;
        } else if byte.is_ascii_control() {
            // Some move the cursor, inside a sequence too.
            self.marks_held = 0;
        }
        self.state = match (&self.state, byte) {
            (_, 0x1b) => State::Escape,
            (_, 0x18 | 0x1a) | (State::Osc { .. }, 0x07) => State::Text,
            (State::Escape, b'[') => State::Sequence {
                end: b'@',
                seven: false,
                number: 0,
            },
            (State::Escape, b']') => State::Osc {
                len: 0,
                eight: false,
            },
            (State::Escape, b'P' | b'X' | b'^' | b'_') => State::Skipped,
            (State::Escape, b' '..=b'/') => State::Sequence {
                end: b'0',
                seven: false,
                number: 0,
            },
            (State::Escape, b'0'..=b'~') => State::Text,
            (&State::Sequence { end, seven, number }, b' '..=b'~') if byte >= end => {
                self.state = State::Text;
                if end == b'@' {
                    self.no_wrap |= seven && byte == b'l';
                    if byte == b'm' {
                        self.marks_left = self.marks_held;
                    }
                    let out_of_hand = match byte {
                        b'b' => self.after_mark || number > MAX_SIDE.into(),
                        // Tabs back: without tab stops the model looks through the row each time.
                        b'Z' => number > MAX_TABS,
                        _ => false,
                    };
                    if out_of_hand {
                        // A sequence that means nothing.
                        return Some(b'y');
                    }
                }
                return Some(byte);
            }
            (&State::Sequence { end, seven, number }, _) => State::Sequence {
                end,
                seven: seven || byte == b'7',
                number: match byte {
                    b'0'..=b'9' => number
                        .saturating_mul(10)
                        .saturating_add(u32::from(byte - b'0')),
                    b';' | b':' if number <= MAX_TABS => 0,
                    _ => number,
                },
            },
            // The parser skips these, but they would hide an 8 from here.
            (State::Osc { .. }, 0..b' ') => return None,
            (&State::Osc { len, eight }, _) => {
                let link = len == 1 && eight && byte == b';';
                let keep = len < OSC_MAX && !link;
                self.state = State::Osc {
                    len: if keep { len + 1 } else { OSC_MAX },
                    eight: len == 0 && byte == b'8',
                };
                return keep.then_some(byte);
            }
            (State::Text, _) => State::Text,
            (State::Escape, _) => State::Escape,
            (State::Skipped, _) => State::Skipped,
        };
        Some(byte)
    }

    /// A byte of a character that has several.
    fn part(&mut self, byte: u8, out: &mut Vec<u8>) {
        let first = byte >= 0xc0;
        if first {
            self.cut_short(out);
        } else if self.partial.is_empty() {
            out.push(byte);
            return;
        }
        self.partial.push(byte);
        let len = match self.partial[0] {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        if self.partial.len() < len {
            return;
        }
        let c = str::from_utf8(&self.partial)
            .ok()
            .and_then(|s| s.chars().next());
        let Some(c) = c else {
            return self.cut_short(out);
        };
        let mut keep = true;
        if c.is_control() {
            self.marks_left = 0;
        } else {
            match self.width(c) {
                0 => {
                    keep = self.marks_left > 0;
                    self.marks_left = self.marks_left.saturating_sub(1);
                    self.after_mark |= keep;
                }
                width => self.printed(width),
            }
        }
        if keep {
            out.append(&mut self.partial);
        }
        self.partial.clear();
    }

    /// The parser puts a replacement character for one that is not complete.
    fn cut_short(&mut self, out: &mut Vec<u8>) {
        if !self.partial.is_empty() {
            out.append(&mut self.partial);
            self.printed(1);
        }
    }

    fn printed(&mut self, width: usize) {
        if matches!(self.state, State::Text) {
            self.after_mark = false;
            if width == 1 || !self.no_wrap {
                self.marks_left = MARKS;
            }
        }
    }

    fn width(&mut self, c: char) -> usize {
        if in_font(c) {
            return 1;
        }
        self.probe.carriage_return();
        self.probe.input(c);
        let width = self.probe.grid().cursor.point.column.0;
        if width == 0 {
            self.probe.grid_mut()[Line(0)][Column(0)].extra = None;
        }
        width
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
    (cols.clamp(2, MAX_SIDE), rows.clamp(1, MAX_SIDE))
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
        // The pseudo-terminal would quietly start it elsewhere.
        if !cwd.is_dir() {
            let problem = format!("there is no folder {}", cwd.display());
            return Err(io::Error::new(ErrorKind::NotADirectory, problem));
        }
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
        let size = Size {
            cols: cols.into(),
            rows: rows.into(),
        };
        let shared = Arc::new(Shared::new(&size, writes.clone(), wake));
        let terminal = Terminal {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            cwd: cwd.to_owned(),
            shared: Arc::clone(&shared),
            writes,
            lost: (false, false),
            asked_paste: None,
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

    fn send(&mut self, bytes: Vec<u8>) {
        // Full only if the program has stopped reading long ago.
        if let Err(TrySendError::Full(_)) = self.writes.try_send(bytes) {
            self.lost.0 = true;
        }
    }

    /// True once, after input was dropped because the program does not read.
    pub fn take_lost(&mut self) -> bool {
        self.lost.0 && !std::mem::replace(&mut self.lost.1, true)
    }

    pub fn set_theme(&self, theme: Theme) {
        *lock(&self.shared.theme) = theme;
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
        lock(&self.shared.title).clone()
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

    /// Whether the shell, or a shell in it, runs a program, which may be the one that reads.
    pub fn has_child(&self) -> bool {
        self.reader() == Reader::Program
    }

    // shortcut: a program in the background or with a window of its own counts too, as does a shell
    // that is not in `SHELLS`: a paste goes unasked then if the mode is on. What runs inside WSL
    // cannot be seen: a paste of several lines is always asked about there. Ask the console which
    // process reads if that must be exact.
    pub fn reader(&self) -> Reader {
        let (Some(pid), Ok(mut system)) = (self.pid(), System::new()) else {
            return Reader::Shell;
        };
        let kind = ProcessRefreshKind::nothing();
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
        let all: Vec<_> = system
            .processes()
            .values()
            .map(|p| Process {
                pid: p.pid().as_u32(),
                parent: p.parent().map(Pid::as_u32),
                started: p.start_time(),
                name: p.name().to_string_lossy().to_lowercase(),
            })
            .collect();
        reader(pid, &all)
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
            tools::prepare(&mut kill, &[]);
            kill.args(["/T", "/F", "/PID", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if let Ok((mut kill, _group)) = tools::start(&mut kill) {
                kill.wait().ok();
            }
        }
        self.killer.kill().ok();
    }
}

struct Process {
    pid: u32,
    parent: Option<u32>,
    started: u64,
    /// In lower case.
    name: String,
}

/// Those that read commands, and what Windows runs beside them.
const SHELLS: [&str; 12] = [
    "cmd",
    "powershell",
    "pwsh",
    "bash",
    "sh",
    "zsh",
    "fish",
    "nu",
    "wsl",
    "wslhost",
    "conhost",
    "openconsole",
];

/// What may read the input of a terminal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Reader {
    Shell,
    /// Something inside WSL, and no program outside.
    Wsl,
    Program,
}

/// What there is below `shell`.
fn reader(shell: u32, all: &[Process]) -> Reader {
    let mut shells: Vec<_> = all.iter().filter(|p| p.pid == shell).collect();
    let mut next = 0;
    while let Some(&shell) = shells.get(next) {
        next += 1;
        for p in all {
            // An older one is the child of a process that had the same id.
            if p.parent != Some(shell.pid) || p.started < shell.started {
                continue;
            }
            if !SHELLS.contains(&p.name.trim_end_matches(".exe")) {
                return Reader::Program;
            }
            // Ids that were used again could lead in a circle.
            if !shells.iter().any(|s| s.pid == p.pid) {
                shells.push(p);
            }
        }
    }
    if shells
        .iter()
        .any(|p| p.name.trim_end_matches(".exe") == "wsl")
    {
        Reader::Wsl
    } else {
        Reader::Shell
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
    let mut output = Output::default();
    loop {
        let next = match output.parser.sync_timeout().sync_timeout() {
            Some(end) => chunks.recv_timeout(end.saturating_duration_since(Instant::now())),
            None => chunks.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        shared.apply(&mut output, next.as_deref().ok());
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
                // Shift+Enter has no code of its own. Coding agents take this for a new line.
                ("enter", ..) if shift && !alt => return Some(b"\x1b\r".to_vec()),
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

/// What to do with a paste.
#[derive(Debug, PartialEq)]
pub enum Paste {
    Send(Vec<u8>),
    /// The program would take each line end as Enter: ask first, showing this text.
    Ask(String),
}

/// `bracketed` is only what the output said last: a program that crashed leaves it on, and a file
/// that is printed can set it. So it counts only while there is a program besides the shell.
pub fn check_paste(text: &str, bracketed: bool, has_child: bool) -> Paste {
    let text = pasteable(text);
    let line = text.strip_suffix('\r').unwrap_or(&text);
    if bracketed && has_child {
        Paste::Send(encode_paste(&text, true))
    } else if line.contains('\r') {
        Paste::Ask(text.replace('\r', "\n"))
    } else {
        Paste::Send(line.into())
    }
}

/// Whether a paste that the user agreed to is marked as one. Inside WSL that is safe: either a
/// program turned the mode on, or a shell reads that knows the marks.
pub fn mark_agreed_paste(bracketed: bool, reader: Reader) -> bool {
    bracketed && reader != Reader::Shell
}

/// Pasted text as typed input. If the program can tell a paste from typing, nothing in the text
/// can make the paste look finished.
pub fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    let text = pasteable(text);
    if bracketed {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

/// Without control characters, which are keys to a program. Line ends become Enter.
fn pasteable(text: &str) -> String {
    text.replace("\x1b[201~", "")
        .replace("\r\n", "\r")
        .replace('\n', "\r")
        .replace(|c: char| c.is_control() && !matches!(c, '\t' | '\r'), "")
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

    /// Stands in for a `taskkill` that waits for a hung start: the real lock would stop other tests.
    #[derive(Debug)]
    struct Hung;

    impl ChildKiller for Hung {
        fn kill(&mut self) -> io::Result<()> {
            // Not for ever, so that a failure is an assertion.
            thread::sleep(Duration::from_secs(12));
            Ok(())
        }
        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(Hung)
        }
    }

    #[test]
    fn closing_the_window_does_not_wait_for_ever_for_a_terminal() {
        let (dir, mut t) = cmd(&[], 80, 24);
        t.killer = Box::new(Hung);
        let mut ide = crate::app::Ide::new(dir.path().join("config.json"));
        ide.add_terminal(t);
        let mut rt = crate::testing::window(ide);
        let start = Instant::now();
        rt.update(|s, tx| {
            crate::app::on_close_request(s, tx);
            assert!(s.terminals.is_empty());
        });
        let took = start.elapsed().as_secs();
        assert!((2..8).contains(&took), "{took} s");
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
        // What is typed before the shell reads again can get lost.
        wait_for("prompt after Ctrl+C", || {
            let (screen, end) = (t.screen(), if cfg!(windows) { ">" } else { "$" });
            screen.cursor.is_some_and(|(col, row)| {
                let before = text(&screen.rows[usize::from(row)]);
                col > 0 && before.trim_end().ends_with(end)
            })
        });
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
        Output::default().apply(&mut term, bytes);
        term
    }

    /// What a program gets back for its output, given in pieces.
    fn replies(pieces: &[&[u8]]) -> String {
        let (writes, sent) = sync_channel(WRITES);
        let size = Size { cols: 80, rows: 24 };
        let shared = Shared::new(&size, writes, Arc::new(|| ()));
        *shared.theme.lock().unwrap() = Theme {
            fg: [1, 2, 3],
            bg: [0xfa, 0xfb, 0xfc],
            ansi: [[7, 8, 9]; 16],
        };
        let mut output = Output::default();
        for bytes in pieces {
            shared.apply(&mut output, Some(bytes));
        }
        sent.try_iter()
            .map(|b| String::from_utf8(b).unwrap())
            .collect()
    }

    #[test]
    fn queries_are_answered_in_order() {
        assert_eq!(
            replies(&[b"\x1b]11;?\x07"]),
            "\x1b]11;rgb:fafa/fbfb/fcfc\x07"
        );
        assert_eq!(
            replies(&[b"\x1b]10;?\x1b\\"]),
            "\x1b]10;rgb:0101/0202/0303\x1b\\"
        );
        // Programs ask for DA1 last, to learn when no more answers will come.
        assert_eq!(
            replies(&[b"ab\x1b[6n\x1b]4;1;?\x07\x1b[c"]),
            "\x1b[1;3R\x1b]4;1;rgb:0707/0808/0909\x07\x1b[?6c"
        );
        // The program's own colour, and xterm's.
        assert_eq!(
            replies(&[b"\x1b]11;#102030\x07\x1b]11;?\x07"]),
            "\x1b]11;rgb:1010/2020/3030\x07"
        );
        assert_eq!(
            replies(&[b"\x1b]4;110;?\x07"]),
            "\x1b]4;110;rgb:8787/afaf/d7d7\x07"
        );
        // Events that need no answer do not take the place of one.
        let busy = b"\x1b[?1000h\x1b]0;t\x07".repeat(2 * WRITES);
        assert_eq!(replies(&[&[&busy[..], b"\x1b[c"].concat()]), "\x1b[?6c");
        // More than fit are dropped, not kept.
        assert_eq!(replies(&[&b"\x1b[c".repeat(5000)]).len(), WRITES * 5);
    }

    #[test]
    fn long_osc_strings_are_cut() {
        let filter = |pieces: &[&[u8]]| {
            let mut filter = Filter::default();
            let out: Vec<u8> = pieces.iter().flat_map(|p| filter.pass(p)).collect();
            out
        };
        let long = vec![b'x'; 100_000];
        // Never ended, in pieces, and the introducer itself split.
        let out = filter(&[b"a\x1b", b"]0;", &long, &long, &long]);
        assert_eq!(out.len(), 3 + OSC_MAX);
        // It counts from the start again after each way to end one.
        for end in ["\x07", "\x1b\\", "\x18", "\x1a"] {
            let out = filter(&[b"\x1b]0;", &long, end.as_bytes(), b"after\x1b]0;t\x07"]);
            let tail = format!("{end}after\x1b]0;t\x07");
            assert_eq!(out.len(), 2 + OSC_MAX + tail.len());
            assert!(out.ends_with(tail.as_bytes()), "{end:?}");
        }
        // The parser stays in an escape over these, so the filter must too.
        assert!(filter(&[b"\x1b\x00\xff\x1b]", &long]).len() < 2 * OSC_MAX);
        // To the parser the one-character forms do not start or end a string.
        let eight_bit = ["\u{9d}".as_bytes(), &long].concat();
        assert_eq!(filter(&[&eight_bit]), eight_bit);
        assert!(filter(&[b"\x1b]", "\u{9c}".as_bytes(), &long]).len() < 2 * OSC_MAX);
        // Everything else passes as it is, however long.
        let plain = [&long[..], b"\x1b[1m\x1b(B]", &long].concat();
        assert_eq!(filter(&[&plain]), plain);
    }

    #[test]
    fn hostile_output_stays_small() {
        let size = Size { cols: 80, rows: 24 };
        let events = Events::default();
        let mut term = Term::new(config(), &size, events.clone());
        let mut output = Output::default();
        output.apply(&mut term, b"\x1b]0;");
        for _ in 0..20 {
            output.apply(&mut term, &[b't'; CHUNK]);
        }
        output.apply(&mut term, b"\x07");
        output.apply(&mut term, &b"\x1b[22t".repeat(5000));
        // The title that each push has kept.
        output.apply(&mut term, b"\x1b[23t");
        let title = events.0.lock().unwrap().title.take().unwrap();
        assert!(title.starts_with('t') && title.len() <= OSC_MAX);

        // One cell with ever more accents, and one with a few.
        output.apply(&mut term, "e\u{301}\u{302}\r\na".as_bytes());
        for _ in 0..5 {
            output.apply(&mut term, "\u{301}".repeat(10_000).as_bytes());
        }
        let screen = read_screen(&term);
        assert_eq!(screen.rows[0][0].text, "e\u{301}\u{302}");
        assert!(screen.rows[1][0].text.chars().count() <= 1 + MARKS);
    }

    /// The most marks in any cell, the scrollback included, and whether any cell has a link.
    fn kept(term: &Term<VoidListener>) -> (usize, bool) {
        let (mut marks, mut link) = (0, false);
        for line in term.topmost_line().0..term.screen_lines() as i32 {
            for cell in &term.grid()[Line(line)] {
                marks = marks.max(cell.zerowidth().map_or(0, <[char]>::len));
                link |= cell.hyperlink().is_some();
            }
        }
        (marks, link)
    }

    #[test]
    fn links_are_not_kept() {
        let link = |end: &str| format!("\x1b]8;;http://a/{}{end}x\x1b]8;;{end}y", "u".repeat(3000));
        for link in [
            link("\x07"),
            link("\x1b\\"),
            link("\x07").replace("8;;", "8;id=1;"),
        ] {
            for size in [1, 7, link.len()] {
                let mut term = feed(80, 24, b"");
                let mut output = Output::default();
                for piece in link.as_bytes().chunks(size) {
                    output.apply(&mut term, piece);
                }
                assert!(!kept(&term).1);
                assert_eq!(read_screen(&term).rows[0][0].text.trim_end(), "xy");
            }
        }
        // The parser skips control characters inside, so this is a link to it too.
        assert!(!kept(&feed(80, 24, b"\x1b]\x018\x00;;http://a/\x07x")).1);
        // Neither 80 nor a colour with an 8 in it is a link.
        assert_eq!(
            replies(&[b"\x1b]4;8;?\x07"]),
            "\x1b]4;8;rgb:0707/0808/0909\x07"
        );
    }

    #[test]
    fn marks_do_not_pile_up_even_out_of_sight() {
        let mark = "\u{301}";
        let many = mark.repeat(5000);
        let away = "\r\n".repeat(30);
        let (sync, done) = ("\x1b[?2026h", "\x1b[?2026l");
        for attack in [
            format!("e{many}{away}"),
            format!("{sync}e{many}{away}{done}"),
            // Held back until the time limit.
            format!("{sync}e{many}{away}"),
            // Escapes, controls and a string in between.
            format!(
                "e{}{away}",
                format!("{mark}\x1b[0m{mark}\x07\x1bPa\x1b\\").repeat(500)
            ),
            // Goes elsewhere to print, and comes back.
            format!(
                "e{}{away}",
                format!("\x1b[9Gx\x1b[2G{}", mark.repeat(32)).repeat(100)
            ),
            format!("ab{}{away}", format!("\x08{}", mark.repeat(32)).repeat(100)),
            // Repeats the last character.
            format!("e{mark}\x1b[5000b{away}"),
            format!("e{mark}\x1b[5000\x07b{away}"),
            // Wide characters that are not drawn for want of room.
            format!(
                "\x1b[?7l\x1b[80Ge{}{away}",
                format!("\u{6f22}{}", mark.repeat(32)).repeat(100)
            ),
            format!(
                "\x1b[?25;07l\x1b[80Ge{}\x1b[?1007h{away}",
                format!("\x1b[7h\u{6f22}{}", mark.repeat(32)).repeat(100)
            ),
            // Broken characters between.
            format!("e{}{away}", format!("{mark}\u{85}{mark}\x7f").repeat(500)),
        ] {
            for size in [3, attack.len()] {
                let mut term = feed(80, 24, b"");
                let mut output = Output::default();
                for piece in attack.as_bytes().chunks(size) {
                    output.apply(&mut term, piece);
                }
                output.parser.stop_sync(&mut term);
                let marks = kept(&term).0;
                assert!(marks <= MARKS, "{marks} from {attack:.30?}");
            }
        }
    }

    #[test]
    fn shells_in_shells_are_looked_through() {
        let all = |list: &[(u32, u32, u64, &str)]| -> Vec<Process> {
            let process = |&(pid, parent, started, name): &(u32, u32, u64, &str)| Process {
                pid,
                parent: Some(parent),
                started,
                name: name.into(),
            };
            list.iter().map(process).collect()
        };
        let mut list = vec![
            (1, 9, 5, "cmd.exe"),
            (2, 1, 5, "conhost.exe"),
            (3, 1, 6, "pwsh.exe"),
            (4, 3, 7, "bash"),
            // Not below: another one's, and an older one.
            (5, 9, 8, "node.exe"),
            (6, 3, 2, "node.exe"),
        ];
        assert_eq!(reader(1, &all(&list)), Reader::Shell);
        assert_eq!(reader(77, &all(&list)), Reader::Shell);
        list.push((8, 4, 8, "wsl.exe"));
        assert_eq!(reader(1, &all(&list)), Reader::Wsl);
        list.push((7, 4, 8, "node.exe"));
        assert_eq!(reader(1, &all(&list)), Reader::Program);
        // A circle ends.
        let circle = all(&[(1, 2, 5, "sh"), (2, 1, 5, "sh")]);
        assert_eq!(reader(1, &circle), Reader::Shell);
    }

    #[test]
    fn an_agreed_paste_is_marked_if_that_is_understood() {
        // At a bare cmd.exe the mode is left over.
        assert!(!mark_agreed_paste(true, Reader::Shell));
        assert!(mark_agreed_paste(true, Reader::Wsl));
        assert!(mark_agreed_paste(true, Reader::Program));
        assert!(!mark_agreed_paste(false, Reader::Wsl));
    }

    #[test]
    fn huge_counts_do_not_hold_the_screen() {
        for (attack, shown) in [
            ("\x1b[65535b", "x"),
            ("\x1b[00065535;1b", "x"),
            // The parser acts on the control character and reads on.
            ("\x1b[65\x00535b", "x"),
            // Back to a tab stop, of which there are none.
            ("\x1b[3g\x1b[65535Z", "x"),
            ("\x1b[3g\x1b[1000;1Z", "x"),
        ] {
            let mut term = feed(80, 24, b"");
            let start = Instant::now();
            Output::default().apply(&mut term, format!("x{}", attack.repeat(1000)).as_bytes());
            assert!(start.elapsed().as_millis() < 900, "{attack:?}");
            assert_eq!(text(&read_screen(&term).rows[0]).trim_end(), shown);
        }
        // The model takes the first number.
        for (sent, passed) in [
            ("1000;1Z", "1000;1y"),
            ("126:1Z", "126:1y"),
            ("125;1Z", "125;1Z"),
        ] {
            let out = Filter::default().pass(format!("\x1b[{sent}").as_bytes());
            assert_eq!(out, format!("\x1b[{passed}").as_bytes());
        }
        let row = |bytes: &[u8]| text(&read_screen(&feed(80, 24, bytes)).rows[0]);
        assert_eq!(row(b"x\x1b[20by").trim_end(), "x".repeat(21) + "y");
        assert_eq!(row(b"x\x1b[79b"), "x".repeat(80));
        // A tab back, and other sequences with large numbers.
        assert_eq!(row(b"\x1b[20Gab\x1b[2Zc\x1b[99999Gd").trim_end().len(), 80);
    }

    #[test]
    fn a_colour_change_keeps_the_mark() {
        let row = |bytes: &str| {
            let row = text(&read_screen(&feed(80, 24, bytes.as_bytes())).rows[0]);
            row.trim_end().to_owned()
        };
        assert_eq!(row("\u{2764}\x1b[1;31m\u{fe0f}"), "\u{2764}\u{fe0f}");
        // Not once the cursor has moved, even from inside such a sequence.
        for moves in ["\x1b[2G", "\x1b[1\x08m", "\x1b\x08[m"] {
            assert_eq!(row(&format!("ab{moves}\u{301}")), "ab", "{moves:?}");
        }
        // And it is no new count.
        let many = "\x1b[m\u{301}".repeat(100);
        assert_eq!(row(&format!("e{many}")).chars().count(), 1 + MARKS);
    }

    #[test]
    fn text_passes_however_it_is_cut() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{fe0f}";
        let text = format!(
            "a\u{300}\u{e9}\u{6f22}\u{302}{family}\x1b[31m\u{2500}\u{e01}\u{e34}\x1b]0;\u{e9}\x07z"
        );
        let mut bytes = text.into_bytes();
        // Not UTF-8, as the parser gets it: alone, cut short, and before an escape.
        bytes.extend(b"\x85\xffa\xe2\x82b\xc3\x1b[0m\xed\xa0\x80\xf0\x9f\x91\xcc\x81c");
        for size in 1..=bytes.len() {
            let mut filter = Filter::default();
            let out: Vec<u8> = bytes.chunks(size).flat_map(|p| filter.pass(p)).collect();
            assert_eq!(out, bytes, "in pieces of {size}");
        }
    }

    #[test]
    fn a_missing_folder_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        let program = OsStr::new(if cfg!(windows) { "cmd.exe" } else { "/bin/sh" });
        let started = Terminal::spawn_program(program, &[], &gone, 80, 24, Arc::new(|| ()));
        let error = started.err().expect("no error");
        assert_eq!(error.kind(), ErrorKind::NotADirectory);
        assert!(error.to_string().contains("gone"));
    }

    #[test]
    fn lost_input_is_reported_once() {
        let (_dir, mut t) = cmd(&[], 80, 24);
        assert!(!t.take_lost());
        // Nobody takes from this one, as if the program had stopped reading.
        let (writes, _stuck) = sync_channel(1);
        t.writes = writes;
        t.write(b"a");
        assert!(!t.take_lost());
        t.write(b"b");
        assert!(t.take_lost());
        t.write(b"c");
        assert!(!t.take_lost());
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
        // A new line in the prompts of coding agents, as with Alt.
        let shift_enter = encode_key("enter", false, false, true, false);
        assert_eq!(shift_enter.unwrap(), b"\x1b\r");
        assert_eq!(
            encode_key("enter", false, true, true, false).unwrap(),
            b"\x1b\r"
        );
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
        // Ctrl+C, Backspace, Escape and the like are keys, not text.
        let keys = "a\x03\x08\x00\x7f\u{9b}\u{85}\x0b\x0c\tb\r\nc\u{e9}";
        assert_eq!(encode_paste(keys, false), "a\tb\rc\u{e9}".as_bytes());
        assert_eq!(
            encode_paste(keys, true),
            "\x1b[200~a\tb\rc\u{e9}\x1b[201~".as_bytes()
        );
        assert_eq!(encode_paste("x\x1b[31m", false), b"x[31m");
    }

    #[test]
    fn a_paste_never_presses_enter_unasked() {
        let send = |bytes: &[u8]| Paste::Send(bytes.to_vec());
        assert_eq!(check_paste("dir", false, false), send(b"dir"));
        for one_line in ["dir\n", "dir\r\n", "dir\r", "dir\x03\n"] {
            assert_eq!(
                check_paste(one_line, false, false),
                send(b"dir"),
                "{one_line:?}"
            );
        }
        assert_eq!(
            check_paste("a\r\n\x1bb\n", false, false),
            Paste::Ask("a\nb\n".into())
        );
        for several in ["a\n\n", "\ndir", "a\x00\rb"] {
            let asked = matches!(check_paste(several, false, false), Paste::Ask(_));
            assert!(asked, "{several:?}");
        }
        // The program sees that these lines were pasted.
        assert_eq!(
            check_paste("a\nb\n", true, true),
            send(b"\x1b[200~a\rb\r\x1b[201~")
        );
        // It does not if only the shell is there, or if it never said so.
        for (bracketed, has_child) in [(true, false), (false, true)] {
            let asked = check_paste("a\nb\n", bracketed, has_child);
            assert_eq!(asked, Paste::Ask("a\nb\n".into()));
        }
        assert_eq!(check_paste("a\n", true, false), send(b"a"));
        assert_eq!(check_paste("", false, false), send(b""));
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
