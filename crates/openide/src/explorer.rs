//! The file tree of the open folder. Folders are read when they are first opened.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ignore::gitignore::Gitignore;
use ignore::{DirEntry, WalkBuilder};
use openide_agent::tools::{self, has_plain_rules, in_git_repo};
use openide_agent::workspace::{Workspace, is_temp};
use rune::{DragPayload, El, PayloadHover, Tx, col, el, row, text};
use rune_kit::{
    Collapsible, ControlSize, FileNode, IconButton, IconButtonVariant, Kit, MenuItem, Tree,
    TreeItem, TreeModel, context_menu, natural_cmp,
};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Confirm, Effect, Ide, Overlay, Side, entry_path, name, run_command, side_title};
use crate::doc::Doc;
use crate::file_ops::rename_new;
use crate::follow::moved_path;
use crate::icons::{for_file, for_folder};
use crate::save::same_file;

/// Ends the id of the row a new file's name is typed in. A real path never holds `//`.
const NEW: &str = "//new";
/// The same for a new folder.
const NEW_DIR: &str = "//newdir";
/// What a dragged row carries: its id.
pub struct DraggedEntry(pub String);

/// Node ids are paths from the root, with `/` between names.
pub type Files = TreeModel<FileNode<()>>;

/// A tree with the root's own entries loaded.
pub fn open(root: &Path) -> Result<Files, ignore::Error> {
    let mut files = Files::new().key("explorer/tree");
    load(&mut files, root, None).map(|()| files)
}

/// Visits what the app shows of the opened folder: everything but `hidden` and what git ignores.
pub fn walker(root: &Path) -> WalkBuilder {
    walker_in(root, |_| true)
}

/// The same for what `wanted` lets through.
pub fn walker_in(
    root: &Path,
    wanted: impl Fn(&DirEntry) -> bool + Send + Sync + 'static,
) -> WalkBuilder {
    let shown = move |e: &DirEntry| !hidden(e.file_name()) && wanted(e);
    let mut walk = tools::walk(root, in_git_repo(root), shown);
    walk.ignore(false);
    walk
}

/// Whether a click opens this as a folder. Where a link leads is not looked at on Windows, as it may
/// be another computer.
pub fn is_folder(entry: &DirEntry) -> bool {
    entry.file_type().is_some_and(|t| {
        #[cfg(windows)]
        let link = std::os::windows::fs::FileTypeExt::is_symlink_dir(&t);
        #[cfg(not(windows))]
        let link = t.is_symlink() && entry.path().is_dir();
        t.is_dir() || link
    })
}

/// What the app never shows, by name: `.git`, and what a crash left of a `bulk::write_whole`.
pub fn hidden(name: &OsStr) -> bool {
    name == ".git" || is_temp(name)
}

/// The id of a path from the root.
pub fn id_of(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Adds the entries of folder `id` (`None` for the root), without `.git` and what git ignores.
pub fn load(files: &mut Files, root: &Path, id: Option<&str>) -> Result<(), ignore::Error> {
    let dir = id.map_or(root.to_owned(), |id| root.join(id));
    let git = in_git_repo(root);
    // Asked about `root`: links above the user's home do not count for a folder below it.
    let no_rules = tools::no_rules_by(root).is_some();
    // Without git the walk knows no rules from above `dir`, so those up to the root are applied here,
    // the nearest first. Those of `dir` itself come first of all: they can take back one from above.
    let rules: Vec<_> = dir
        .ancestors()
        .take_while(|above| !git && !no_rules && above.starts_with(root))
        .filter(|above| has_plain_rules(above))
        .map(|above| Gitignore::new(above.join(".gitignore")).0)
        .collect();
    let hidden = |path: &Path, is_dir| {
        let mut found = rules.iter().map(|r| r.matched(path, is_dir));
        found.find(|m| !m.is_none()).is_some_and(|m| m.is_ignore())
    };
    // The rules of the folders in it are not read, so one with a link there can show.
    let mut walk = tools::walk(&dir, git, |_| true);
    if no_rules {
        walk.git_ignore(false);
    }
    let walk = walk
        .ignore(false)
        .filter_entry(|e| e.depth() == 0 || !self::hidden(e.file_name()))
        .max_depth(Some(1))
        .build();
    let mut nodes = Vec::new();
    for entry in walk {
        let entry = entry?;
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        if entry.depth() == 0 || hidden(entry.path(), is_dir) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = id.map_or(name.clone(), |id| format!("{id}/{name}"));
        let dir = is_folder(&entry);
        nodes.push(FileNode {
            name,
            path,
            dir,
            data: (!dir).then_some(()),
        });
    }
    nodes.sort_by(order);
    for node in nodes {
        insert(files, id, node);
    }
    Ok(())
}

fn insert(files: &mut Files, parent: Option<&str>, node: FileNode<()>) {
    if node.dir {
        files.insert_branch(parent, node.path.clone(), node);
    } else {
        files.insert(parent, node.path.clone(), node);
    }
}

/// The folder that holds `id`, "" for the root.
fn parent_id(id: &str) -> &str {
    id.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// What is being named, then folders, then files.
fn order(a: &FileNode<()>, b: &FileNode<()>) -> Ordering {
    let named = |id: &str| id.ends_with(NEW) || id.ends_with(NEW_DIR);
    let rank = |n: &FileNode<()>| (!named(&n.path), !n.dir);
    rank(a)
        .cmp(&rank(b))
        .then_with(|| natural_cmp(&a.name, &b.name))
}

/// The ids of all folders in the tree, and "" for the root.
pub fn folders(files: &Files) -> Vec<String> {
    let mut found = vec![String::new()];
    let mut at = 0;
    while at < found.len() {
        let id = (at > 0).then(|| found[at].clone());
        let folders = files.children(id.as_deref()).filter(|c| files.is_branch(c));
        found.extend(folders.map(str::to_owned));
        at += 1;
    }
    found
}

/// Whether `to` is the entry `from` itself, under another case of its name on a disk that does not
/// tell cases apart. Links are not followed: a link and what it leads to are two entries.
fn same_entry(from: &Path, to: &Path) -> bool {
    let another_case =
        from.parent() == to.parent() && name(from).to_lowercase() == name(to).to_lowercase();
    // Where case counts, the folder lists `to` as an entry of its own.
    another_case
        && to
            .parent()
            .and_then(|dir| fs::read_dir(dir).ok())
            .is_some_and(|mut all| {
                all.all(|e| e.is_ok_and(|e| Some(&*e.file_name()) != to.file_name()))
            })
}

/// Reads the loaded folders for which `stale` holds (by id, "" for the root) again. Open folders
/// stay open and the selected row stays selected.
pub fn refresh(files: &mut Files, root: &Path, stale: impl Fn(&str) -> bool) {
    // A `TreeModel` cannot drop a row, so this builds another.
    let mut new = Files::new().key("explorer/tree");
    let mut folders = vec![None::<String>];
    while let Some(id) = folders.pop() {
        let id = id.as_deref();
        // What cannot be read stays as it was; if it is gone, its parent no longer lists it.
        if !stale(id.unwrap_or("")) || load(&mut new, root, id).is_err() {
            for child in files.children(id) {
                if let Some(node) = files.get(child) {
                    insert(&mut new, id, node.clone());
                }
            }
        }
        let loaded = |c: &&str| new.is_branch(c) && (files.has_children(c) || files.is_expanded(c));
        let children: Vec<_> = new.children(id).filter(loaded).map(str::to_owned).collect();
        for child in children {
            new.set_expanded(&child, files.is_expanded(&child));
            folders.push(Some(child));
        }
    }
    if let Some(id) = files.selected().next() {
        new.select(id);
    }
    *files = new;
}

/// The real path of entry `id`, which must be in the opened folder. If it is a link, the link and
/// not what it leads to.
pub fn entry(ws: &Workspace, id: &str) -> io::Result<PathBuf> {
    let dir = ws.resolve(parent_id(id)).map_err(io::Error::other)?;
    let path = dir.join(name(Path::new(id)));
    path.symlink_metadata().map(|_| path)
}

/// Not a link: Rune hands the path to Windows' shell, and nothing says that the shell never goes
/// through a link to what it leads to.
pub fn deletable(path: PathBuf) -> io::Result<PathBuf> {
    if path.symlink_metadata()?.is_symlink() {
        return Err(io::Error::other(
            "it is a link. Remove it in the terminal, so that what it leads to stays",
        ));
    }
    Ok(path)
}

/// The real paths of entry `old`, if there is one, and of `name` in folder `dir`. Fails if either
/// is not in the opened folder.
fn named(
    root: &Path,
    old: Option<&str>,
    dir: &str,
    name: &str,
) -> io::Result<(Option<PathBuf>, PathBuf)> {
    let ws = Workspace::new(root)?;
    let from = old.map(|id| entry(&ws, id)).transpose()?;
    let to = ws.resolve(dir).map_err(io::Error::other)?.join(name);
    // This follows a link, which another case of its own name still is.
    if !from.as_ref().is_some_and(|from| same_entry(from, &to)) {
        (ws.resolve_new(&to.to_string_lossy())).map_err(io::Error::other)?;
    }
    Ok((from, to))
}

impl Ide {
    pub fn refresh_stale_folders(&mut self) {
        let stale = std::mem::take(&mut self.stale_folders);
        if let Some(root) = &self.folder {
            refresh(&mut self.files, root, |id| stale.contains(id));
        }
    }

    /// Reads a folder that is opened for the first time.
    pub fn load_folder(&mut self, id: &str) {
        if !self.files.has_children(id)
            && let Some(root) = &self.folder
            && let Err(e) = load(&mut self.files, root, Some(id))
        {
            self.notice = Some(format!("Could not read {id}: {e}"));
        }
    }

    pub fn selected_id(&self) -> Option<String> {
        self.files.selected().next().map(str::to_owned)
    }

    /// The selected folder, or that of the selected file. `None` for the root.
    pub fn selected_folder(&self) -> Option<String> {
        let id = self.selected_id()?;
        if self.files.is_branch(&id) {
            Some(id)
        } else {
            self.files.parent(&id).map(str::to_owned)
        }
    }

    pub fn new_file(&mut self) {
        self.name_new(NEW);
    }

    pub fn new_folder(&mut self) {
        if !self.refuse_writing() {
            self.name_new(NEW_DIR);
        }
    }

    /// Reads all of the tree from disk again.
    pub fn refresh_explorer(&mut self) {
        self.drop_typed_name();
        self.file_list.stale = true;
        self.stale_folders.extend(folders(&self.files));
        self.refresh_stale_folders();
    }

    pub fn collapse_folders(&mut self) {
        self.drop_typed_name();
        self.files.collapse_all();
    }

    /// Opens or closes the section with the files.
    pub fn toggle_files(&mut self) {
        self.drop_typed_name();
        self.files_closed ^= true;
        if self.files_closed && self.keyboard == "explorer/tree" {
            self.focus_editor();
        }
    }

    /// Adds a row for typing a name in the selected folder, or beside the selected file.
    fn name_new(&mut self, end: &str) {
        if self.folder.is_none() {
            return;
        }
        // Its row would stay, without a field.
        self.drop_typed_name();
        let dir = self.selected_folder();
        if let Some(dir) = &dir {
            self.load_folder(dir);
        }
        let row = format!("{}{end}", dir.as_deref().unwrap_or(""));
        let node = FileNode {
            name: String::new(),
            path: row.clone(),
            dir: end == NEW_DIR,
            data: (end == NEW).then_some(()),
        };
        insert(&mut self.files, dir.as_deref(), node);
        self.files.sort_by(order);
        self.files.begin_edit(&row, "");
        self.show_side(Side::Explorer);
        self.effects.push(Effect::ShowRow(row));
    }

    pub fn start_rename(&mut self) {
        if self.refuse_writing() {
            return;
        }
        let Some(id) = self.selected_id() else { return };
        let Some(name) = self.files.get(&id).map(|n| n.name.clone()) else {
            return;
        };
        self.files.begin_edit_stem(&id, name);
        self.show_side(Side::Explorer);
        self.effects.push(Effect::ShowRow(id));
    }

    /// Gives row `id` the typed name: creates the file or folder if the row is for a new one,
    /// else renames.
    pub fn rename(&mut self, id: &str, name: &str) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let new_file = id.strip_suffix(NEW);
        let new_dir = id.strip_suffix(NEW_DIR);
        let dir = new_file.or(new_dir).unwrap_or_else(|| parent_id(id));
        let name = name.trim();
        let to = if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        };
        let done = if name.is_empty() || to == id {
            None
        } else if name.contains(['/', '\\', ':']) || name == "." || name == ".." {
            Some(Err(io::Error::other("this name is not allowed")))
        } else if new_file.is_none() && self.refuse_writing() {
            None
        } else {
            let old = (new_file.or(new_dir).is_none()).then_some(id);
            Some(
                named(&root, old, dir, name).and_then(|(from, to)| match from {
                    Some(from) => self.move_entry(&from, &to),
                    // Neither takes the place of what is there.
                    None if new_dir.is_some() => fs::create_dir(to),
                    None => fs::File::create_new(to).map(drop),
                }),
            )
        };
        // Also takes away the row of a new one.
        refresh(&mut self.files, &root, |f| f == dir);
        match done {
            None => {}
            Some(Ok(())) => {
                self.file_list.stale = true;
                self.files.select(&to);
                if new_file.is_some() {
                    self.open_for_user(&root.join(&to));
                }
            }
            Some(Err(e)) => self.notice = Some(format!("Could not name it {name}: {e}")),
        }
    }

    /// An open document whose file is `path`, or below it, also if that is no longer there.
    pub fn open_below(&self, path: &Path) -> Option<&Doc> {
        let below = |d: &&Doc| d.path.ancestors().any(|above| same_file(above, path));
        self.docs.iter().find(below)
    }

    /// Whether `from` can become `to` and take no other entry's place.
    fn check_free(&self, from: &Path, to: &Path) -> io::Result<()> {
        if same_entry(from, to) {
            return Ok(());
        }
        if to.symlink_metadata().is_ok() {
            return Err(io::Error::other("that name exists already"));
        }
        // A file that was deleted may still be open.
        if self.open_below(to).is_some() {
            return Err(io::Error::other("a file with that name is open"));
        }
        Ok(())
    }

    /// Renames on disk, and open documents with it.
    fn move_entry(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (entry_path(from)?, entry_path(to)?);
        self.check_free(&from, &to)?;
        if same_entry(&from, &to) {
            fs::rename(&from, &to)?;
        } else {
            rename_new(&from, &to)?;
        }
        self.follow.moved(&from, &to);
        let places = self.places_back.iter_mut().map(|place| &mut place.0);
        let places = places.chain(&mut self.groups.other_front);
        for old in self.docs.iter_mut().map(|d| &mut d.path).chain(places) {
            if let Some(path) = moved_path(old, &from, &to) {
                *old = path;
            }
        }
        self.list_files_again();
        Ok(())
    }

    /// Asks whether to move an entry into a folder, "" for the root. For a drop, so what changes
    /// nothing is passed over.
    pub fn ask_move(&mut self, id: &str, folder: &str) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        if folder == id
            || folder == parent_id(id)
            || self.files.editing().is_some()
            || !matches!(self.overlay, Overlay::None)
            || self.refuse_writing()
        {
            return;
        }
        let (from, to) = match self.plan_move(&root, id, folder) {
            Ok(plan) => plan,
            Err(e) => {
                let (id, e) = (visible(id), visible(&e));
                self.notice = Some(format!("Could not move {id}: {e}"));
                return;
            }
        };
        // The same folder by way of a link.
        if from == to {
            return;
        }
        let into = match to.parent() {
            Some(dir) if dir != root => self.tab_id(dir),
            _ => name(&root),
        };
        self.overlay = Overlay::Confirm(Confirm {
            message: format!("Move {} into {}?", visible(&name(&from)), visible(&into)),
            buttons: vec![
                ("Move", "openide.move.confirm"),
                ("Cancel", "openide.confirm.cancel"),
            ],
            focus: "explorer/tree",
        });
        self.moving = Some((from, to));
    }

    /// The real paths, both in the open folder. A link that is moved is not followed.
    fn plan_move(&self, root: &Path, id: &str, folder: &str) -> Result<(PathBuf, PathBuf), String> {
        let ws = Workspace::new(root).map_err(|e| e.to_string())?;
        let from = entry(&ws, id).map_err(|e| e.to_string())?;
        let dir = ws.resolve(folder)?;
        if dir.starts_with(&from) {
            return Err("a folder cannot go into itself".to_owned());
        }
        let to = dir.join(name(&from));
        if from != to {
            self.check_free(&from, &to).map_err(|e| e.to_string())?;
        }
        Ok((from, to))
    }

    pub fn confirm_move(&mut self) {
        let Some((from, to)) = self.moving.take() else {
            return;
        };
        if self.refuse_writing() {
            return;
        }
        // A folder on the way may have become a link since the question.
        let same = |p: &Path| self.is_inside(p) && entry_path(p).is_ok_and(|real| real == p);
        let moved = if same(&from) && same(&to) {
            self.move_entry(&from, &to)
        } else {
            Err(io::Error::other("its folder is no longer there"))
        };
        if let Some(root) = &self.folder {
            refresh(&mut self.files, root, |_| true);
        }
        if let Err(e) = moved {
            let file = visible(&name(&from));
            self.notice = Some(format!("Could not move {file}: {e}"));
            return;
        }
        let id = self.tab_id(&to);
        let folder = parent_id(&id);
        if self.files.is_branch(folder) {
            self.load_folder(folder);
            self.files.set_expanded(folder, true);
        }
        self.files.select(&id);
    }

    pub fn ask_delete(&mut self) {
        if self.refuse_writing() {
            return;
        }
        let (Some(root), Some(id)) = (&self.folder, self.selected_id()) else {
            return;
        };
        match Workspace::new(root).and_then(|ws| deletable(entry(&ws, &id)?)) {
            Ok(path) => {
                self.overlay = Overlay::Confirm(Confirm {
                    message: format!("Move {} to the recycle bin?", name(&path)),
                    buttons: vec![
                        ("Delete", "openide.delete.confirm"),
                        ("Cancel", "openide.confirm.cancel"),
                    ],
                    focus: "explorer/tree",
                });
                self.target = Some(path);
            }
            Err(e) => {
                let e = visible(&e.to_string());
                self.notice = Some(format!("Could not delete {}: {e}", visible(&id)));
            }
        }
    }

    pub fn confirm_delete(&mut self) {
        let Some(path) = self.target.take() else {
            return;
        };
        if self.refuse_writing() {
            return;
        }
        // It, or a folder on the way, may have become a link since the question.
        let same = self.is_inside(&path) && entry_path(&path).is_ok_and(|real| real == path);
        if same && deletable(path.clone()).is_ok() {
            self.effects.push(Effect::Trash(path));
        } else {
            let file = visible(&name(&path));
            self.notice = Some(format!(
                "Could not delete {file}: it is not the same any more"
            ));
        }
    }

    /// Follows a deletion. Tabs with unsaved text stay: saving puts the file back.
    pub fn trashed(&mut self, path: &PathBuf) {
        self.follow.own(path);
        self.follow.forget(path);
        for i in (0..self.docs.len()).rev() {
            if self.docs[i].path.starts_with(path) && !self.docs[i].dirty() {
                self.remove_tab(i);
            }
        }
        self.next_wants_server();
        self.file_list.stale = true;
        if let Some(root) = &self.folder {
            refresh(&mut self.files, root, |_| true);
        }
    }
}

/// Takes a dragged row that is dropped on `el` into `folder`, "" for the root.
fn drop_into(el: El, folder: String) -> El {
    let over = folder.clone();
    el.on_payload_drop_as(move |s: &mut Ide, dragged: &DraggedEntry, _, tx| {
        s.ask_move(&dragged.0, &folder);
        s.run_effects(tx);
    })
    .on_payload_hover(move |s: &mut Ide, hover: &PayloadHover, _| {
        let Some(DraggedEntry(id)) = hover.downcast_ref() else {
            return;
        };
        let below = Path::new(&over).starts_with(id);
        if hover.over() && over != parent_id(id) && !below {
            s.drop_on = Some(over.clone());
        } else if s.drop_on.as_ref() == Some(&over) {
            s.drop_on = None;
        }
    })
}

/// The bar over the files: the folder's name, and what can be done with all of them.
fn section(s: &Ide, title: &str, k: &'static Kit) -> El {
    let button = |icon, key, id: &'static str| {
        IconButton::new(icon)
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label(s.commands.title(id))
            .help(s.commands.title(id))
            .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
            .build(k)
            .key(key)
            .keyboard_focus_only()
            // Else a name being typed is taken before the command runs.
            .preserve_focus_on_press(true)
    };
    let toggle = |s: &mut Ide, tx: &mut Tx| run_command(s, "openide.explorer.toggleSection", tx);
    let name = title.to_uppercase();
    let (mut header, _) = Collapsible::new(title, !s.files_closed)
        .key("explorer/section")
        .control_size(ControlSize::Regular)
        .arrow_start()
        .arrow_always()
        .grow_header()
        .focus_ring_inset()
        .title_with(move |_, ink| {
            text(name)
                .font(k.ty.small_medium)
                .color(ink)
                .truncate()
                .shrink()
        })
        .trailing(button(
            &icons::EDIT,
            "explorer/new-file",
            "explorer.newFile",
        ))
        .trailing(button(
            &icons::FOLDER_ADD_LEFT,
            "explorer/new-folder",
            "explorer.newFolder",
        ))
        .trailing(button(
            &icons::REFRESH,
            "explorer/refresh",
            "workbench.files.action.refreshFilesExplorer",
        ))
        .trailing(button(
            &icons::COLLAPSE,
            "explorer/collapse",
            "workbench.files.action.collapseExplorerFolders",
        ))
        .on_toggle_tx(toggle)
        .build_parts(k);
    for part in &mut header.children {
        // As for the buttons.
        if part.key_ref() == Some("explorer/section-trigger") {
            let trigger = std::mem::replace(part, el()).keyboard_focus_only();
            *part = trigger.preserve_focus_on_press(true);
        }
    }
    row().key("explorer/section").w_full().px(6.0).child(header)
}

pub fn view(s: &Ide, k: &'static Kit, layer: &mut Vec<El>) -> El {
    // Behind another view that one's title shows.
    let title = (s.side == Side::Explorer).then(|| side_title("Explorer", k));
    let pane = col().w_full().h_full().children(title);
    let Some(folder) = &s.folder else {
        return pane.child(
            text("No folder open")
                .font(k.ty.ui)
                .color(k.c.text_muted)
                .px(12.0),
        );
    };
    let title = folder
        .file_name()
        .unwrap_or(folder.as_os_str())
        .to_string_lossy()
        .into_owned();
    let lit = k.alpha(k.c.text_accent, 0.16);
    let tree = Tree::new(
        |s: &Ide| &s.files,
        |s: &mut Ide| &mut s.files,
        FileNode::label,
    )
    .name("Files")
    .row(|node, row| {
        let icon = match node.dir {
            true => for_folder(&node.name, row.expanded == Some(true)),
            false => for_file(&node.name),
        };
        TreeItem::new(node.name.clone()).icon(icon)
    })
    .scroll_bar(true)
    .open_on_click(true)
    .on_open(|s: &mut Ide, id, tx| {
        let Some(path) = s.folder.as_ref().map(|f| f.join(id)) else {
            return;
        };
        // One click leaves the keyboard in the tree, for its keys. The second of a double click
        // comes here again, and Enter without any.
        if tx.press_clicks() == 1 {
            s.unfocus_docs();
            s.preview_file(&path);
            if let (None, Some(i)) = (&s.notice, s.active) {
                let path = s.docs[i].path.clone();
                s.following.keep(&path);
                s.want_server(&path);
            }
        } else {
            s.open_for_user(&path);
        }
        s.run_effects(tx);
    })
    .on_menu(|s: &mut Ide, id, at, _| {
        s.files.select(id);
        s.menu = Some(at);
    })
    .on_background_menu(|s: &mut Ide, at, _| {
        s.files.clear_selection();
        s.menu = Some(at);
    })
    .on_drag_payload(|s: &Ide, id| {
        let typing = s.files.editing().is_some();
        (!typing).then(|| DragPayload::new(DraggedEntry(id.to_owned())))
    })
    .row_el(move |s: &Ide, node, row, el| {
        let folder = if node.dir { row.id } else { parent_id(row.id) };
        let el = drop_into(el, folder.to_owned());
        let over = !folder.is_empty() && s.drop_on.as_deref() == Some(folder);
        if over { el.fill(lit) } else { el }
    })
    // Effects are left for the next poll: the tree takes the keyboard after this.
    .on_rename(|s: &mut Ide, id, name, _| s.rename(id, name))
    .on_rename_cancel(|s: &mut Ide, id, _| s.rename(id, ""))
    .on_toggle(|s: &mut Ide, id, open, _| {
        if open {
            s.load_folder(id);
        }
    })
    .build(s, k)
    .grow(1.0);
    // There also while the section is closed, for its place: see `app::view`.
    // The key: without the title above it Rune would take it for another element.
    let files = col().key("explorer/files").w_full();
    let files = if s.files_closed {
        files
            .child(tree.min_h(100.0))
            .h(0.0)
            .clip_y()
            .inert()
            .a11y_hidden()
    } else {
        files.child(tree.min_h(0.0)).grow(1.0).min_h(0.0)
    };
    let pane = pane.child(section(s, &visible(&title), k)).child(files);
    let mut pane = drop_into(pane, String::new());
    if s.drop_on.as_deref() == Some("") {
        pane = pane.fill(lit);
    }
    let item = |label: &'static str, id: &'static str| {
        MenuItem::new(label)
            .key(format!("explorer/{id}"))
            .on_select_tx(move |s: &mut Ide, tx: &mut Tx| {
                s.menu = None;
                run_command(s, id, tx);
            })
    };
    let selected = s.selected_id().is_some();
    let mut menu = context_menu("explorer/menu", pane, s.menu_of(Side::Explorer))
        .item(item("New File", "explorer.newFile"))
        .item(item("New Folder", "explorer.newFolder"));
    if selected {
        menu = menu.item(item("Copy", "filesExplorer.copy"));
    }
    menu = menu.item(item("Paste", "filesExplorer.paste"));
    if selected {
        menu = menu
            .item(item("Rename", "renameFile"))
            .item(item("Delete", "deleteFile").danger(true));
    }
    menu.on_close(|s: &mut Ide| s.menu = None).build(k, layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, link_dir};
    use openide_agent::workspace::TEMP;
    use std::fs;

    fn names(files: &Files, id: Option<&str>) -> Vec<String> {
        files.children(id).map(str::to_owned).collect()
    }

    #[test]
    fn links_are_not_followed_on_opening() {
        let dir = tempfile::tempdir().unwrap();
        let (work, out) = (dir.path().join("work"), dir.path().join("out"));
        for folder in [&work.join("sub"), &work.join("plain"), &out] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("a.txt"), "").unwrap();
        }
        fs::write(work.join(".gitignore"), "plain\n").unwrap();
        // Links to files need a right that is not there on every machine, so links to folders.
        for link in [
            work.join("link"),
            work.join("gone"),
            work.join("sub").join(".gitignore"),
        ] {
            if !crate::testing::link_dir(&out, &link) {
                println!("no links: not tested");
                return;
            }
        }
        let walked = |root: &Path| {
            let mut ids: Vec<_> = walker(root)
                .build()
                .flatten()
                .map(|e| id_of(e.path().strip_prefix(root).unwrap()))
                .collect();
            ids.sort();
            ids
        };
        // Its rules would be read through the link.
        assert_eq!(walked(&work), ["", ".gitignore", "gone", "link"]);
        assert!(walked(&work.join("sub")).contains(&"a.txt".to_owned()));

        // Without what they lead to, folders are still known by the links alone.
        fs::rename(&out, dir.path().join("moved")).unwrap();
        let files = open(&work).unwrap();
        let is_branch = |id| files.is_branch(id) == cfg!(windows);
        assert!(is_branch("link") && is_branch("gone"));
        assert!(files.is_branch("sub") && !files.contains("plain"));
    }

    #[test]
    fn the_buttons_over_the_files_take_no_half_typed_name() {
        use crate::testing::{click, window};
        for (button, shown) in [
            ("explorer/new-folder", true),
            ("explorer/refresh", true),
            ("explorer/collapse", true),
            ("explorer/section-trigger", false),
            ("menu/file", true),
            // With the keyboard.
            ("f10", true),
            ("alt+f", true),
            ("terminal/new", true),
            ("terminal/kill", true),
            ("panel/close", true),
            ("panel/tab-problems", true),
            ("panel/tab-output", true),
            ("status/problems", true),
        ] {
            let mut f = Fixture::new(&["src/a.rs", "b.txt"]);
            f.ide.load_folder("src");
            f.ide.files.set_expanded("src", true);
            f.ide.files.select("src/a.rs");
            fs::write(f.path("late.txt"), "").unwrap();
            f.run("explorer.newFile");
            let dir = f.dir.path();
            if button.starts_with("terminal/") || button.starts_with("panel/") {
                // Killing it closes the panel.
                terminal(&mut f.ide, dir);
                f.ide.effects.clear();
            }
            let mut rt = window(f.ide);
            rt.hooks.on_key_capture = Some(crate::app::on_key);
            rt.frame(0.3);
            rt.key(rune::KeyEvent {
                key: rune::Key::Text("half".into()),
                mods: rune::Mods::NONE,
            });
            rt.frame(0.3);
            assert_eq!(rt.state.files.editing(), Some("src//new"));
            let (key, mods) = match button {
                "f10" => (rune::Key::Function(10), rune::Mods::NONE),
                _ => (rune::Key::Text("f".into()), rune::Mods::ALT),
            };
            match button {
                "f10" | "alt+f" => rt.key(rune::KeyEvent { key, mods }),
                _ => click(&mut rt, button),
            }
            rt.frame(0.3);
            let menu = matches!(rt.state.overlay, crate::app::Overlay::Menu("menu/file"));
            assert_eq!(menu, ["menu/file", "f10", "alt+f"].contains(&button));
            assert!(!f.dir.path().join("work/src/half").exists(), "{button}");
            // The panel closes beside it, and the name is still being typed.
            let naming = rt.state.files.editing();
            let goes_on = match button {
                "explorer/new-folder" => Some("src//newdir"),
                "panel/close" | "terminal/kill" => Some("src//new"),
                _ => None,
            };
            assert_eq!(naming, goes_on, "{button}");
            let stays = ["panel/close", "terminal/kill"].contains(&button);
            assert_eq!(rt.state.files.contains("src//new"), stays);
            assert_eq!(in_sight(&rt), shown);
            assert_eq!(
                rt.state.files.is_expanded("src"),
                button != "explorer/collapse"
            );
            let read = rt.state.files.contains("late.txt");
            assert!(read || button != "explorer/refresh");
            // Going there opens the section again.
            rt.update(|s, tx| run_command(s, "workbench.view.explorer", tx));
            rt.frame(0.3);
            assert!(in_sight(&rt));
        }
    }

    /// Whether the files show.
    fn in_sight(rt: &rune::Runtime<Ide>) -> bool {
        let all = rt.elements();
        let tree = |e: &&rune::ElementInfo| e.key.as_deref() == Some("explorer/tree");
        all.iter().find(tree).is_some_and(|e| !e.inert)
    }

    fn terminal(ide: &mut Ide, dir: &Path) {
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let wake = ide.wake_handle();
        let t = crate::terminal::Terminal::spawn_program(program.as_ref(), &[], dir, 80, 24, wake);
        ide.add_terminal(t.unwrap());
    }

    #[test]
    fn a_closed_section_keeps_its_place_and_not_the_keyboard() {
        use crate::commands::Place;
        use crate::testing::{click, place, window};
        let files: Vec<_> = (0..200).map(|i| format!("f{i:03}.txt")).collect();
        let names: Vec<_> = files.iter().map(String::as_str).collect();
        let mut f = Fixture::new(&names);
        f.open("f000.txt");
        let mut rt = window(f.ide);
        rt.update(|_, tx| tx.scroll_into_view_in("explorer/tree", "f150.txt"));
        rt.frame(0.3);
        rt.update(|_, tx| tx.focus("explorer/tree", false));
        assert_eq!(place(&mut rt), Place::Explorer);
        rt.update(|_, tx| tx.scroll_into_view_in("explorer/tree", "f150.txt"));
        rt.frame(0.5);
        let at = rt.find("f150.txt").unwrap();
        click(&mut rt, "explorer/section-trigger");
        rt.frame(0.5);
        assert!(!in_sight(&rt));
        assert_eq!(place(&mut rt), Place::Editor);
        click(&mut rt, "explorer/section-trigger");
        rt.frame(0.5);
        assert_eq!(rt.find("f150.txt"), Some(at));
        // The keyboard is not in the tree, so it stays where it is.
        rt.update(|_, tx| tx.focus("agent/input", false));
        rt.frame(0.3);
        click(&mut rt, "explorer/section-trigger");
        rt.frame(0.3);
        rt.update(|_, tx| assert!(tx.focus_within("agent/input")));
    }

    /// Its elements are the same ones behind another view. As new ones they came after that view's
    /// list in Rune's tables, and a debug build then stopped with `clean span own mismatch`.
    #[test]
    fn the_tree_keeps_its_place_behind_the_search_results() {
        use crate::testing::{poll_until, rest, window};
        let files: Vec<_> = (0..200).map(|i| format!("f{i:03}.txt")).collect();
        let names: Vec<_> = files.iter().map(String::as_str).collect();
        let f = Fixture::new(&names);
        let mut rt = window(f.ide);
        rt.update(|_, tx| tx.scroll_into_view_in("explorer/tree", "f150.txt"));
        rt.frame(0.5);
        let at = rt.find("f150.txt").unwrap();
        rt.update(|s, _| s.show_side(Side::Search));
        rt.frame(0.3);
        rt.update(|s, _| {
            s.search.query = rune::TextEdit::new("text");
            s.run_search();
            poll_until(s, |s| !s.search.running());
        });
        rest(&mut rt);
        assert!(rt.find("search/tree").is_some());
        rt.update(|s, _| s.show_side(Side::Explorer));
        rt.frame(0.5);
        let now = rt.find("f150.txt").unwrap();
        assert!((now.1 - at.1).abs() < 1.0, "{now:?} {at:?}");
    }

    /// The opened folder is above the user's home and its rules are a link: a subfolder on its own
    /// would not count that link, and a walk of it would read the rules above.
    #[test]
    fn a_subfolder_has_no_rules_if_the_opened_folder_has_none() {
        const ROOT: &str = "OPENIDE_TEST_ABOVE_HOME";
        // The home folder is that of the process, so another one runs the rest.
        let Some(root) = std::env::var_os(ROOT) else {
            let dir = tempfile::tempdir().unwrap();
            let at = |path: &str| dir.path().join(path);
            for folder in ["sub/home", ".git", "out"] {
                fs::create_dir_all(at(folder)).unwrap();
            }
            fs::write(at("sub/.gitignore"), "b.txt\n").unwrap();
            fs::write(at("sub/b.txt"), "").unwrap();
            if !link_dir(&at("out"), &at(".gitignore")) {
                println!("no links: not tested");
                return;
            }
            let test = "explorer::tests::a_subfolder_has_no_rules_if_the_opened_folder_has_none";
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(ROOT, dir.path())
                .env("HOME", at("sub/home"))
                .env("USERPROFILE", at("sub/home"))
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        };
        let ws = Workspace::new(Path::new(&root)).unwrap();
        let root = ws.root();
        assert!(tools::no_rules_by(root).is_some());
        assert!(tools::no_rules_by(&root.join("sub")).is_none());
        let mut files = open(root).unwrap();
        load(&mut files, root, Some("sub")).unwrap();
        // Its own rules do not count either: none were read.
        assert!(files.contains("sub/b.txt"));
    }

    #[test]
    fn a_git_file_does_not_lead_a_walk_to_another_computer() {
        let dir = tempfile::tempdir().unwrap();
        // Addresses that are kept free for examples, one for each walk: Windows remembers one that
        // does not answer.
        let point = |to: usize| {
            for (folder, more) in [("work", 0), ("work/sub", 1)] {
                let folder = dir.path().join(folder);
                fs::create_dir_all(&folder).unwrap();
                fs::write(folder.join("a.txt"), "needle\n").unwrap();
                let to = format!("gitdir: //192.0.2.{}/x\n", 100 + to + more);
                fs::write(folder.join(".git"), to).unwrap();
            }
        };
        let work = dir.path().join("work");
        let quick = |what: &str, walk: &mut dyn FnMut()| {
            let start = std::time::Instant::now();
            walk();
            assert!(start.elapsed().as_millis() < 1500, "{what}");
        };
        point(0);
        let mut files = None;
        quick("open", &mut || files = Some(open(&work).unwrap()));
        let mut files = files.unwrap();
        quick("load", &mut || {
            load(&mut files, &work, Some("sub")).unwrap()
        });
        assert!(files.contains("sub/a.txt"));
        point(2);
        quick("walk", &mut || assert_eq!(walker(&work).build().count(), 4));
        point(4);
        let mut ide = crate::app::Ide::new(dir.path().join("cfg/config.json"));
        quick("folder", &mut || ide.open_folder(work.clone()));
        quick("file list", &mut || {
            crate::testing::poll_until(&mut ide, |s| s.file_list.has("sub/a.txt") == Some(true));
        });
    }

    #[test]
    fn hides_ignored_files_in_a_folder_without_git() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join(".gitignore"), "*.log\n").unwrap();
        fs::write(dir.path().join("src/x.log"), "").unwrap();
        fs::write(dir.path().join("src/x.rs"), "").unwrap();
        let mut files = open(dir.path()).unwrap();
        load(&mut files, dir.path(), Some("src")).unwrap();
        assert_eq!(names(&files, Some("src")), ["src/x.rs"]);
    }

    /// The tree reads folder by folder, the rest walks from the root: both must show the same.
    #[test]
    fn without_git_the_rules_start_at_the_opened_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        for d in ["src/deep", "repo/.git", "repo/sub"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for (f, text) in [
            ("../.gitignore", "*\n"),
            (".gitignore", "*.log\n/src/deep/top\n"),
            ("src/.gitignore", "!keep.log\n"),
            ("src/keep.log", ""),
            ("src/x.log", ""),
            ("src/deep/keep.log", ""),
            ("src/deep/top", ""),
            ("src/deep/a.rs", ""),
            ("repo/x.log", ""),
            ("repo/.gitignore", "own\n"),
            ("repo/own", ""),
            ("repo/sub/own", ""),
            ("repo/sub/b.rs", ""),
        ] {
            fs::write(root.join(f), text).unwrap();
        }
        let mut files = open(&root).unwrap();
        let mut shown = Vec::new();
        let mut at = 0;
        let mut folders = vec![None];
        while at < folders.len() {
            let id: Option<String> = folders[at].clone();
            if let Some(id) = &id {
                load(&mut files, &root, Some(id)).unwrap();
            }
            for child in names(&files, id.as_deref()) {
                if files.is_branch(&child) {
                    folders.push(Some(child));
                } else {
                    shown.push(child);
                }
            }
            at += 1;
        }
        shown.sort();
        let mut walked: Vec<_> = walker(&root)
            .build()
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| id_of(e.path().strip_prefix(&root).unwrap()))
            .collect();
        walked.sort();
        assert_eq!(shown, walked);
        assert_eq!(
            shown,
            [
                ".gitignore",
                "repo/.gitignore",
                "repo/sub/b.rs",
                "src/.gitignore",
                "src/deep/a.rs",
                "src/deep/keep.log",
                "src/keep.log",
            ]
        );
    }

    #[test]
    fn lists_lazily_without_git_and_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for d in [".git", ".github", "src/deep", "target"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for (f, text) in [
            (".gitignore", "target\n*.log\n"),
            (".env", ""),
            ("a10.txt", ""),
            ("a2.txt", ""),
            ("x.log", ""),
            ("src/b.rs", ""),
            ("src/b.log", ""),
        ] {
            fs::write(root.join(f), text).unwrap();
        }
        let mut files = open(root).unwrap();
        assert_eq!(
            names(&files, None),
            [".github", "src", ".env", ".gitignore", "a2.txt", "a10.txt"]
        );
        assert!(files.is_branch("src") && !files.has_children("src"));
        load(&mut files, root, Some("src")).unwrap();
        assert_eq!(names(&files, Some("src")), ["src/deep", "src/b.rs"]);
    }

    #[test]
    fn what_a_crash_left_of_a_replacement_is_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(format!("{TEMP}0").to_uppercase()), "").unwrap();
        fs::write(dir.path().join("a.txt"), "").unwrap();
        assert_eq!(names(&open(dir.path()).unwrap(), None), ["a.txt"]);
        let walked = walker(dir.path()).build().flatten();
        assert_eq!(walked.filter(|e| e.depth() > 0).count(), 1);
    }

    #[test]
    fn refresh_keeps_open_folders_and_selection() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::create_dir(root.join("shut")).unwrap();
        fs::write(root.join("src/deep/a.rs"), "").unwrap();
        let mut files = open(root).unwrap();
        for id in ["src", "src/deep"] {
            load(&mut files, root, Some(id)).unwrap();
            files.set_expanded(id, true);
        }
        files.select("src/deep/a.rs");

        fs::write(root.join("src/deep/b.rs"), "").unwrap();
        fs::write(root.join("src/c.rs"), "").unwrap();
        fs::write(root.join("shut/d.rs"), "").unwrap();
        // Only the named folder is read again.
        refresh(&mut files, root, |id| id == "src/deep");
        assert!(files.contains("src/deep/b.rs") && !files.contains("src/c.rs"));
        assert!(files.is_expanded("src") && files.is_expanded("src/deep"));
        assert!(files.is_selected("src/deep/a.rs"));

        fs::remove_dir_all(root.join("src/deep")).unwrap();
        refresh(&mut files, root, |_| true);
        assert_eq!(names(&files, Some("src")), ["src/c.rs"]);
        assert!(!files.is_expanded("shut") && !files.has_children("shut"));
        assert_eq!(files.selected().count(), 0);
    }

    #[test]
    fn only_another_case_of_a_name_is_the_same_entry() {
        let dir = tempfile::tempdir().unwrap();
        let at = |n: &str| dir.path().join(n);
        fs::write(at("a.txt"), "").unwrap();
        fs::write(at("b.txt"), "").unwrap();
        assert!(same_entry(&at("a.txt"), &at("A.txt")));
        assert!(!same_entry(&at("a.txt"), &at("b.txt")));
        // An entry with exactly the new name: a neighbour where case counts, such as on Linux.
        assert!(!same_entry(&at("A.txt"), &at("a.txt")));
        assert!(!same_entry(&at("x/a.txt"), &at("A.txt")));
    }

    fn ide_on(dir: &Path) -> Ide {
        let mut ide = Ide::new(dir.join("cfg/config.json"));
        ide.open_folder(dir.join("work"));
        ide
    }

    #[test]
    fn renaming_a_link_to_its_target_leaves_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("AGENTS.md"), "rules").unwrap();
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file("AGENTS.md", work.join("CLAUDE.md"));
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink("AGENTS.md", work.join("CLAUDE.md"));
        if let Err(e) = made {
            println!("skipped, no link could be made: {e}");
            return;
        }
        let mut ide = ide_on(dir.path());
        ide.rename("CLAUDE.md", "AGENTS.md");
        assert!(ide.notice.unwrap().contains("exists"));
        let target = work.join("AGENTS.md");
        assert!(target.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_to_string(target).unwrap(), "rules");
        assert!(work.join("CLAUDE.md").symlink_metadata().is_ok());
    }

    #[test]
    fn unsaved_text_in_a_deleted_folder_can_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("work/dir/a.txt");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "text").unwrap();
        let mut ide = ide_on(dir.path());
        ide.open_file(&file);
        ide.docs[0].text.insert("new ");
        let gone = entry_path(file.parent().unwrap()).unwrap();
        fs::remove_dir_all(&gone).unwrap(); // stands in for the recycle bin
        ide.trashed(&gone);
        assert_eq!(ide.docs.len(), 1);
        ide.save_active();
        assert!(ide.notice.is_none() && !ide.docs[0].dirty());
        assert_eq!(fs::read_to_string(&file).unwrap(), "new text");
    }

    fn question(f: &Fixture) -> &str {
        let Overlay::Confirm(c) = &f.ide.overlay else {
            panic!("no question: {:?}", f.ide.notice)
        };
        &c.message
    }

    fn read(f: &Fixture, id: &str) -> String {
        fs::read_to_string(f.path(id)).unwrap()
    }

    #[test]
    fn new_folder_is_named_then_made() {
        let mut f = Fixture::new(&["dir/a.txt", "b.txt"]);
        f.run("explorer.newFolder");
        let row = f.ide.files.editing().unwrap().to_owned();
        assert_eq!(names(&f.ide.files, None), [&*row, "dir", "b.txt"]);
        f.ide.rename(&row, "made");
        assert!(f.path("made").is_dir() && f.ide.files.is_selected("made"));
        assert_eq!(names(&f.ide.files, None), ["dir", "made", "b.txt"]);
        assert!(f.ide.docs.is_empty() && f.ide.notice.is_none());

        // In the selected folder. Never over what is there, and nothing without a name.
        f.ide.files.select("dir");
        for name in ["a.txt", "A.TXT", "x/y", "NUL", "dot.", ""] {
            if !cfg!(windows) && ["A.TXT", "NUL", "dot."].contains(&name) {
                continue;
            }
            f.ide.notice = None;
            f.run("explorer.newFolder");
            let row = f.ide.files.editing().unwrap().to_owned();
            f.ide.files.take_edit();
            f.ide.rename(&row, name);
            assert_eq!(f.ide.notice.is_none(), name.is_empty(), "{name}");
            assert_eq!(names(&f.ide.files, Some("dir")), ["dir/a.txt"], "{name}");
        }
        assert_eq!(read(&f, "dir/a.txt"), "text\n");
        assert_eq!(fs::read_dir(f.path("dir")).unwrap().count(), 1);
    }

    #[test]
    fn a_new_folder_stays_in_the_open_one() {
        let mut f = Fixture::new(&["a.txt"]);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        if !link_dir(&out, &f.path("link")) {
            return println!("skipped: no link could be made");
        }
        f.ide.rename(&format!("link{NEW_DIR}"), "x");
        assert!(f.ide.notice.unwrap().contains("outside the open folder"));
        assert_eq!(fs::read_dir(out).unwrap().count(), 0);
    }

    #[test]
    fn a_move_asks_and_open_tabs_follow() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        f.open("a.txt");
        f.edit();
        f.ide.ask_move("a.txt", "dir");
        assert_eq!(question(&f), "Move a.txt into dir?");
        f.answer("openide.confirm.cancel");
        assert!(f.ide.moving.is_none());
        assert!(f.path("a.txt").exists() && !f.path("dir/a.txt").exists());

        f.ide.ask_move("a.txt", "dir");
        f.answer("openide.move.confirm");
        assert_eq!(f.ide.notice, None);
        assert!(!f.path("a.txt").exists());
        assert_eq!(read(&f, "dir/a.txt"), "text\n");
        assert_eq!(f.ide.tab_index("dir/a.txt"), Some(0));
        let doc = &f.ide.docs[0];
        assert!(doc.dirty() && !doc.changed_on_disk());
        assert_eq!(doc.text.text, "new text\n");
        assert!(f.ide.files.is_selected("dir/a.txt") && !f.ide.files.contains("a.txt"));
        f.ide.save_active();
        assert_eq!(read(&f, "dir/a.txt"), "new text\n");
        assert!(!f.path("a.txt").exists());

        f.ide.ask_move("dir/a.txt", "");
        assert_eq!(question(&f), "Move a.txt into work?");
        f.answer("openide.move.confirm");
        assert_eq!(f.ide.tab_index("a.txt"), Some(0));
    }

    #[test]
    fn a_folder_moves_with_its_open_tabs() {
        let mut f = Fixture::new(&["dir/a.rs", "dir/deep/b.txt", "to/c.txt"]);
        f.open("dir/a.rs");
        f.edit();
        f.open("dir/deep/b.txt");
        f.ide.follow.learn(
            &f.ide.docs[1].path.clone(),
            "text\n",
            crate::doc::Eol::Lf,
            false,
        );
        f.ide.note_place();
        f.ide.ask_move("dir", "to");
        f.answer("openide.move.confirm");
        assert!(!f.path("dir").exists());
        // Go Back too.
        assert_eq!(f.ide.places_back[0].0, f.ide.docs[1].path);
        assert_eq!(f.ide.tab_index("to/dir/a.rs"), Some(0));
        assert_eq!(f.ide.tab_index("to/dir/deep/b.txt"), Some(1));
        assert!(f.ide.docs[0].dirty() && !f.ide.docs[1].dirty());
        assert_eq!(f.ide.docs[0].text.text, "new text\n");
        assert_eq!(f.ide.docs[0].language(), "rust");
        assert_eq!(f.ide.active, Some(1));
        assert_eq!(read(&f, "to/dir/a.rs"), "text\n");
        assert!(f.ide.follow.knows(&f.ide.docs[1].path));
        f.ide.save_active();
        assert!(!f.path("dir").exists());
    }

    #[test]
    fn a_move_never_replaces() {
        let mut f = Fixture::new(&["a.txt", "dir/x", "sub/dir/y"]);
        let mut there = vec!["dir/a.txt"];
        if cfg!(windows) {
            there.push("dir/A.TXT");
        }
        for there in there {
            fs::write(f.path(there), "other").unwrap();
            f.ide.ask_move("a.txt", "dir");
            assert!(!f.asks());
            assert!(f.ide.notice.take().unwrap().contains("exists"));
            assert_eq!(read(&f, "a.txt"), "text\n");
            assert_eq!(read(&f, there), "other");
            fs::remove_file(f.path(there)).unwrap();
        }
        // Folders are not put together.
        f.ide.ask_move("sub/dir", "");
        assert!(!f.asks() && f.ide.notice.take().unwrap().contains("exists"));
        assert!(f.path("sub/dir/y").exists() && !f.path("dir/y").exists());
        // It comes up while the question is open.
        f.ide.ask_move("a.txt", "dir");
        fs::write(f.path("dir/a.txt"), "other").unwrap();
        f.answer("openide.move.confirm");
        assert!(f.ide.notice.take().unwrap().contains("exists"));
        assert_eq!(
            (read(&f, "a.txt"), read(&f, "dir/a.txt")),
            ("text\n".into(), "other".into())
        );
    }

    #[test]
    fn a_move_does_not_take_the_place_of_a_deleted_file_that_is_open() {
        let mut f = Fixture::new(&["a.txt", "sub/A.txt", "sub/dir/x", "dir/b.txt"]);
        f.open("a.txt");
        f.edit();
        f.open("dir/b.txt");
        f.edit();
        fs::remove_file(f.path("a.txt")).unwrap();
        fs::remove_dir_all(f.path("dir")).unwrap();
        let ids = if cfg!(windows) {
            vec!["sub/A.txt", "sub/dir"]
        } else {
            vec!["sub/dir"]
        };
        for id in ids {
            f.ide.ask_move(id, "");
            assert!(!f.asks(), "{id}");
            assert!(f.ide.notice.take().unwrap().contains("open"), "{id}");
            assert!(f.path(id).exists());
        }
    }

    #[test]
    fn a_folder_does_not_go_into_itself() {
        let mut f = Fixture::new(&["dir/sub/a.txt", "dir2/b.txt", "c.txt"]);
        f.ide.ask_move("dir", "dir/sub");
        assert!(!f.asks() && f.ide.notice.take().unwrap().contains("itself"));
        // Where it is already: nothing, not even a word.
        for (id, to) in [
            ("dir", "dir"),
            ("dir", ""),
            ("dir/sub", "dir"),
            ("c.txt", ""),
        ] {
            f.ide.ask_move(id, to);
            assert!(!f.asks() && f.ide.notice.is_none(), "{id} {to}");
        }
        // A name that only starts the same.
        f.ide.ask_move("dir", "dir2");
        assert!(f.asks());
        f.answer("openide.confirm.cancel");
        // A drop while a name is typed.
        f.run("explorer.newFolder");
        f.ide.ask_move("c.txt", "dir");
        assert!(!f.asks() && f.ide.files.editing().is_some());
    }

    #[test]
    fn a_move_stays_in_the_open_folder() {
        let mut f = Fixture::new(&["a.txt", "dir/b.txt"]);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("s.txt"), "x").unwrap();
        if !link_dir(&out, &f.path("link")) {
            return println!("skipped: no link could be made");
        }
        for (id, to) in [
            ("a.txt", "link"),
            ("link/s.txt", "dir"),
            ("a.txt", "../out"),
        ] {
            f.ide.ask_move(id, to);
            assert!(!f.asks(), "{id}");
            assert!(
                f.ide
                    .notice
                    .take()
                    .unwrap()
                    .contains("outside the open folder")
            );
        }
        // The link itself moves, not what it leads to.
        f.ide.ask_move("link", "dir");
        f.answer("openide.move.confirm");
        assert!(f.path("dir/link/s.txt").exists() && out.join("s.txt").exists());
        // The folder becomes a link while the question is open.
        f.ide.ask_move("a.txt", "dir");
        fs::remove_dir_all(f.path("dir")).unwrap();
        assert!(link_dir(&out, &f.path("dir")));
        f.answer("openide.move.confirm");
        assert!(f.ide.notice.is_some() && f.path("a.txt").exists());
        assert!(!out.join("a.txt").exists());
    }

    #[test]
    fn naming_does_not_reach_out_of_the_folder() {
        let mut f = Fixture::new(&["a.txt"]);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("s.txt"), "x").unwrap();
        if !link_dir(&out, &f.path("link")) {
            return println!("skipped: no link could be made");
        }
        f.ide.open_folder(f.path(""));
        f.ide.load_folder("link");
        f.ide.rename(&format!("link{NEW}"), "n.txt");
        assert!(
            f.ide
                .notice
                .take()
                .unwrap()
                .contains("outside the open folder")
        );
        f.ide.rename("link/s.txt", "t.txt");
        assert!(
            f.ide
                .notice
                .take()
                .unwrap()
                .contains("outside the open folder")
        );
        f.ide.files.select("link/s.txt");
        f.run("deleteFile");
        assert!(
            !f.asks()
                && f.ide
                    .notice
                    .take()
                    .unwrap()
                    .contains("outside the open folder")
        );
        assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
        assert!(out.join("s.txt").exists());

        // The link itself can have another name, and is not deleted.
        for name in ["LINK", "other"] {
            let id = f.ide.files.children(None).next().unwrap().to_owned();
            f.ide.rename(&id, name);
            assert_eq!(f.ide.notice, None);
            assert!(f.path(name).symlink_metadata().unwrap().is_symlink());
        }
        f.ide.files.select("other");
        f.run("deleteFile");
        assert!(!f.asks() && f.ide.notice.take().unwrap().contains("it is a link"));

        // It becomes one while the question is open.
        fs::create_dir(f.path("dir")).unwrap();
        f.ide.open_folder(f.path(""));
        f.ide.files.select("dir");
        f.run("deleteFile");
        fs::remove_dir(f.path("dir")).unwrap();
        assert!(link_dir(&out, &f.path("dir")));
        f.answer("openide.delete.confirm");
        assert!(f.ide.effects.is_empty() && f.ide.notice.is_some());
    }

    #[test]
    fn a_new_file_never_has_a_name_that_is_read_as_another() {
        let mut f = Fixture::new(&["a.txt"]);
        for name in ["nul", "b.", "a.txt"] {
            if !cfg!(windows) && name != "a.txt" {
                continue;
            }
            f.run("explorer.newFile");
            let row = f.ide.files.editing().unwrap().to_owned();
            f.ide.files.take_edit();
            f.ide.rename(&row, name);
            assert!(f.ide.notice.take().is_some(), "{name}");
        }
        assert_eq!(fs::read_dir(f.path("")).unwrap().count(), 1);
        assert_eq!(read(&f, "a.txt"), "text\n");
    }

    #[test]
    fn one_click_on_a_file_leaves_the_keyboard_in_the_tree() {
        for (clicks, enter) in [(1, false), (2, false), (1, true)] {
            let mut f = Fixture::new(&["a.txt"]);
            f.ide.effects.clear();
            let env = rune::Env::new(true, 1.0);
            let mut rt = rune::Runtime::new(f.ide, crate::app::view, (1200.0, 760.0), env);
            rt.frame(0.0);
            let (x, y) = rt.find("a.txt").unwrap();
            for i in 0..clicks {
                rt.pointer_down(x, y);
                rt.pointer_up(x, y);
                rt.frame(0.05 * f64::from(i + 1));
            }
            if enter {
                rt.key(rune::KeyEvent {
                    key: rune::Key::Enter,
                    mods: rune::Mods::NONE,
                });
            }
            rt.frame(0.3);
            assert_eq!(rt.state.tab_index("a.txt"), Some(0));
            let place = std::cell::Cell::new(None);
            rt.update(|s, tx| place.set(Some(s.place(|key| tx.focus_within(key)))));
            let want = match clicks == 1 && !enter {
                true => crate::commands::Place::Explorer,
                false => crate::commands::Place::Editor,
            };
            assert_eq!(place.get(), Some(want), "{clicks} {enter}");
        }
    }

    #[test]
    fn a_click_keeps_the_keyboard_though_the_file_had_it_before() {
        use crate::commands::Place;
        use crate::testing::{click, place, window};
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.ide.open_for_user(&f.path("a.txt"));
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        // Another document takes the place of the one the caret is in.
        rt.update(|s, tx| run_command(s, "workbench.action.files.newUntitledFile", tx));
        assert_eq!(place(&mut rt), Place::Editor);
        click(&mut rt, "a.txt");
        assert_eq!(rt.state.active, Some(0));
        assert_eq!(place(&mut rt), Place::Explorer);
    }

    #[test]
    fn a_deleted_files_tab_does_not_leave_the_keyboard_to_the_next() {
        use crate::commands::Place;
        use crate::testing::{place, window};
        let mut f = Fixture::new(&["a.txt", "b.txt"]);
        f.open("b.txt");
        f.ide.open_for_user(&f.path("a.txt"));
        let mut rt = window(f.ide);
        rt.update(|s, tx| s.run_effects(tx));
        assert_eq!(place(&mut rt), Place::Editor);
        // `a.txt` goes from the front while the caret is in it.
        rt.update(|s, _| s.show_tab(0));
        rt.frame(0.4);
        rt.update(|_, tx| tx.focus("explorer/tree", false));
        assert_eq!(place(&mut rt), Place::Explorer);
        rt.update(|s, _| {
            let gone = s.docs[0].path.clone();
            fs::remove_file(&gone).unwrap();
            s.trashed(&gone);
        });
        assert_eq!(rt.state.docs.len(), 1);
        assert_eq!(place(&mut rt), Place::Explorer);
    }
}
