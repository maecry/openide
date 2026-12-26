//! OpenIDE: a native IDE with a built-in coding agent. This is the first proof window.

use rune::{App, AppSpec, Cx, El, TextEdit, col};
use rune_kit::shell::{PaneState, SplitView};
use rune_kit::{CodeEditor, FileNode, FileTree, Tree, TreeItem, TreeModel, root};

struct Ide {
    files: TreeModel<FileNode<()>>,
    sidebar: PaneState,
    code: TextEdit,
}

fn init() -> Ide {
    let files = ignore::WalkBuilder::new(".").build().flatten().filter(|e| e.depth() > 0).map(|e| {
        let path = e.path().strip_prefix(".").unwrap_or(e.path()).to_string_lossy().replace('\\', "/");
        (path, e.file_type().is_some_and(|t| t.is_dir()))
    });
    Ide {
        files: FileTree::new().key("explorer/tree").build_paths(files),
        sidebar: PaneState::new(260.0).range(180.0, 480.0),
        code: TextEdit::new(include_str!("../Cargo.toml")),
    }
}

fn view(s: &Ide, cx: &mut Cx<Ide>) -> El {
    let k = rune_theme_opencode::kit(cx.system_dark());
    let tree = Tree::new(|s: &Ide| &s.files, |s: &mut Ide| &mut s.files, FileNode::label)
        .name("Files")
        .row(TreeItem::file)
        .scroll_bar(true)
        .build(s, k)
        .grow(1.0)
        .min_h(0.0);
    let editor = CodeEditor::new(&s.code)
        .key("editor/code")
        .label("Editor")
        .language("toml")
        .scroll_bar(true)
        .height(cx.layout_size("editor/pane").map_or(400.0, |size| size[1]))
        .on_edit(|s: &mut Ide| &mut s.code)
        .build(k);
    let body = SplitView::new(col().key("editor/pane").w_full().h_full().child(editor))
        .sidebar(&s.sidebar, |s: &mut Ide| &mut s.sidebar, col().w_full().h_full().child(tree))
        .titlebar(false)
        .build(k);
    root(body, Vec::new())
}

fn main() {
    App::new(AppSpec {
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        ..AppSpec::new("OpenIDE", (1200.0, 760.0), init, view)
    })
    .run();
}
