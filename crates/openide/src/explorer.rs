//! The file tree of the open folder. Folders are read when they are first opened.

use std::path::Path;

use ignore::WalkBuilder;
use rune::{El, col, text};
use rune_kit::{FileNode, Kit, Tree, TreeItem, TreeModel, natural_cmp};

use crate::app::{Effect, Ide};

/// Node ids are paths from the root, with `/` between names.
pub type Files = TreeModel<FileNode<()>>;

/// A tree with the root's own entries loaded.
pub fn open(root: &Path) -> Result<Files, ignore::Error> {
    let mut files = Files::new().key("explorer/tree");
    load(&mut files, root, None).map(|()| files)
}

/// Adds the entries of folder `id` (`None` for the root), without `.git` and what git ignores.
pub fn load(files: &mut Files, root: &Path, id: Option<&str>) -> Result<(), ignore::Error> {
    let dir = id.map_or(root.to_owned(), |id| root.join(id));
    let walk = WalkBuilder::new(dir)
        .max_depth(Some(1))
        .hidden(false)
        .ignore(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git")
        .build();
    let mut nodes = Vec::new();
    for entry in walk {
        let entry = entry?;
        if entry.depth() == 0 {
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
    nodes.sort_by(|a, b| {
        b.dir
            .cmp(&a.dir)
            .then_with(|| natural_cmp(&a.name, &b.name))
    });
    for node in nodes {
        if node.dir {
            files.insert_branch(id, node.path.clone(), node);
        } else {
            files.insert(id, node.path.clone(), node);
        }
    }
    Ok(())
}

pub fn view(s: &Ide, k: &Kit) -> El {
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
            s.open_file(&folder.join(id));
            s.effects.push(Effect::Focus("editor/code"));
            s.run_effects(tx);
        }
    })
    .on_toggle(|s: &mut Ide, id, open, _| {
        if open
            && !s.files.has_children(id)
            && let Some(folder) = &s.folder
            && let Err(e) = load(&mut s.files, folder, Some(id))
        {
            s.notice = Some(format!("Could not read {id}: {e}"));
        }
    })
    .build(s, k)
    .grow(1.0)
    .min_h(0.0);
    pane.child(
        text(title)
            .font(k.ty.small_medium)
            .color(k.c.text_muted)
            .padding(10.0)
            .truncate(),
    )
    .child(tree)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn names(files: &Files, id: Option<&str>) -> Vec<String> {
        files.children(id).map(str::to_owned).collect()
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
}
