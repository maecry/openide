//! The file tree of the open folder. Folders are read when they are first opened.

use std::cmp::Ordering;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use ignore::gitignore::Gitignore;
use openide_agent::tools::in_git_repo;
use rune::{El, Tx, col, text};
use rune_kit::{FileNode, Kit, MenuItem, Tree, TreeItem, TreeModel, context_menu, natural_cmp};

use crate::app::{Confirm, Effect, Ide, Overlay, Side, entry_path, name, run_command};
use crate::bulk::TEMP;

/// Ends the id of the row a new file's name is typed in. A real path never holds `//`.
const NEW: &str = "//new";

/// Node ids are paths from the root, with `/` between names.
pub type Files = TreeModel<FileNode<()>>;

/// A tree with the root's own entries loaded.
pub fn open(root: &Path) -> Result<Files, ignore::Error> {
    let mut files = Files::new().key("explorer/tree");
    load(&mut files, root, None).map(|()| files)
}

/// Visits what the app shows of the opened folder: everything but `hidden` and what git ignores.
pub fn walker(root: &Path) -> WalkBuilder {
    walk(root, in_git_repo(root))
}

/// `git`: whether the opened folder is in a repository.
fn walk(dir: &Path, git: bool) -> WalkBuilder {
    let mut walk = WalkBuilder::new(dir);
    walk.hidden(false)
        .ignore(false)
        .require_git(git)
        .parents(git)
        .filter_entry(|e| e.depth() == 0 || !hidden(e.file_name()));
    walk
}

/// What the app never shows, by name: `.git`, and what a crash left of a `bulk::write_whole`.
pub fn hidden(name: &OsStr) -> bool {
    name == ".git" || name.to_string_lossy().starts_with(TEMP)
}

/// The id of a path from the root.
pub fn id_of(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Adds the entries of folder `id` (`None` for the root), without `.git` and what git ignores.
pub fn load(files: &mut Files, root: &Path, id: Option<&str>) -> Result<(), ignore::Error> {
    let dir = id.map_or(root.to_owned(), |id| root.join(id));
    let git = in_git_repo(root);
    // Without git the walk knows no rules from above `dir`, so those up to the root are applied here,
    // the nearest first. Those of `dir` itself come first of all: they can take back one from above.
    let rules: Vec<_> = dir
        .ancestors()
        .take_while(|above| !git && above.starts_with(root))
        .map(|above| Gitignore::new(above.join(".gitignore")).0)
        .collect();
    let hidden = |path: &Path, is_dir| {
        let mut found = rules.iter().map(|r| r.matched(path, is_dir));
        found.find(|m| !m.is_none()).is_some_and(|m| m.is_ignore())
    };
    let walk = walk(&dir, git).max_depth(Some(1)).build();
    let mut nodes = Vec::new();
    for entry in walk {
        let entry = entry?;
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        if entry.depth() == 0 || hidden(entry.path(), is_dir) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = id.map_or(name.clone(), |id| format!("{id}/{name}"));
        // `is_dir` on the path, not the entry: a link to a folder opens as one.
        let dir = entry.path().is_dir();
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

/// A file being named, then folders, then files.
fn order(a: &FileNode<()>, b: &FileNode<()>) -> Ordering {
    let rank = |n: &FileNode<()>| (!n.path.ends_with(NEW), !n.dir);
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

impl Ide {
    pub fn refresh_stale_folders(&mut self) {
        let stale = std::mem::take(&mut self.stale_folders);
        if let Some(root) = &self.folder {
            refresh(&mut self.files, root, |id| stale.contains(id));
        }
    }

    /// Reads a folder that is opened for the first time.
    fn load_folder(&mut self, id: &str) {
        if !self.files.has_children(id)
            && let Some(root) = &self.folder
            && let Err(e) = load(&mut self.files, root, Some(id))
        {
            self.notice = Some(format!("Could not read {id}: {e}"));
        }
    }

    fn selected_id(&self) -> Option<String> {
        self.files.selected().next().map(str::to_owned)
    }

    /// Adds a row for typing a name in the selected folder, or beside the selected file.
    pub fn new_file(&mut self) {
        if self.folder.is_none() {
            return;
        }
        let dir = self.selected_id().and_then(|id| {
            if self.files.is_branch(&id) {
                Some(id)
            } else {
                self.files.parent(&id).map(str::to_owned)
            }
        });
        if let Some(dir) = &dir {
            self.load_folder(dir);
        }
        let row = format!("{}{NEW}", dir.as_deref().unwrap_or(""));
        let node = FileNode {
            name: String::new(),
            path: row.clone(),
            dir: false,
            data: Some(()),
        };
        insert(&mut self.files, dir.as_deref(), node);
        self.files.sort_by(order);
        self.files.begin_edit(&row, "");
        self.show_side(Side::Explorer);
        self.effects.push(Effect::ShowRow(row));
    }

    pub fn start_rename(&mut self) {
        if self.refuse_unfinished() {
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

    /// Gives row `id` the typed name: creates the file if the row is for a new one, else renames.
    pub fn rename(&mut self, id: &str, name: &str) {
        let Some(root) = self.folder.clone() else {
            return;
        };
        let new = id.strip_suffix(NEW);
        let dir = new.unwrap_or_else(|| id.rsplit_once('/').map_or("", |(dir, _)| dir));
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
        } else if new.is_some() {
            // Never an existing file.
            Some(fs::File::create_new(root.join(&to)).map(drop))
        } else if self.refuse_unfinished() {
            None
        } else {
            Some(self.move_entry(&root.join(id), &root.join(&to)))
        };
        // Also takes away the row of a new file.
        refresh(&mut self.files, &root, |f| f == dir);
        match done {
            None => {}
            Some(Ok(())) => {
                self.file_list.stale = true;
                self.files.select(&to);
                if new.is_some() {
                    self.open_for_user(&root.join(&to));
                }
            }
            Some(Err(e)) => self.notice = Some(format!("Could not name it {name}: {e}")),
        }
    }

    /// Renames on disk, and open documents with it.
    fn move_entry(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (entry_path(from)?, entry_path(to)?);
        // The system would replace the other file without a word.
        if to.symlink_metadata().is_ok() && !same_entry(&from, &to) {
            return Err(io::Error::other("that name exists already"));
        }
        // A file that was deleted may still be open.
        if self.docs.iter().any(|d| d.path == to) {
            return Err(io::Error::other("a file with that name is open"));
        }
        fs::rename(&from, &to)?;
        self.follow.own(&from);
        self.follow.own(&to);
        self.follow.forget(&from);
        for doc in &mut self.docs {
            if let Ok(rest) = doc.path.strip_prefix(&from) {
                // Joining an empty path would add a separator.
                doc.path = if rest.as_os_str().is_empty() {
                    to.clone()
                } else {
                    to.join(rest)
                };
            }
        }
        Ok(())
    }

    pub fn ask_delete(&mut self) {
        if self.refuse_unfinished() {
            return;
        }
        let (Some(root), Some(id)) = (&self.folder, self.selected_id()) else {
            return;
        };
        match entry_path(&root.join(&id)) {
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
            Err(e) => self.notice = Some(format!("Could not delete {id}: {e}")),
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
        self.file_list.stale = true;
        if let Some(root) = &self.folder {
            refresh(&mut self.files, root, |_| true);
        }
    }
}

pub fn view(s: &Ide, k: &Kit, layer: &mut Vec<El>) -> El {
    let pane = col().w_full().h_full();
    let Some(folder) = &s.folder else {
        return pane
            .padding(12.0)
            .child(text("No folder open").font(k.ty.ui).color(k.c.text_muted));
    };
    let title = folder
        .file_name()
        .unwrap_or(folder.as_os_str())
        .to_string_lossy()
        .into_owned();
    let tree = Tree::new(
        |s: &Ide| &s.files,
        |s: &mut Ide| &mut s.files,
        FileNode::label,
    )
    .name("Files")
    .row(TreeItem::file)
    .scroll_bar(true)
    .open_on_click(true)
    .on_open(|s: &mut Ide, id, tx| {
        if let Some(folder) = &s.folder {
            s.open_for_user(&folder.join(id));
            s.run_effects(tx);
        }
    })
    .on_menu(|s: &mut Ide, id, at, _| {
        s.files.select(id);
        s.menu = Some(at);
    })
    .on_background_menu(|s: &mut Ide, at, _| {
        s.files.clear_selection();
        s.menu = Some(at);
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
    .grow(1.0)
    .min_h(0.0);
    let pane = pane
        .child(
            text(title)
                .font(k.ty.small_medium)
                .color(k.c.text_muted)
                .padding(10.0)
                .truncate(),
        )
        .child(tree);
    let item = |id: &'static str| {
        MenuItem::new(s.commands.title(id))
            .key(format!("explorer/{id}"))
            .on_select_tx(move |s: &mut Ide, tx: &mut Tx| {
                s.menu = None;
                run_command(s, id, tx);
            })
    };
    let mut menu = context_menu("explorer/menu", pane, s.menu).item(item("explorer.newFile"));
    if s.selected_id().is_some() {
        menu = menu
            .item(item("renameFile"))
            .item(item("deleteFile").danger(true));
    }
    menu.on_close(|s: &mut Ide| s.menu = None).build(k, layer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(files: &Files, id: Option<&str>) -> Vec<String> {
        files.children(id).map(str::to_owned).collect()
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
        fs::write(dir.path().join(format!("{TEMP}0")), "").unwrap();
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
}
