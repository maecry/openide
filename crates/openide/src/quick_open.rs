//! The box at the top of the window: go to a file, run a command, go to a line, pick a model, a
//! branch, one of the places that a language server named, or a new name for a symbol.

use std::cmp::Reverse;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError, channel};

use rune::{Align, El, KeyEvent, Side, TextEdit, Tx, icon, text};
use rune_kit::headless::score_combobox_match;
use rune_kit::list_nav::{NavAction, NavPolicy};
use rune_kit::{Kit, PopupItem, PopupList, Radius, TextInput};

use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, Ide, Overlay, Wake};
use crate::commands::{Commands, chord_label};
use crate::explorer;
use crate::ext::commands::ROW;
use crate::icons::for_file;
use crate::lsp::edits::new_name;
use crate::settings;

/// More rows than anyone scrolls through; typing narrows them.
const MAX_ROWS: usize = 200;

const OPEN_SETTINGS: &str = "workbench.action.openSettings";

/// The files of the open folder, listed on another thread.
#[derive(Default)]
pub struct FileList {
    paths: Vec<String>,
    building: Option<Receiver<Vec<String>>>,
    /// Something changed on disk since the list was started.
    pub stale: bool,
    /// Another list was asked for while this one is made.
    again: bool,
}

impl FileList {
    pub fn paths(&self) -> &[String] {
        &self.paths
    }

    /// Whether the file was there when the list was made. `None` before there is a list.
    pub fn has(&self, id: &str) -> Option<bool> {
        let listed = self.building.is_none() || !self.paths.is_empty();
        listed.then(|| self.paths.binary_search_by(|p| p.as_str().cmp(id)).is_ok())
    }

    /// Lists again, after the list that is being made if there is one. The old list stays until the
    /// new one arrives.
    pub fn build(&mut self, root: PathBuf, wake: Wake) {
        if self.building.is_some() {
            self.again = true;
            return;
        }
        self.again = false;
        let (tx, rx) = channel();
        self.building = Some(rx);
        self.stale = false;
        std::thread::spawn(move || {
            // Entries that cannot be read are left out.
            let mut paths: Vec<String> = explorer::walker(&root)
                .build()
                .flatten()
                .filter(|e| {
                    let kind = e.file_type();
                    kind.is_some_and(|t| t.is_file() || t.is_symlink()) && !explorer::is_folder(e)
                })
                .filter_map(|e| Some(explorer::id_of(e.path().strip_prefix(&root).ok()?)))
                .collect();
            paths.sort();
            if tx.send(paths).is_ok() {
                wake();
            }
        });
    }

    /// Takes a finished list. True if there was one.
    fn pump(&mut self) -> bool {
        match self.building.as_ref().map(Receiver::try_recv) {
            Some(Ok(paths)) => {
                self.paths = paths;
                self.building = None;
                true
            }
            Some(Err(TryRecvError::Disconnected)) => {
                self.building = None;
                false
            }
            Some(Err(TryRecvError::Empty)) | None => false,
        }
    }
}

#[derive(Default)]
pub struct Picker {
    pub input: TextEdit,
    pub active: usize,
    pub rows: Vec<Row>,
}

pub struct Row {
    /// What `choose` gets: a path, a command id (with `ROW` before that of an extension), a place in the file, a model's index, a branch, the index of
    /// a place in `Lsp::places`, or a symbol's new name.
    pub id: String,
    pub label: String,
    pub detail: String,
    pub keys: Option<String>,
}

impl Ide {
    /// Right after the user's own files got other names: a file that is not in the list counts as
    /// an agent's new one, and undoing that deletes it.
    pub fn list_files_again(&mut self) {
        if let Some(root) = self.folder.clone() {
            self.file_list.build(root, self.wake_handle());
        }
    }

    pub fn quick_open(&mut self) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        if self.file_list.stale {
            self.file_list.build(root, self.wake_handle());
        }
        self.show_picker(Overlay::QuickOpen);
    }

    /// `kind` is a variant of `Overlay` that holds a picker.
    pub fn show_picker(&mut self, kind: fn(Picker) -> Overlay) {
        self.overlay = kind(Picker::default());
        self.fill_picker();
        self.effects.push(Effect::Focus("quick-open/input"));
    }

    pub fn close_picker(&mut self) {
        let back = match self.overlay {
            Overlay::Models(_) => self.after_model_pick(),
            Overlay::Branches(_) => self.keyboard,
            _ => "editor/code",
        };
        self.overlay = Overlay::None;
        self.effects.push(Effect::Focus(back));
    }

    /// Who picked a model goes on to write to the agent, not in the open file.
    fn after_model_pick(&self) -> &'static str {
        if self.right.is_open() {
            "agent/input"
        } else {
            "editor/code"
        }
    }

    /// Finds the rows for what is typed.
    pub fn fill_picker(&mut self) {
        let rows = match &self.overlay {
            Overlay::QuickOpen(p) => {
                let paths = self.file_list.paths();
                fuzzy_rank(&p.input.text, paths)
                    .into_iter()
                    .take(MAX_ROWS)
                    .map(|i| {
                        let (dir, name) = paths[i].rsplit_once('/').unwrap_or(("", &paths[i]));
                        Row {
                            id: paths[i].clone(),
                            label: name.to_owned(),
                            detail: dir.to_owned(),
                            keys: None,
                        }
                    })
                    .collect()
            }
            Overlay::Palette(p) => {
                // An empty title is an answer to a question, such as closing without saving.
                let listed: Vec<_> = self
                    .commands
                    .all()
                    .iter()
                    .filter(|c| !c.title.is_empty())
                    .collect();
                let titles: Vec<_> = listed.iter().map(|c| c.title.to_owned()).collect();
                let own = fuzzy_rank(&p.input.text, &titles).into_iter().map(|i| Row {
                    id: listed[i].id.to_owned(),
                    label: titles[i].clone(),
                    detail: String::new(),
                    keys: self.commands.keys_for(listed[i].id).map(str::to_owned),
                });
                let typed = p.input.text.trim().to_lowercase();
                let is_loose = |title: &str| !title.to_lowercase().contains(&typed);
                let more: Vec<_> = self.extension_rows().collect();
                let titles: Vec<_> = more.iter().map(|c| c.title.clone()).collect();
                let mut ranked = fuzzy_rank(&p.input.text, &titles);
                ranked.sort_by_cached_key(|i| is_loose(&titles[*i]));
                let more = ranked.into_iter().take(MAX_ROWS).map(|i| Row {
                    id: format!("{ROW}{}", more[i].id),
                    label: more[i].title.clone(),
                    detail: format!("Extension: {}", more[i].from),
                    keys: None,
                });
                // Those with the words as typed come first, whosever they are. Of the same kind ours are always above:
                // a title may look like one of them.
                let mut rows: Vec<_> = own.chain(more).collect();
                rows.sort_by_cached_key(|r| is_loose(&r.label));
                rows
            }
            Overlay::GoToLine(p) => parse_place(&p.input.text)
                .filter(|_| self.active.is_some())
                .map(|(line, column)| Row {
                    id: format!("{line}:{column}"),
                    label: format!("Go to line {line}, column {column}"),
                    detail: String::new(),
                    keys: None,
                })
                .into_iter()
                .collect(),
            Overlay::Models(p) => {
                let entries = settings::picker_entries(&self.cfg);
                let mut rows: Vec<_> = fuzzy_rank(&p.input.text, &entries)
                    .into_iter()
                    .take(MAX_ROWS)
                    .map(|i| Row {
                        id: i.to_string(),
                        label: entries[i].clone(),
                        detail: String::new(),
                        keys: None,
                    })
                    .collect();
                rows.push(Row {
                    id: OPEN_SETTINGS.to_owned(),
                    label: "Manage providers".to_owned(),
                    detail: String::new(),
                    keys: self.commands.keys_for(OPEN_SETTINGS).map(str::to_owned),
                });
                rows
            }
            Overlay::Branches(p) => {
                let names = match &self.scm.branches {
                    Some(Ok(names)) => &names[..],
                    _ => &[],
                };
                let head = self.scm.head.as_deref();
                fuzzy_rank(&p.input.text, names)
                    .into_iter()
                    .take(MAX_ROWS)
                    .map(|i| Row {
                        id: names[i].clone(),
                        label: visible(&names[i]),
                        detail: match head == Some(&names[i]) {
                            true => "Current branch".to_owned(),
                            false => String::new(),
                        },
                        keys: None,
                    })
                    .collect()
            }
            Overlay::Places(p) => self.place_rows(&p.input.text, MAX_ROWS),
            Overlay::RenameSymbol(p) => new_name(&p.input.text)
                .map(|name| Row {
                    id: name.to_owned(),
                    label: format!("Rename to {}", visible(name)),
                    detail: String::new(),
                    keys: None,
                })
                .into_iter()
                .collect(),
            _ => return,
        };
        if let Some(p) = self.picker_mut() {
            p.rows = rows;
            p.active = 0;
        }
    }

    fn picker_mut(&mut self) -> Option<&mut Picker> {
        match &mut self.overlay {
            Overlay::QuickOpen(p)
            | Overlay::Palette(p)
            | Overlay::GoToLine(p)
            | Overlay::Models(p)
            | Overlay::Branches(p)
            | Overlay::Places(p)
            | Overlay::RenameSymbol(p) => Some(p),
            _ => None,
        }
    }

    pub fn pump_file_list(&mut self) -> bool {
        let hit = self.file_list.pump();
        if self.file_list.again
            && self.file_list.building.is_none()
            && let Some(root) = self.folder.clone()
        {
            self.file_list.build(root, self.wake_handle());
        }
        if hit && matches!(self.overlay, Overlay::QuickOpen(_)) {
            self.fill_picker();
        }
        hit
    }

    /// Puts the caret at a place counted from 1, or the nearest there is.
    pub fn go_to(&mut self, line: usize, column: usize) {
        let Some(i) = self.active else { return };
        let edit = &mut self.docs[i].text;
        let mut start = 0;
        for _ in 1..line {
            match edit.text[start..].find('\n') {
                Some(n) => start += n + 1,
                None => break,
            }
        }
        let line = edit.text[start..].split('\n').next().unwrap_or("");
        let within = line
            .char_indices()
            .nth(column - 1)
            .map_or(line.len(), |(at, _)| at);
        edit.set_caret(start + within);
    }
}

/// Acts on the row `id` and closes the box. The caller runs the effects.
pub fn choose(s: &mut Ide, id: &str) {
    match std::mem::replace(&mut s.overlay, Overlay::None) {
        Overlay::QuickOpen(_) => {
            let file = s.folder.as_ref().map(|folder| folder.join(id));
            s.note_place();
            let open = match s.cfg.preview_from_quick_open.is_on() {
                true => Ide::preview_for_user,
                false => Ide::open_for_user,
            };
            if !file.is_some_and(|file| open(s, &file)) {
                // Rune would give the keyboard back to the editor, which shows another file.
                s.effects.push(Effect::Blur);
            }
        }
        Overlay::Palette(_) => {
            // First, so that a command can send the keyboard elsewhere.
            s.effects.push(Effect::Focus("editor/code"));
            // Not where it was before the palette opened.
            s.keyboard = EDITOR;
            s.back = EDITOR;
            match id.strip_prefix(ROW) {
                Some(id) => s.choose_extension_command(id),
                None => _ = Commands::run(s, id),
            }
        }
        Overlay::GoToLine(_) => {
            if let Some((line, column)) = parse_place(id) {
                s.note_place();
                s.go_to(line, column);
            }
            s.effects.push(Effect::Focus("editor/code"));
        }
        Overlay::Models(_) => {
            s.effects.push(Effect::Focus(s.after_model_pick()));
            if id == OPEN_SETTINGS {
                Commands::run(s, id);
            } else if let Ok(i) = id.parse() {
                let picked = settings::models(&s.cfg).nth(i);
                if let Some((p, m)) = picked.map(|(p, m)| (p.name.clone(), m.clone())) {
                    s.use_model(&p, &m);
                }
            }
        }
        Overlay::Branches(_) => {
            s.effects.push(Effect::Focus(s.keyboard));
            s.switch_branch(id);
        }
        Overlay::Places(p) => match id.parse() {
            Ok(i) => s.go_to_place(i),
            // The row that says how many more there are.
            Err(_) => s.overlay = Overlay::Places(p),
        },
        Overlay::RenameSymbol(_) => {
            s.effects.push(Effect::Focus(EDITOR));
            s.rename_symbol(id);
        }
        other => s.overlay = other,
    }
}

fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let Some(p) = s.picker_mut() else {
        return false;
    };
    if p.input.preedit().is_some() {
        return false;
    }
    match NavPolicy::search_list(false).decode(ev, 10) {
        Some(NavAction::Move { step, .. }) => {
            if let Some(to) = step.target(Some(p.active), p.rows.len(), true) {
                p.active = to;
            }
        }
        Some(NavAction::Activate) => {
            if let Some(id) = p.rows.get(p.active).map(|r| r.id.clone()) {
                choose(s, &id);
            }
        }
        Some(NavAction::Escape) => s.close_picker(),
        _ => return false,
    }
    s.run_effects(tx);
    true
}

/// Draws the open picker under the element keyed `window/top`.
pub fn view(s: &Ide, k: &'static Kit, layer: &mut Vec<El>) {
    let (p, placeholder, empty) = match &s.overlay {
        Overlay::QuickOpen(p) if s.file_list.paths.is_empty() && s.file_list.building.is_some() => {
            (p, "Go to file", "Listing files")
        }
        Overlay::QuickOpen(p) => (p, "Go to file", "No matching files"),
        Overlay::Palette(p) => (p, "Run a command", "No matching commands"),
        Overlay::GoToLine(p) => (p, "Go to line", "Type a line number, or line:column"),
        Overlay::Models(p) => (p, "Select a model", "No models"),
        Overlay::Branches(p) => {
            let empty = match &s.scm.branches {
                None => "Listing branches",
                Some(Ok(_)) => "No matching branches",
                Some(Err(why)) => why,
            };
            (p, "Switch to a branch", empty)
        }
        Overlay::Places(p) => (p, "Go to one of these places", "No matching places"),
        Overlay::RenameSymbol(p) => (p, "New name", "Type a name of at most 200 bytes"),
        _ => return,
    };
    let files = matches!(s.overlay, Overlay::QuickOpen(_));
    let input = TextInput::new(&p.input)
        .plain()
        .width(None)
        .placeholder(placeholder)
        .label(placeholder)
        .on_edit_opt(|s: &mut Ide| s.picker_mut().map(|p| &mut p.input))
        .on_change(|s: &mut Ide, _: &mut Tx| s.fill_picker())
        .on_key_preview(on_key)
        .build(k)
        .key("quick-open/input");
    let rows = p.rows.iter().map(|r| {
        let mut item = PopupItem::new(&r.id, &r.label).description(&r.detail);
        if r.id.starts_with(ROW) {
            // However long its title is, the extension's name has room.
            let title = text(r.label.clone()).font(k.ty.ui).color(k.c.text_base);
            item = item.label_with(title.truncate().max_w(340.0));
        }
        if files {
            item = item.leading(icon(for_file(&r.label), 16.0).a11y_hidden());
        }
        if let Some(keys) = &r.keys {
            item = item.trailing(
                text(chord_label(keys))
                    .font(k.ty.small)
                    .color(k.c.text_faint),
            );
        }
        item
    });
    let k = &Kit {
        radius: Radius {
            md: k.radius.lg,
            ..k.radius
        },
        ..k.clone()
    };
    PopupList::new("quick-open/list", "window/top")
        .anchored("window/top", Side::Bottom, Align::Center, 6.0)
        .width(600.0)
        .max_height(360.0)
        .header(input)
        .label(placeholder)
        .items(rows)
        .active((!p.rows.is_empty()).then_some(p.active))
        .empty_message(empty)
        .on_choose(|s: &mut Ide, id: &str, tx: &mut Tx| {
            choose(s, id);
            s.run_effects(tx);
        })
        .on_close(Ide::close_picker)
        .build(k, layer);
}

/// Which `paths` hold the query's characters in order, best first: by file name before by folder,
/// then by rune-kit's score, then the shorter path.
pub fn fuzzy_rank(query: &str, paths: &[String]) -> Vec<usize> {
    let query: String = query
        .replace('\\', "/")
        .to_lowercase()
        .split_whitespace()
        .collect();
    if query.is_empty() {
        return (0..paths.len()).collect();
    }
    let mut hits: Vec<_> = paths
        .iter()
        .enumerate()
        .filter_map(|(i, path)| {
            let name = path.rsplit('/').next().unwrap_or(path);
            let in_name = score_combobox_match(&query, name);
            let score = in_name.or_else(|| score_combobox_match(&query, path))?;
            Some((Reverse((in_name.is_some(), score)), path.len(), i))
        })
        .collect();
    hits.sort_unstable();
    hits.into_iter().map(|(_, _, i)| i).collect()
}

/// "12" or "12:5", counted from 1.
fn parse_place(typed: &str) -> Option<(usize, usize)> {
    let (line, column) = typed.trim().split_once(':').unwrap_or((typed.trim(), ""));
    let line = line.parse().ok().filter(|n| *n > 0)?;
    let column = column.parse().ok().filter(|n| *n > 0).unwrap_or(1);
    Some((line, column))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::run_command;
    use crate::commands::Place;
    use crate::save::Then;
    use crate::testing::{Fixture, click, place, window};

    fn paths(p: &[&str]) -> Vec<String> {
        p.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn a_notice_about_a_server_leaves_the_keyboard_in_the_picked_file() {
        let mut f = Fixture::new(&["a.rs"]);
        let own = openide_agent::config::ServerConfig {
            command: "tools/x".into(),
            extensions: vec!["rs".into()],
            ..Default::default()
        };
        f.ide.cfg.language_servers.push(own);
        let mut pick = |id: &str| {
            f.ide.overlay = Overlay::QuickOpen(Picker::default());
            f.ide.effects.clear();
            choose(&mut f.ide, id);
            assert!(f.ide.notice.is_some());
            (f.ide.docs.len(), f.ide.effects.contains(&Effect::Blur))
        };
        assert_eq!(pick("a.rs"), (1, false));
        assert_eq!(pick("gone.rs"), (1, true));
    }

    #[test]
    fn rank_prefers_file_names() {
        let p = paths(&["docs/domain.md", "src/main.rs"]);
        assert_eq!(fuzzy_rank("main", &p), [1, 0]);
        assert_eq!(fuzzy_rank("MAIN", &p), fuzzy_rank("main", &p));
        // A folder that fits perfectly still comes after a file name.
        let p = paths(&["main/x.rs", "src/my_admin.rs"]);
        assert_eq!(fuzzy_rank("main", &p), [1, 0]);
        let p = paths(&["deep/er/lib.rs", "a/lib.rs"]);
        assert_eq!(fuzzy_rank("lib", &p), [1, 0]);
    }

    #[test]
    fn rank_matches_in_order_across_folders() {
        let p = paths(&["src/main.rs", "Cargo.toml"]);
        assert_eq!(fuzzy_rank("srmn", &p), [0]);
        assert_eq!(fuzzy_rank(r"src\main", &p), [0]);
        assert_eq!(fuzzy_rank("carg", &p), [1]);
        assert!(fuzzy_rank("xyz", &p).is_empty());
    }

    #[test]
    fn empty_query_keeps_the_order() {
        assert_eq!(fuzzy_rank("", &paths(&["b", "a"])), [0, 1]);
        assert_eq!(fuzzy_rank("  ", &paths(&["b", "a"])), [0, 1]);
    }

    #[test]
    fn a_list_asked_for_during_another_comes_after_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "").unwrap();
        let mut ide = Ide::new(dir.path().join("cfg/config.json"));
        ide.folder = Some(dir.path().to_owned());
        let (tx, rx) = channel();
        ide.file_list.building = Some(rx);
        for _ in 0..3 {
            let wake = ide.wake_handle();
            ide.file_list.build(dir.path().to_owned(), wake);
        }
        // The first one still runs, and nothing beside it.
        tx.send(paths(&["first"])).unwrap();
        assert!(ide.pump_file_list());
        assert_eq!(ide.file_list.paths(), ["first"]);
        assert!(ide.file_list.building.is_some());
        let start = std::time::Instant::now();
        while !ide.pump_file_list() {
            assert!(start.elapsed().as_secs() < 30, "nothing arrived");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(ide.file_list.paths(), ["a.txt"]);
        assert!(ide.file_list.building.is_none());
    }

    #[test]
    fn place_reads_line_and_column() {
        assert_eq!(parse_place("12"), Some((12, 1)));
        assert_eq!(parse_place(" 3:7 "), Some((3, 7)));
        assert_eq!(parse_place("3:"), Some((3, 1)));
        assert_eq!(parse_place(""), None);
        assert_eq!(parse_place("x"), None);
        assert_eq!(parse_place("0"), None);
    }

    /// The window with `a.txt` open and edited, and the palette opened from the element `from`.
    fn palette_from(from: &'static str) -> (Fixture, rune::Runtime<Ide>) {
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("b.txt");
        f.open("a.txt");
        f.edit();
        let ide = std::mem::replace(&mut f.ide, Ide::new("none".into()));
        let mut rt = window(ide);
        rt.update(|_, tx| tx.focus(from, false));
        rt.frame(0.1);
        rt.update(|s, tx| run_command(s, "workbench.action.showCommands", tx));
        rt.frame(0.3);
        assert_eq!(rt.state.keyboard, from);
        (f, rt)
    }

    fn pick(rt: &mut rune::Runtime<Ide>, id: &str) {
        rt.update(|s, tx| {
            choose(s, id);
            s.run_effects(tx);
        });
        rt.frame(0.5);
    }

    #[test]
    fn save_as_from_the_palette_leaves_the_keyboard_in_the_new_file() {
        let (f, mut rt) = palette_from("agent/input");
        rt.update(|s, _| {
            choose(s, "workbench.action.files.saveAs");
            // The dialog of the system.
            let ask = s.effects.pop();
            assert!(matches!(ask, Some(Effect::PickSavePath { .. })));
        });
        rt.update(|s, tx| s.run_effects(tx));
        rt.frame(0.5);
        let doc = rt.state.active_doc().unwrap().path.clone();
        rt.update(|s, tx| {
            s.save_as(&doc, &f.path("n.txt"), Then::Stay);
            // Another path is another editor, which has the keyboard only if it is given to it.
            assert_eq!(s.effects, [Effect::Focus("editor/code")]);
            s.run_effects(tx);
        });
        assert_eq!(place(&mut rt), Place::Editor);
    }

    #[test]
    fn closing_from_the_palette_ends_in_the_editor_also_after_the_question() {
        let (_f, mut rt) = palette_from("explorer/tree");
        pick(&mut rt, "workbench.action.closeActiveEditor");
        assert!(matches!(rt.state.overlay, Overlay::Confirm(_)));
        click(&mut rt, "confirm/openide.close.discard");
        rt.frame(0.5);
        assert_eq!(rt.state.docs.len(), 1);
        assert_eq!(place(&mut rt), Place::Editor);
    }
}
