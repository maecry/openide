# Working on OpenIDE

Rust 1.100, edition 2024, Windows first. UI: Rune, pinned by `rev` in the root `Cargo.toml` (never a branch).
Snippets are condensed from code that was compiled and run at that rev on Windows 11, unless marked **not verified**; `..` and
names are placeholders.
Rune source: `~/.cargo/git/checkouts/rune-*/fe9b5cf/`. Do not guess signatures, grep `docs/api-index.md` (rune) and
`docs/kit-api-index.md` (rune-kit). Working code: `crates/rune-kit/examples/{shell,tree,tab_strip,diff}.rs`, `examples/`.

## Checking UI work
```sh
export WGPU_VALIDATION=0   # needed on this machine, see below
cargo build -p openide
# one run: replay a script, then write the picture and the element tree
./target/debug/openide.exe --script s.json --realtime --at 3 --settle --size 1200x760 --theme dark --snap target/snap/x.png --tree target/snap/x.json
```
- Agent without a provider: `OPENIDE_FAKE_LLM=<file>`, a JSON array of `{"role":"assistant","content":"..","tool_calls":[{"id","name","arguments":"<JSON text>"}]}`.
  Each message sent starts the file again.
- If a test run lists too few tests, another checkout built into the same `target`: touch the sources.
- Set `OPENIDE_CONFIG_DIR` to a temp dir and open a temp folder. Look at the PNG (it is 2x), and at `warnings` in the tree.
- Debug builds only: a release build ignores these flags and opens a real window. No window opens. Flags Rune does not know come back from `rune::extra_args()`; `rune::is_headless()` tells.
- **`WGPU_VALIDATION=0`**: debug builds turn on the D3D12 debug layer. If Windows' optional "Graphics Tools" is older than
  D3D12 itself, `--snap` fails with `no GPU: DX12 D3D12CreateDevice: The parameter is incorrect` (a window falls back to the CPU renderer).
- **`--realtime`** for anything with a thread (agent, watcher, pty): time is otherwise virtual and results are lost. Leave
  slack (0.5 s or more) between steps that wait on a thread, and before `--at`. `App::on_ready` headless also needs it (from source, not verified).

Script: a JSON array, `t` in seconds. An unknown key or step stops the run with a message.
```json
[{"t":0.2,"type":"tap","key":"editor/code"}, {"t":0.4,"type":"type","text":"ab"},
 {"t":0.6,"type":"key","name":"s","cmd":true}, {"t":0.8,"type":"key","name":"F9"},
 {"t":1.0,"type":"file-dialog","path":"C:/tmp/fixture"}, {"t":1.2,"focus_key":"agent/input"},
 {"t":1.4,"type":"drag","key":"t-a.rs","to":"t-c.rs","dur":0.4}, {"t":2.0,"type":"secondary-click","key":"a.txt"},
 {"t":2.2,"type":"click","key":"t-b.rs","button":"middle"}, {"t":2.4,"close_request":true}]
```
`"cmd":true` is Ctrl on Windows; `"shift":true` and `"alt":true` go beside it. `type` goes to the focused field, so tap or `focus_key` first; it types about 30 characters a second, and a step before it is done sends the rest elsewhere. `file-dialog` answers a dialog that is
already open, for a file, a folder or saving; `file-dialog-cancel` cancels it. While one is open the dump has `fileDialog` with its `kind`,
`directory` and `fileName`. `{"focus":false}` and `{"focus":true}` take the window's focus away and give it back (`App::on_focus`). `"wait_s":2` on a keyed step waits for the element (not verified).
A script that opens a `.rs` file (or another with a language server) has to answer `confirm/openide.lsp.deny` first, or the later keys go to that question.
In the dump, `elements` is the flat list (`key`, `path`, `text`, `focused`); `accessibility` repeats the same keys.
A closed `SplitView` pane stays in `elements` (opacity 0, no width, not focusable); only `accessibility` shows that it is gone.
Headless `close_request` runs `app::on_close_request` with all it does (`shut_down`, the tab list), so it is a proper close, but the end of a run is not one.
Headless a closed window keeps drawing, so closing shows only in a real window: `--window-script s.json` replays there (no `close_request`).

## App, state, background threads
```rust
use rune::{ActionScope, App, AppSpec, Chord, CloseResponse, Cx, El, FileDialogOptions, KeyEvent, Keymap, PointerPress, TextEdit, Tx, Waker, col, row, text};
use rune_fs_watch::{RecursiveMode, Watcher};
fn view(s: &Ide, cx: &mut Cx<Ide>) -> El {
    let k = rune_theme_opencode::kit(cx.system_dark()); // &'static Kit: k.c colours, k.ty fonts
    let mut layer = Vec::new();                         // overlays go here
    rune_kit::root(body, layer)
}
App::new(AppSpec {
    fonts: rune_theme_opencode::FONTS, families: rune_theme_opencode::FAMILIES,
    setup: Some(|s: &mut Ide, waker: rune::Waker| s.waker = Some(waker)), // Arc<dyn Fn() + Send + Sync>
    poll: Some(|s: &mut Ide, _secs, _tx: &mut Tx| { let mut hit = false; while let Ok(m) = s.rx.try_recv() { s.on(m); hit = true } hit }),
    ..AppSpec::new("OpenIDE", (1200.0, 760.0), init, view)
}).on_key_capture(on_key).on_close_request(|s: &mut Ide, _tx| CloseResponse::Defer).run(); // or CloseResponse::Close
```
- `init`, `view`, `setup`, `poll` are plain `fn`s: no captures. `App::init(closure)` can capture (not verified).
- **In OpenIDE this is wired once.** A part with a thread takes `ide.wake_handle()` (`Arc<dyn Fn() + Send + Sync>`, usable before the
  window exists, does nothing in tests), keeps its `Receiver` in `Ide`, and adds a pump (`fn(&mut Ide) -> bool`, true if state changed) to `app::poll`.
  Changes on disk: `Ide::files_changed` (`watch.rs`) gets each debounced batch of paths. After agent edits call `reload_clean_docs()`.
- `poll` also runs after every handler, before the view, and there runs the `Effect`s a handler without `Tx` left. Leave them on purpose
  where a component moves the focus after your callback (the tree does after `on_rename`).
- Thread to UI: `sender.send(msg)`, then `waker()`. `poll` drains the channel and returns true if state changed.
  `rune::task::spawn("name", move || ..)?` uses a small shared pool; use `std::thread` for something that runs for long.
- Closing with unsaved work: `on_close_request` opens a dialog and returns `Defer`; the dialog's button calls `tx.close_window()`, which
  closes without asking again (checked in a real window). `tx.quit()` also exists (not verified).
- Editor settings: `ide.cfg.editor` (`EditorConfig`), always in range; change it with `Ide::set_editor` or `Config::change_editor`. Whatever is wrong under
  `editor` in the file counts as the nearest number or the default, and `Config::editor_kept` writes it back until the user changes that setting. A wrong type
  anywhere else in `config.json` makes the whole file unreadable.
- What a save by the user tidies comes from `Ide::tidied` and goes in with `Doc::save` or `Doc::save_to`, with every caret and selection. Nothing else that writes files calls it.
- `Ide::save_cfg` writes only what differs between `cfg` and `cfg_was` (as last read or saved) into what the file says by then, through `Config::save_changes`: unknown keys and what another
  program wrote stay. Whatever takes in the file sets `cfg_was` too. For a file that exists never use `Config::save`, which writes all of it.
- `Config::load` fails on a file it cannot read or parse, after a tenth of a second of trying if another program has it to itself. `Ide::cfg_error` is then set, and `save_cfg` leaves the file alone and shows why.
- `Config::{open_files, active_file}` are empty while a folder is open: `open_folder` clears them on disk before a file is read, so that a file that
  stops the app does so once, and only `Ide::remember_tabs` (from `shut_down`) fills them. It reads the settings file again first and changes only its own
  fields: another window or an editor may have written there. Restored tabs give no field the keyboard, and typing then goes nowhere.
- File icons: `icons::for_file(name)` and `icons::for_folder(name, open)`, never `file_icon` or `TreeItem::file`. Only `app::view` sets the look (`set_look`). The table and
  the SVGs in `assets/material-icons` come from `tools/material_icons.py`; an SVG has to name its colours as `#..`, or Rune draws it in one colour.
- `on_layout` reports only changes: state that holds a size must keep it when the rest is made anew (`AgentPanel::new_chat`).
- A document's identity is `Doc::path`: the real path, or the relative `Untitled-1` while `Doc::untitled`, which must not reach the disk. Ask
  `Ide::is_inside(path)` before a document goes to anything that belongs to the folder (follow mode, the agent, git, a language server): it is false for
  untitled documents and for files from outside, which only the user gets to. For names use `tab_id`; a path outside is never told to the agent.
- **Preview tab:** `Doc::preview`, at most one in each editor group; ask `Doc::is_preview`, which is false with any edit in it, whoever made that. `Ide::preview_file` and `preview_for_user` set it, for what
  the user only looks at, and take the place of the last one through `remove_tab`, which then does not count as closed, unless the disk no longer holds its text; `open_file` and `open_for_user` open a tab to stay, also one that was a preview. It is cleared by `Doc::put` (every
  save), `ask_save_as`, `move_tab`, `move_to_group`, `workbench.action.keepEditor`, `keep_tabs`, and by `tick` after an edit. A path that changes takes it along.
  Follow mode's preview (`Following::preview`) is another tab, not in italics: neither takes the other's. A file the user comes to is no longer follow mode's (`Following::keep`), and a
  change in the user's preview shows in that tab, which stays the user's.
- The italic name of a tab: `TabItem::decorate` puts a `Span` on the texts keyed `label-rest` and `label` in it (at rest, and under the pointer). The strip measures the upright name.
- A document whose path changes gets another editor element, so the keyboard is lost to the next one: push `Effect::Focus(EDITOR)` if `Ide::keyboard` is it (`Ide::save_as`).
- Nothing tells state that the system theme changed; read `cx.system_dark()` in the view.
- Handlers take `|s: &mut Ide|` or `|s: &mut Ide, tx: &mut Tx|`; state changes there re-run `view`.
- `AppSpec::min_size` is the smallest window (`None`: 420 x 400). Ours is 640 x 400, where both side panels leave the editor 12 points; headless `--size` ignores it.
- Children do not shrink by default. A growing scroll area needs `.grow(1.0).min_h(0.0)`.

## Keys and commands
In OpenIDE keys, menus and buttons only call `app::run_command(s, id, tx)`. Where a key works: `commands::applies(id, Place)`. A command (`commands.rs`) is `fn(&mut Ide)`; for what needs a
`Tx` it pushes an `app::Effect`. The pattern under it:
```rust
fn on_key(s: &mut Ide, ev: &KeyEvent, tx: &mut Tx) -> bool {   // App::on_key_capture; true consumes the key
    if s.dialog_open { return false }
    let hit = KEYS.iter().find(|(c, _)| Chord::parse(c).is_ok_and(|c| c.matches_tx(ev, tx))); // "mod+shift+p", "f8", "mod+`"
    if let Some(&(_, id)) = hit { run_command(s, id, tx) }
    hit.is_some()
}
```
- Capture runs before the focused field and before a dialog's Escape. `mod` is Ctrl on Windows.
- The user's keys: `keymap::read` takes `keybindings.json` apart, `Commands::set_user_keys` keeps them, `Commands::press` asks them before the defaults. All three
  go through `Commands::bindable`: only a command with a title, never `openide.agent.allow*`. So a title makes a command bindable: give none to an answer.
- `Ide::saved(path)` runs after each save by the user and reads `config.json` or `keybindings.json` again (`load_cfg`, `load_keys`). Whatever follows a
  setting at run time must be brought up to date in `Ide::take_cfg`. No change of an address may delete a stored key: only the
  user does, by Delete Key or by removing the provider in Settings. Auto save leaves both files out.
- A stored key holds the server it is for, in the same entry of the credential store (`keys.rs`), so no edit of `config.json` can send it elsewhere.
  `keys::to_send(&provider)` is the one way to a key: the key, none, or why nothing may be sent. `keys::confirm` releases one held back. On the key thread.
- The window does not close while the key thread has a write to answer (`Ide::waits_for_keys`, 5 s at most): a new job that changes the store passes `writes` to `key_job`.
- `Chord::same_keys(&other, KeyPlatform::current())` finds `mod+s` and `ctrl+s` alike; `==` does not. `Chord::mods_on` gives `Primary` for Ctrl on Windows.
- A character typed with AltGr comes as `Key::Text` with `ctrl` and `alt`, and `Chord::matches_tx` finds "ctrl+alt+q" in it: `chord::Step::matches` leaves it to the field.
- A chord is one string with a space, in `default_set` and in `keybindings.json`: `("mod+k mod+s", id)`. `chord.rs` reads it (`Keys`, `Step`, also "numpad0") and holds the wait in
  `Ide::chord`, which `app::on_key` drives. A click, another focus, an overlay, the window losing the keyboard and 5 s (`tick`) end it. `bind` panics if one key is another's first step.
  Do not use `App::keymap` for chords: it **does nothing while no element has focus** (also with `ActionScope::WindowFallback`).
- Kept free for commands to come, as in VS Code: Alt+F12, `Ctrl+.`, Ctrl+K Ctrl+F, Ctrl+3,
  F5, F9, Alt+Right. `default_keys_are_vs_codes` holds them: move a key from its second list to its table.
- Undo, Redo, Cut, Copy, Paste, Select All: `Bound::shown`, so the menu shows the key and `on_key` leaves it to the field. As commands they send that key to the field in `Ide::back`
  (`Effect::FieldKey`), and `Ide::sent` keeps `on_key` from taking it.
- A command that changes the text goes through `Ide::edit_text` (`lines.rs`), which makes one undo step, sets `Doc::edited`, scrolls to the caret, and under follow mode's diff only takes that away. Add its id to `commands::edits`.
- When a popup closes, Rune gives the keyboard back to the field that had it, unless the handler calls `tx.focus` or `tx.blur()`.
- `tx.focus` on an element without room (or not shown) does nothing: the keyboard stays where it was, so typing can go into the file. To notice, look at
  `tx.focus_within(key)` in `tx.after_presented(..)`; `tx.read_layout` runs before the frame, too early for that. A `tx.blur()` beside a `tx.focus` is lost:
  blur first and focus in `after_presented`, as `Effect::Focus(find::QUERY)` does.
- An editor mounts with the keyboard if its `TextEdit::focused` is still set. `Ide::remove_tab` clears it; `Ide::keyboard` is where the
  keyboard was as a command began (`app::KEEPS`, else the editor): what closes a tab or asks a question (`Confirm::focus`) gives it back to that. A press on what has no focus of its own takes the keyboard from a field, unless an element around
  it has `.preserve_focus_on_press(true)`.
- Focus: `tx.focus("editor/code", false)`. Ask `tx.focus_within("editor/code")`; `tx.focused()` gives the inner key, `"input"`, for every field.

## Editor groups
- Two at most, side by side (`groups.rs`). `Ide::docs` is one list with the tabs of both, `Doc::group` says which. A file is open once: opening it again goes to the group that has it. For the tabs of a
  group, in order, use `Ide::in_group`: a place in `docs` is no place in a tab strip. `move_tab` and `go_to_nth_tab` count within the group with the focus.
- **"In front" means the group with the focus**: `Ide::active`, `active_doc`, `front_key`, `editor_key`. `Groups::other_front` is the path in front of the other one, and has to follow a path that changes.
  `active` is `None` in an empty second group while `docs` is not empty. Ask `Ide::in_front(path)` for "in front in its own group", as the answers to rename and format do.
- Put a document in front with `show_tab` or `bring_to_front`, never with `active = Some(i)`: its group has to get the focus. A new `Doc` gets `group: self.groups.focused`. Take one out with `remove_tab`
  or `take_doc`, which stay within the group; a group closes with its last tab, and the second then is the first, so **no group number is good after that**.
- Rune picks another element when the focused one goes, also when only its path changes. If it picks an editor, `enter` moves the group, and typing goes into that file. So keep the path of a focusable
  element the same in all states of a view (the same wrappers, also around "nothing here"), and where what has the keyboard has to go, send it on: `keep_in_side`, `keep_in_list`.
- If the keyboard is in an editor, it is in the one of `Groups::focused`. `focus_group` moves only the state, `go_to_group` the keyboard too. `editor::enter` follows a press. `focus_group` closes the list,
  the hint and the card, drops a jump on its way, and takes away follow mode's diff and Source Control's change.
- `groups::key` is the one table of keys that the second group has another name for: `editor2/code`, `/body`, `/top`, `/doc/<id>`, `/breadcrumbs`, `tabs2`, `tabs2-scroll`. What is drawn once for each group goes in there. What is
  only for the group with the focus does not: `editor/match`, `editor/caret`, `lsp/hover-anchor`, the find bar and all popups; the view gives it to that group alone. `editor/pane` is around both.
- With two groups the notices and the find bar are above both. In one group they would go to the other with the focus, and move the text under the press that gave it.
- Follow mode and the bars beside lines know only the document in front, so the other group shows no bars. Follow mode only lists a change to a file that is open in the other group.
- The `SplitPane` `editor/split` is there also with one group, or the first editor would lose its scroll position. An editor that comes up with `TextEdit::focused` takes the keyboard: `unfocus_docs()` before a
  move, as the tab behind the one that moves comes up.

- A tab leaves its strip after 36 points across it (`TabStrip::tear_out`), and only then `groups::landing` decides at the drop, over the `editor/group` of each. The drag carries the tab's id: look up its index and group
  at the drop, a group may have closed. `close_gaps` (`timers`) takes away the gap in the other strip, as Escape calls neither `on_tear_move` nor `on_tear_out`. The keyboard stays where it is: the `pill` of a tab does not take it, `select_on_drag_start(false)` has
  the strip select at the release only (`move_tab` brings up a tab that got another place), and what a drag does goes through `editor::keeping_keyboard`.
- A tab in another group gets another editor, at the top: `Effect::KeepScroll(editor::scroll_key(..))`, before it moves, keeps the lines that show (up and down only).

## Menu bar and window parts
- A menu row is a command's id in `menu_bar::MENUS`, nothing else: title and key come from `Commands`. Only a command with a title, that works in `Place::Elsewhere` or `Place::Editor`. What
  it needs (a document, a folder) goes into `menu_bar::enabled`. Keys: a menu is `menu/file`, its row `menu/<command id>`.
- An open menu is `Overlay::Menu(key)`. `run_command` closes it, and only then the command runs, so a command sees no overlay. `Ide::back` is where the keyboard was before the
  menu (`note_back`: `KEEPS`, `FIELDS`, else the editor): a new field that should get it back joins `app::FIELDS`. A command from a menu must not ask `tx.focus_within`: it is in the menu.
- `Ide::back_at` is that place if it is a button or the like, which `back` calls the editor. Look at both.
- F10 and Alt with a letter are `menu_bar::on_key`, and `Menubar::alt_activation` stays off: Rune remembers what had the keyboard by its own key, "input" for every field, and gives
  it back to the first of them, so typing went into the file. For the same reason never use `tx.save_menu_return_focus`.
- `side/title` is there once, for the view that shows: `app::side_title(name, k)`. The explorer behind another view has none.
- Each section is a card (`app::card`) with `app::GAP` around it, all in `app::view`. The gaps are in the panes: a side bar's content is `GAP` and 8 points of padding narrower than
  `PaneState::width()`, the agent panel's `2 * GAP`. So ask `layout_size` for a width. The card's border covers the first point at its edges.
- The gap above the panel, or below the editor while it is closed, is the grip `panel/resize`; `drag_panel` opens and closes. A closed side pane has a grip of ours at the window's
  edge, `side/pull` and `agent/pull` (`edge_grip`), an open one `SplitView`'s `sidebar-grip` and `inspector-grip`. No drag moves the keyboard into what it opens.
- `Ide::files_closed`: the tree is hidden then, but still there. `show_side(Side::Explorer)` opens it, so go through that before the focus goes to `explorer/tree`.
- Another view of the bottom panel is another entry of `views` in `terminal_view::header`, keyed `panel/tab-<name>`.
- The editor's `TabStrip` gets a `Kit` of its own with `pressed` as the editor's background: it lays that over the active tab. `TabItem::decorate` gets the finished `t-<id>`, with `pill`
  and `close` in its `children`. The strip does not scroll to an active tab that a click did not choose; `timers` does (`tabs-scroll`).
- `editor::leaves_keyboard(&mut el, key)` sets `.preserve_focus_on_press(true)` on a part that Rune built, such as the handle of a `SplitPane` or a tab's `pill`.
- `.preserve_focus_on_press(true)` around a button does not hold for the button: set it on the button itself, also on the `<key>-trigger` in the header of a `Collapsible`.
- Look at a new text in the light theme too: a `title_with` or `label_with` that ignores its colour is white there.

## Components (`.build(k)` returns an `El`; `.key(..)` as noted)
```rust
// Explorer. Model in state: paths use '/', ids are the paths; the model's key becomes the tree's key. Row keys: the path ("src", "a.txt").
s.files: TreeModel<FileNode<()>> = FileTree::new().key("explorer/tree").build_paths([("src", true), ("src/main.rs", false)]); // (path, is_dir)
Tree::new(|s: &Ide| &s.files, |s: &mut Ide| &mut s.files, FileNode::label).name("Files").row(TreeItem::file).scroll_bar(true)
    .on_open(|s: &mut Ide, id, tx| ..).open_on_click(true).on_menu(|s: &mut Ide, id, at: PointerPress, _| s.menu = Some((id.to_owned(), at)))
    .on_toggle(|s: &mut Ide, id, open, _| ..)               // lazy folders: add them with insert_branch(parent, id, node), children with insert
    .on_rename(|s: &mut Ide, id, new_name, _| ..)          // started by s.files.begin_edit_stem(&id, name)
    .build(s, k).grow(1.0).min_h(0.0)                       // .on_background_menu for the empty space below the rows
// TreeModel has no remove: build a new model and copy what stays (`explorer::refresh`). That drops an inline edit in progress.
// Dragging rows: .on_drag_payload(|s, id| Some(DragPayload::new(DraggedEntry(id.to_owned())))), and in .row_el(|s, node, row, el| ..)
// el.on_payload_drop_as(|s: &mut Ide, d: &DraggedEntry, _, tx| ..).on_payload_hover(|s: &mut Ide, h: &PayloadHover, _| ..h.over()..).
// The innermost target gets the drop. One that refuses it (`accepts_payload`) hands it to the element around it: take it and do nothing.
// Tabs. State: tab_drag: TabDragState::new(). Tab key: "t-<id>", also what the strip measures by: do not re-key. Middle click closes.
TabStrip::new("tabs", TabOrientation::Horizontal).tabs(s.tabs.iter().map(|t| TabItem::new(t.id.as_str(), t.name.as_str())))
    .active(s.active.as_deref()).viewport_width(cx.layout_size("tabs").map(|z| z[0])).drag_state(&s.tab_drag, |s: &mut Ide| &mut s.tab_drag)
    .on_select(|s: &mut Ide, id, _| ..).on_close(|s: &mut Ide, id, _| ..)
    .on_reorder(|s: &mut Ide, r: TabReorder, _| { let t = s.tabs.remove(r.from); s.tabs.insert(r.to, t); }).build(k)
// Editor. State: code: TextEdit::new(text); fields text, anchor, focus (bytes); set_caret(b), set_selection(a, b),
// insert(".."), replace_text_recorded(..) (one undo step). A new one has its caret at the end. Pasted \r\n becomes \n.
// .plain() drops the frame and focus ring; .on_edit_opt(..) for text that may be gone. Key a parent by file, or files share a scroll position (not verified).
// Language: rune_kit::syntax::lang_for_path(path) -> Option<&'static str>.
CodeEditor::new(&s.code).key("editor/code").label("Editor").language("rust").scroll_bar(true)
    .height(cx.layout_size("editor/pane").map_or(400.0, |z| z[1]))   // without a height it is only as tall as its text
    .on_edit(|s: &mut Ide| &mut s.code).on_change(|s: &mut Ide, _| s.dirty = true).build(k)
// .text_highlights([k.find_highlight(range, current).key("editor/match")]): tx.scroll_center_unless_visible_in("editor/body", "editor/match")
// scrolls to one without the focus. .reveal_caret_on_focus(true) scrolls to the caret; off by default.
// .style(TextStyle) sets size and line height, also of the line numbers. .wrap(true) leaves a long word cut off with nothing to scroll:
// use .wrap_anywhere(on). .indent(IndentStyle::Spaces(n) | Tabs) is only for the Tab key and Enter. A tab character is drawn four columns wide:
// `El::mono_tab_columns` does not reach the text in a CodeEditor, and the line numbers of wrapped lines count on four (from source).
// FindBar draws the query field, count and buttons, `.option(el)` adds toggles. Matches come from `search::Matcher`, as in the Search view.
// It does not wrap: without room its field shrinks to nothing, cannot take the focus (`find::NARROW`, `find::MIN_WIDTH`).
// `TextEdit::content_revision` starts over with each `TextEdit`: it does not tell two texts of one file apart.
// Diff. State: diff: DiffState::new(vec![FileDiff::from_texts("src/a.rs", old, new)]). Give its parent a height.
DiffView::new(|s: &Ide| &s.diff, |s: &mut Ide| &mut s.diff).build(s, k)      // set_mode(DiffMode::Split) for two columns: compiled only
// In OpenIDE start with `app::new_diff(get, get_mut)`, never `DiffView::new`: a debug build stops in Rune (`cache_commit.rs:273`) if a
// diff leaves the screen, the window then gets more elements, and a view asks for a size. Rune's `TreeState::rollback_undo` loses rows it kept.
// One `DiffState` per place, for good: give it `set_files` or `adopt_prepared`. A new one starts its `rev` over and Rune draws old rows.
// .code_font(TextStyle) sets a diff's face (13 on 20 points if not set). `adopt_prepared` also takes over the wrap of what was prepared: call
// `set_wrap` after it. The agent's and the inline edit's diffs keep the default face: they split long lines by its width.
// `DiffView` never shows a difference in \r or a file with a NUL (`agent_panel::visible_texts` spells them out). Long lines hide to the right unless
// `state.set_wrap(true)`. Scroll bars are hidden while idle: say so if something important may be cut.
// It also cuts every line at 4096 bytes, even when wrapping, and one byte can become four (`agent_panel::split_long_lines`).
Markdown::new(text).key("agent/message-0").build(k)     // loads no images; links do nothing without .on_link
TextArea::new(&s.input).width(None).auto_grow(2, 8).on_edit(..).on_submit(|s: &mut Ide, tx| ..)   // Enter submits, Shift+Enter is a new line
Collapsible::new("title", open).key("agent/tool-0").on_toggle(|s: &mut Ide| ..).child(body).build(k)  // the header's key becomes "agent/tool-0-trigger"
AnsiLogView::new(&AnsiLog::parse(output)).wrap_anywhere(true).max_height(240.0).scroll_bar().build(k).key("agent/output-0")
col().key("agent/chat").grow(1.0).min_h(0.0).scroll(ScrollSpec::stick_bottom())  // follows new content until the user scrolls up
TextInput::new(&s.input).placeholder("Ask").on_edit(|s: &mut Ide| &mut s.input).on_submit(|s: &mut Ide, _| ..).build(k).key("agent/input")
// Panes. State: sidebar: PaneState::new(260.0).range(180.0, 480.0)
SplitView::new(main).sidebar(&s.sidebar, |s: &mut Ide| &mut s.sidebar, side).titlebar(false).build(k)
```
Imports: `rune_kit::{CodeEditor, Dialog, FileNode, FileTree, ..}`, `rune_kit::shell::{TabStrip, SplitView, PaneState, ..}`, `rune_kit::diff::{..}`.

## Overlays and dialogs
```rust
Dialog::new("dialog/unsaved", "Save changes?").description("..").fit().open(s.asking).on_close(|s: &mut Ide| s.asking = false)
    .footer(Button::new("Discard").on_press(|s: &mut Ide| ..).build(k).key("dialog/discard")).build(k, &mut layer);  // returns ()
let side = context_menu("explorer/menu", side, s.menu.as_ref().map(|(_, at)| *at))
    .item(MenuItem::new("Rename").on_select_tx(|s: &mut Ide, tx: &mut Tx| ..)).on_close(|s: &mut Ide| s.menu = None).build(k, &mut layer);
```
- Field with a list under it: `PopupList::new(key, anchor).header(input).items(..).active(Some(i)).on_choose(..).build(k, &mut layer)` leaves the
  keys to the field: `rune_kit::list_nav::NavPolicy::search_list(false).decode(ev, 10)` in the input's `on_key_preview` (`quick_open.rs`).
- A `Dialog`'s body has no padding: `.body_padded(true)`. A `Select` in it is built into the same `layer`, before the dialog; its trigger is keyed
  `<key>-trigger`, its rows `<key>-option-<id>` (`Select::options` with `SelectOption::new(id, label)`).
- An unticked `Checkbox` can hardly be seen in a dark dialog; a `Switch` can. With `.label` and `.description` it lines up at the right of its text.
- The parts of `SegmentedControl::key("settings/page")` are `segment0`, `segment1`; a script taps `"key":"settings/page/segment1"`.
- Box at an element: `Popover::new(key).anchor_key("editor/top").width(w).open(true).close_on_escape(true).on_close_tx(..).child(..).build_overlay(k, &mut layer)`
  (`inline_edit.rs`). Its scrim blocks the rest of the window; a press on it closes, like Escape. It shrinks to a narrow `.boundary(key)`.
- Escape in a `TextInput` only takes its focus away, and an `on_key` of an element around it does not see that key: use `TextInput::on_key`.
- Enter does **not** press a focused button, only Space does. Add `.press_on_return()` to the built button. A held Enter then presses nothing.
- Give a form that replaces another its own `.key(..)`, or Rune takes the fields of one for those of the other ("unkeyed sibling shift").
- Secrets: `SecretInput` in state (no `Clone`, wiped on drop, `take_secret()` moves it out), drawn with
  `TextInput::new(s.key.as_secure_edit()).secure().on_edit(|s| s.key.as_secure_edit_mut())`. Bullets on screen, no text in the dump.
- Use `Dialog` for every question. `rune::MessageDialog` **cannot be answered from a script**: headless it returns `Unsupported` at once.

## System services
- Folder dialog (feature `native-file-dialog`, no `rfd`): `tx.open_folder(FileDialogOptions::new(), |s: &mut Ide, got, tx| if let Ok(Some(dir)) = got { .. })`.
  `tx.open_file` and `tx.save_file` are the same, with `FileDialogOptions { directory, file_name, ..FileDialogOptions::new() }` (`Option`s). The system asks
  before it gives back the name of a file that exists; a script's answer is not asked about.
- Keys: `let c = rune::credentials::Credentials::system();` `c.write_account("openide", id, bytes)?`, `c.read_account("openide", id)?` gives
  `Option<Credential>` (`.secret(): &[u8]`), `c.delete_account("openide", id)?` gives `bool`. **These block: call them off the UI thread.**
  Do not mix with `read`/`write`/`delete`. Headless uses an empty in-memory store that ends with the process; **`cargo test` does not**, so `keys.rs` has its own under `cfg(test)`. A 3000-byte secret fails (`Invalid`).
- **In OpenIDE** use `keys.rs`, and `Ide::active_llm()` for the chosen model: it is cheap, its `stream` reads the key, so call that on a thread.
- Agent: `ide.agent` (`agent_panel.rs`) is the chat and the bridge to the agent's thread. Every approval goes through `AgentPanel::answer`; only the
  buttons of the question call `Ide::answer_agent` with an allow. Never bind keys to `openide.agent.allow*` or give them a title.
- Recycle bin: `tx.trash_paths([path], |s: &mut Ide, res, tx| ..)?`, a method on `Tx`; use native separators. Checked in a real window. Headless **and
  under `--window-script`** nothing is deleted and the callback never runs.
- Programs: `tools::prepare(&mut command, &ide.key_envs())`, then `tools::start(&mut command)?` for the child and its `Group`, never `spawn`, `output` or
  `status` (only a terminal's own shell starts through its pty). `group.kill(&mut child)` ends all of it, dropping the group too, `group.let_go()` lets go what
  a finished child left. Windows makes a process suspended and lets it run after that: `start` holds a lock meanwhile, and `start_no_more`
  (`rune::fast_exit`, `atexit`) takes it before we end. A kill or crash in between still leaves one suspended process: stable std cannot start one inside a job.
  So can `start_no_more`, which gives up after 2 s if a start hangs.
- File watcher: `rune-fs-watch` fits, no `notify` needed. The callback runs on its own thread; keep the `Watcher` in state, dropping it stops it.
  `let mut w = Watcher::new(move |ev| if let Ok(ev) = ev { tx.send(ev).ok(); wake(); })?; w.watch(dir, RecursiveMode::Recursive)?;`
  One write gives several events (`Create`, then `Modify`): debounce. Reload everything when `ev.need_rescan()`.

- Files on the clipboard: `tx.copy_rich(ClipboardContent::new(text).with_files([path]))`, and `.files()` in `tx.read_clipboard(..)`. Windows gets the files
  only, not the text beside them. Headless the clipboard is in memory: copy in the app, then paste. The script's `clipboard` step cannot hold files.

## Files the user moves and copies
- `Ide::refuse_writing()` first in whatever renames, moves, deletes or writes many files: one job at a time, since the watcher's news waits for the
  job and `follow.own` holds for 3 s only. `refuse_unfinished()` is for what may break off a copy: closing the window, another folder.
- Renaming: `Ide::move_entry` (tabs, follow mode, file list). A new name for the user's own files needs `list_files_again()` at once: a file
  that is not in the list counts as an agent's new one, and undoing its change deletes it.
- `Ide::open_below(path)` finds a tab whose file is there or was: its name is taken although nothing is on disk.
- A scripted `drag` with `key` and `to` starts a payload drag. To see it halfway leave out `--settle` and end inside its `dur`.
- `Tree::on_open` is called for a click (with `open_on_click`), again for the second click of a double click, and for Enter and Space. `tx.press_clicks()`
  tells: 1, 2, or 0 for a key. The first leaves the keyboard in the tree; the others give it to the editor.
- Onto a name that must be free: `file_ops::rename_new`, never `fs::rename`, which replaces files on Windows too. For an id of the tree
  `explorer::entry(&ws, id)` gives the real path, inside the folder and with a link itself not followed. `workspace::valid_name` for one name.
- When a job ends its pump calls `follow.waited_since(began)` before anything else, or what the user did just before it, or meanwhile, has run out of its
  3 s. A file written after an entry renewed that way still counts as an agent's.
- A `TextEdit` keeps `focused` when its document leaves the front, and an editor that mounts with it takes the keyboard, from a tree row too.
  `Ide::unfocus_docs()` before a document comes to the front without the keyboard.
- `tx.trash_paths` hands the path of a link to Windows' shell as it is; what that does with the target is not known, so the tree refuses links.

## Terminal
- `ide.terminals` (tab order), `ide.active_terminal`, `ide.panel_open` with `ide.panel == Panel::Terminal`. `Terminal::pid()` is the shell while it runs, `None` after. What the user
  runs in it is a descendant. `terminal.rs` is the model without Rune types, `terminal_view.rs` the panel, its commands and input.
- A focused terminal gets every key except those `commands::applies` allows in `Place::Terminal`: VS Code's `commandsToSkipShell`, as far as we have
  them, and copy and paste. No chord starts there. Add to that list with care.
- The whole screen is one element: `grid(cols, cell_w, cell_h, rows: Vec<Rc<GridRow>>)`, made by Rune for terminals. A `GridRow` is a line with spans,
  `.fill(from, to, color)` behind it, and `.cell_rich(col, width, ..)` for glyphs that must keep their column (wide ones, those from a fallback font).
  `.grid_caret_color` draws over the character, so the cursor is a fill. Colours: `rune_kit::AnsiPalette::from_kit(k)`.
- `--tree` leaves out a grid's text. Headless we set it as the label of `terminal/screen`: look for the `name` of that key under `accessibility`.
- Script: set `COMSPEC` to `cmd.exe`, leave 1 s after opening the panel. `{"type":"clipboard","text":".."}` fills the clipboard, `{"type":"ime","commit":".."}`
  composes, `{"type":"drag","x":..,"y":..,"dx":..,"dy":..}` selects.
- `{"hold":"ctrl+cmd"}` before a `tap` and `{"hold":""}` after make a Ctrl+click, which opens a file named in the output. `{"type":"resize","dw":300,"dh":60}` resizes.
- Answers to a program's queries (`Terminal::set_theme` has the colours) go out in the order asked. Windows' console host answers DA1 itself and drops
  OSC 10/11 queries, so there programs do not learn the theme.
- A paste of several lines into a program without bracketed paste is asked about (`Terminal::asked_paste`): cmd.exe never turns it on.
- `El::portal("window", overlay)` lifts a dialog out of a part that gets no `layer`; its owner still has `focus_within`. The target is `El::overlay_target("window")`;
  without one Rune uses the window's root and says so on stderr. Buttons take Space, not Enter.
- Text for an editor the app draws itself: typing comes as `Key::Text` in `on_key`, composed text only through `App::on_ime` and `.ime_cursor()`.
- `SplitPane::vertical(share, first, second).on_change(..)` for a pane below another. Keep it in the tree while the pane is closed, or the first pane loses its scroll position.

## Output
- A channel of ours is a name in `output.rs`: `ide.output.log("Name").push(text, error)` writes to it and makes it if there is none; one that is always there goes into `Output::default`. On the UI thread only: a worker sends its
  lines with its answer, as `git::noted` does for `scm.rs`. In a pump, `Ide::shows_output` says whether that changed what is on screen. `Ide::show_output(Some("Name"))` opens one.
- A channel of somebody else has an id beside its name (`Output::add`, `remove`), which is also the key in the list: `output/channel-option-<id>`. Its text comes from a file: `output::prepare` on another thread, then `Log::show`, which keeps the lines that are there, and with them the selection and the place.
- Else `Log::push` is the one way in: it bounds, spells out escape codes with `visible` (so do not call that before) and takes logins out with
  `without_logins`, as git's errors and a server's reasons do. Cut a text only after that, or with `clean_start`. A source that can flood needs a limit for each pump, as `Room` in `lsp/mod.rs`. What of a server may name the home folder goes through `transport::without_home` first.
- The view is Rune's `LogView`, which builds only the lines on screen. `AnsiLogView` lays out the whole text each time: only for short ones.
- `git::ask` notes each command inside `git::noted`. A secret must not get into git's arguments: they are shown.

## Side bar and search
- `search.rs` is the engine, `search_view.rs` the view and `Ide::search`. `Ide::select_spots` selects a range of the document in front and scrolls to it:
  `Ide::reveal` puts an unseen highlight keyed `find::CURRENT` at the selection (`TextHighlight::caret` if it is empty: an empty range is skipped).
- Whoever cancels a search drops its receiver; a channel that closes is its end too, `Done` may never come.
- `Tree::row` gets no state, only `Tree::row_el(|s, node, row, el| ..)` does: a row whose text is in the state gets an empty `TreeItem` and a child that
  grows by 10 000, against the 1 of the row's own label.
- `clean span own mismatch` (`keep_scan.rs:526` in Rune's paint cache, debug only) came with two or more virtual lists on screen, one hidden or in a popup counts:
  `virtual_list_nodes` is in the order of the tree, `clamp_u32` in `keep/cold.rs` takes it as sorted by slot. `.screen_box(true)` on `window/top` turns that shortcut off: keep it.
- What stays in the tree while an unkeyed sibling before it comes and goes needs a key of its own (`explorer/files`), or Rune makes it anew and its scroll position is lost.
- What a child of `row_el` adds comes after `TreeItem::trailing`, so a button behind such a text is a child too. A press on a button in a row does not
  open the row; with `.preserve_focus_on_press(true)` the keyboard stays in the field.
- **Changing many files for the user** goes through `Ide::bulk_edit("Replace", edits, ask)` (`bulk.rs`): one `FileEdit` for each file with the `Stamp` it must
  still have and, for an unsaved document, the text it must still hold. It writes on a thread through `write_whole` (temp file, then replace) or in place where that is refused, leaves
  alone what changed, tells follow mode, and reports in one notice. While `Ide::writing()` the watcher's batches wait, saving is refused, and closing the
  window or the folder too (`Ide::unfinished()`, `refuse_unfinished()`).
- Follow mode reads at most 200 files of a batch, those of an agent first. `Follow::own_text(path, Some(text_hash(text)))` after a write leaves out
  exactly that text for 3 s, and what an agent writes over it still shows; plain `own(path)` takes everything there for the user's.
- A dialog opens with the keyboard on the cross in its header. `Effect::Focus(key of a button)` pushed together with the overlay moves it there.
- A test with follow mode on makes its files before the folder is opened (else they are an agent's), polls with `testing::until`, and ends with `testing::sync`.
- A name being typed in a tree stays in edit, uncommitted, if a command takes the keyboard and the tree leaves, but is **taken** when a press or
  a closing side bar takes the keyboard first. `Ide::drop_typed_name` drops it; a button that hides the tree needs
  `.keyboard_focus_only().preserve_focus_on_press(true)`, or the name is taken before its command runs.
- To keep a hidden pane and its scroll position: `.h(0.0).clip_y().inert().a11y_hidden()` on a wrapper, and `.min_h(100.0)` on the pane in it, or Rune
  warns of a list that is 0 pt tall. In a script a row of the search view has the key `<file>:<line>:<start>`.

## Source control
- `git status` can run programs that the repository's own `.git/config` names. `Job::Status` goes only through `Ide::refresh_status`, which asks `Scm::used`; only
  `Ide::show_scm` sets that, and another folder starts without it. A view that is open already (`Ide::side`) is not the user opening it: it shows `scm/show`.
  A new place that wants fresh changes calls `refresh_scm`. `Job::Head` runs no program and may go at any time.
- `Scm::send` starts the worker, one for all jobs, in order. `Ide::send_scm` puts in the folder and the keys' names (`Ide::key_envs`) as they are at that moment.
- `Row::entry` is a place in `Status::entries`: change both together, through `rows`. For a group it is the count. Row ids are raw paths of git; show them through `visible`.
- While `Scm::shown` is set, all of `editor/pane` but the cover and the message bars is `.inert()`, which drops the keyboard and refuses it, and keeps the scroll position.
  `Effect::Focus("editor/code")` then goes to `scm/close-diff`. Whatever sets `Ide::active` other than through `show_tab` sets `scm.shown = None` too, and a
  command about the text in front belongs in `commands::about_text`, or, if it writes or loses text, in `commands::acts_unseen`, which only closes the change.
  What takes the selection of the document in front must not take it then (`AgentPanel`'s context, `find_in_files`).
- `Changes::git` can come with no paths at all: a batch is not always about files.
- What changes the index or files goes through `Ide::send_change`, after `refuse_change`: one job at a time. `Scm::busy` is set for all of them, `Scm::writing` not for a
  commit, which may take minutes: an agent's work and the user's saves go on meanwhile. So a save asks `refuse_saving`, not `refuse_unfinished`.
- Git takes an empty list of paths for all files (`add -A`, `reset`), and a folder for all that is in it. `git restore` deletes whatever is in the way of a file, also
  an untracked folder, and empties a file added with `-N`: `scm::replaceable` looks first, again in the worker right before.
- `Entry::from` of a renaming that is staged is unknown to `git add`, which then stages nothing; `git reset` needs it. One path can have two entries, one for each group.
- `Ide::menu` is for the view of `Ide::side`: read it through `menu_of`, and clear it when what it is on leaves, or no key works any more.
- What discarding must find unchanged is looked at in the closure that `git::discard` takes: git's own checks before it can take seconds.
- `%(refname:short)` and `--short` say `heads/x` if there is a tag `x`: branch names are cut from `refs/heads/`. `git switch` takes a name after `--end-of-options`,
  also `-f`, but reads `-` and `@` as others. It fails if only its `post-checkout` hook did: `Switched::hook_failed`.
- The bars beside lines (`Ide::compare_lines`, from `tick`) may run before the view was opened, so only `git::blob` may read for them: `git diff` and `cat-file --textconv`
  run programs. They are asked for by comparing with what was sent last, and again after every `Done::Head`. One `Job::Lines` at a time (`Bars::waits`).
- `Scm::head` is the branch or a short commit: do not take it for a branch where that matters.
- In a test, state changed past `rt.update` does not run the view again: call `rt.update(|_, _| ())` before `rt.frame`.

## Auto save
- `Ide::tick(now)` does what is due and says when to come again; `app::timers` turns that into one wake (`TIMERS`). A new timer joins `tick`. What a
  dialog or a job holds up needs no time: both poll as they end.
- `Doc::edited` is what auto save goes by. Whatever changes `Doc::text` for the user sets it (`replace_recorded` does), else that text is not saved by itself.
  `None` with unsaved text means a save failed, or the window closes without saving.
- Auto save writes only what `Ide::needs_no_question` allows, through `Ide::write_docs`. After a delay it never tidies.
- Leaving the editor: `El::on_focus_within_change` on `editor/pane` only sets `Ide::left`; `app::timers` acts on it once something else has the keyboard.
  It comes also when the keyboard goes nowhere for a frame (the find bar opens), when Escape takes it, and when an overlay opens: none of these is leaving.
  While an overlay is open the question waits (`Ide::settling`); one frame after it closed the keyboard is back in the pane, or it was a leaving.
- The right-click menu of a text field belongs to the system, not to Rune's elements: the field keeps the focus. Headless it is `popupMenu` in the dump, and
  a scripted Escape goes to the field and not to the menu.
- Documents are written by `bulk::write_doc`: through `write_whole`, or in place where `must_stay` says that another file would not be the same or the
  system refuses. `write_whole` uses `ReplaceFileW`, never a rename over the file, which would give it the folder's rights and drop its streams.
- A question on the way of Save All (and Quit) goes on with the rest through `Ide::saving_all`, a Save As dialog through its `Then`.
- `ReplaceFileW` always gets a backup name of ours (`<temp>-old<n>`): without one Windows moves the old file to `name~RF<hex>.TMP`, which every watcher
  sees. Only `after_replace` decides whether the temp file and the backup may go; what may be the only copy stays and is named.
  It also gives the new file the old rights again, to which `ReplaceFileW` adds those of the folder: `icacls` does not show all of a difference, `bulk::rights_of` does.
  All that stays, and rights that could not be kept, goes into `kept` (`Ide::kept`), a bar that only its Dismiss takes away; `Ide::notice` goes with the next tab or save. The new file gets
  the rights of the old one, so `can_go` asks first whether that one can be deleted: else each save would leave a copy.
  Tests put a `bulk::System` in place of the system's calls. The prefix is `openide_agent::workspace::TEMP`; the agent's tools pass over such names.
- In a test `window()` has no poll: set `rt.poll`. `tx.after_presented` waits until `answer_after_presented` is called (`save.rs`, `settle`).
- The agent's `write_file` is refused for a file not read whole since it last changed (`Agent::seen`), before any question.
- Follow mode may read a file between two saves and take that in after the second: `Follow::is_past_save` knows the first.

## Language servers
- `lsp/transport.rs` is the program and its pipes, `lsp/client.rs` one server. `Conn::start(Launch { .. }, ide.wake_handle())` returns at once, `Client::new(name, conn, root, now)`
  sends `initialize`. Send nothing else until `Event::Ready`: the client does not hold it back, and a debug build stops there.
- `lsp/mod.rs` decides when one runs. Only `Ide::want_server(path)` starts one, or asks (`Overlay::Confirm`, answered by the untitled `openide.lsp.allow` and `.deny`). It is called where the
  **user** brings a file up: `Ide::brought_up` (`open_for_user`, `go_to_tab`), a click in the file tree, `open_start`, `restore_tabs` (the tab in front only), `next_wants_server`. Never call it from `open_file`, `show_tab`,
  follow mode or for an agent. After it, `Effect::Focus` only while `overlay` is `None`: the question has the keyboard.
- `Ide::servers_allowed(folder)` goes by the folder's real path in `Config::language_server_folders`, never by anything in the folder. The file on disk is right about that map: `save_cfg` takes it from
  there, so a change goes to the disk first (`remember_answer`). While that file cannot be read the map is empty (`forget_folders`). The command comes from `SERVERS` or the user's settings, never from the folder.
- `Ide::open_for_user` tells whether the file opened. Do not look at `notice` for that: it may be about a server.
- Whatever takes the place of a question without `openide.confirm.cancel` (`close_window` does) clears `lsp.asked`, as it does `saving_all`.
- A new part with clients' state: `Ide::stop_servers` takes clients out (another folder, settings, restart, a server that stopped and starts again). What belongs to a client goes there.
- What servers know of the documents: only `Ide::sync_docs(now, flush)` sends `didOpen`, `didChange` and `didClose`, by comparing `Ide::docs` with `Client::docs` (`Synced`). It runs in `tick`, so nothing that opens,
  edits, renames or closes a document has to say so. Before a request call it with `flush`, then take the client from `Ide::server_for(path)`: `None` if the server is not ready, or the
  document is not told about (over 1 MiB, untitled, outside, another kind). `Synced::version` begins at 1 with each `didOpen`, also after the server started again: a version alone does not tell two texts apart.
- `Ide::next_wants_server` after a command closed a tab; `remove_tab` itself does not ask, as it runs in loops.
- Diagnostics come in through `Ide::take_diagnostics` (`problems.rs`) only: it takes a path as inside the folder without a look at the disk (`below`), drops old versions, and cleans and bounds the texts.
  A server may spell a file in other letters than ours: ask `Problems::in_file`, never `Problems::files`, for a document's. The places in
  `Problems` are UTF-16 of the text that the server had and may lie outside ours: use `Lines::offset`, or `Lines::offsets` for many, never as an index. Text of several lines from a server goes through `transport::fit`.
- A new view of the bottom panel: a value of `app::Panel`, an arm in `terminal_view::view`, a tab in `terminal_view::header` with an untitled command, and its element with the keyboard in `app::KEEPS` and `Ide::close_panel`.
  `panel_open` alone does not mean that a terminal shows, nor that there is one.
- `testing::told(ide, &log)` waits until a fake server has read everything, and gives what it was sent since the last call.
- Tests: `Lsp::path` is empty, so no server is found. `ide.attach_fake("rs", script)` gives a client over pipes, `Starting` until `poll_until(.. State::Ready)`, and the log of what it got.
  A fake that ends is started again as a program that is not there. For a real program put `client::tests::fake_lsp()` into `cfg.language_servers`.
- `Client::pump(now)` is the only place where anything happens, limits too. `Ide::tick` wakes the window at `Client::next_limit`. `true` means there
  may be more: call `wake_handle()`. A request carries an `Ask` that comes back in `Event::Reply`: put the path and text it was about into it. No event at all comes
  for a request that ran out of time, was cancelled or outdated, or was open as the server stopped.
- `Launch::program` is absolute, from `find_program`. Never build a `cmd /c` line for a `.cmd` server: Rust quotes for it, and refuses what it cannot quote.
- End a server with `Client::stop`, whose thread takes up to about 4 s. Dropping a `Client` ends it too but blocks for a moment: not on the UI thread, so use `Ide::stop_servers`.
  A program that ended may leave a child that holds its pipes open, so the writer's thread looks for that; the end of the pipe alone does not tell.
- A request (`Ide::ask` in `typing.rs` is the pattern): `sync_docs(now, true)`, `server_for(&doc.path)`, and only if `client.docs[path].sent` is the editor's text, since a server without change sync still
  gives a client. Look at the capability before the text is copied and flushed. `cancel` the older one of its kind, and put path, `sent` and `at` into the `Ask`. The answer counts only against them: compare with the document as it is now, never just take it.
- `typing::accept` is where a server's edit is refused: any place that is not exactly in the text, or a text around the word that changed, gives `None`. `Lines::offset` goes to the nearest place, so for an edit
  use `Lines::exact`, once with all places. Text to insert does not go through `fit`, which is for the screen.
- The list and the hint never take the keyboard: `typing::on_key` gets the keys in the editor's `on_key`, and `check_typing` (each `timers`) closes both. What may only follow the user's typing hangs on `Lsp::typing`, set there:
  the editor's `on_change` also runs for a paste and an undo.
- Limits: a message 64 MB, a header 8 kB, 64 MB waiting to be written, 256 messages or 64 MB read ahead, 200 for each pump, 60 s for `initialize`. A text from a server is shown
  through `transport::short` or `fit`, Markdown and code through `fit_layout`, which keeps the lines.
- `lsp/jump.rs` has the card about a word, definitions, references and Go Back. **A path from a server is not touched** (`exists`, `canonicalize`, reading a line for a list) before the user goes there: it may name a
  file of another computer, and a look at that sends Windows' credentials there. All go through `Ide::may_open`: inside by `problems::below`, a network path refused, any other local one only for a jump of the user.
- `lsp/edits.rs` has rename and format. **A server's edit is refused whole or made whole**, never without a file. The places of a rename are never clamped (`apply_exact`); those of a format past the end
  of a line or the text count as that end, as the protocol says (`apply`). A closed file with a byte order mark is refused for a place in its first line: servers differ in whether they count the mark. As the answer comes: `file_edits` (bounds, no file operations, `below`, no `.git`), the
  settings files, links (`bulk::is_behind_link`, from the root down), texts and versions of open documents, times of closed ones, exact places in open ones. Closed files are read only after the user's answer:
  `bulk_edit(RENAME, ..)` runs `bulk::check` over all of them on a thread before the first is written. A `FileEdit` without a `matcher` must fit exactly.
- `Lsp::edits_for` is the document that such an answer is awaited for. `Client` gives no event for a request that is lost, so `check_edits` (each `pump_lsp`) sees that none waits any more and says so.
- The places to go back to are `Ide::places_back` (`Ide::back` is where the keyboard was). A new command that takes the user elsewhere calls `Ide::note_place()` just before it.
- Every key drops a definition or references still on their way (`Ide::forget_jump` in `app::on_key`). What needs an answer after a key must not be asked with those `Ask`s.
- After a change of tab the editor before stays for about 0.3 s, fading out, with its highlights: scroll in `Ide::front_key()`, not in `editor/body`, or Rune takes the highlight of the wrong one.
- Markdown from outside with lists or quotes some hundred levels deep overflows the stack in Rune and ends the app: `jump::is_deep` looks first.
- Rune has no event for the scrolling of a `CodeEditor`: `lsp/hover-seat`, an element without size where the word is, has `on_layout`. A card of `HoverCard` that is pressed counts as nothing pressed, which
  takes the keyboard from the field: it needs an `on_press` beside `.preserve_focus_on_press(true)`.
- `lsp_types::Uri` has no paths: use `uri::uri_of` and `uri::path_of`. A `\\?\UNC\..` folder comes back as `\\server\share\..`.
- The fake server: `lsp/fake.rs` (its script is described there) on a thread over `std::io::pipe()`, or the example `fake_lsp <script.json>`, whose script also takes
  `log` and `child`. `cargo test <name>` does not build examples: get the program from a function like `fake_lsp()` in `client.rs`, never from a guessed path.

## Extension host
- `python -I tools/exthost.py` makes `target/exthost`, where a debug build looks (`ext/runtime.rs`, which also holds the versions the script reads). The default takes it from RSCode's release, for
  developers only; `--build` makes it from sources with `vendor/rscode/port`, and with the same `product.json` gives the same bundle, byte for byte.
- Bun runs what `preload` in a `bunfig.toml` of its working directory names (seen; not one of a parent folder or beside the script), also with `--no-env-file --no-install`. So the host's working directory is the runtime folder,
  never the open one. The `.bunfig.toml` in the user's home folder did not run.
- Without `--no-install`, and with no `node_modules` on the way up, Bun fetches a missing package from npm and runs it (seen). With the flag it is an error.
- RSCode's `Runtime::Bun` falls back to Node without failing if no `bun.exe` is beside the program: look for `runtime=bun` in what a try prints.
- `ext/store_native.rs` reads what others made: `manifest` bounds and checks a `package.json` before the crate's `scan_extension` sees it, which has no limit of its own, also not for translated texts.
  Never use `UserExtensions::scan`: it takes every folder for installed if `extensions.json` is missing, and follows an entry anywhere. Before the crate changes that list call `before_change`, and hold the lock it gives.
  Nor its `clean_up`, which can delete what is listed; ours is `clear`. Never walk an extension's folder by a function that calls itself: an overflow of the stack ends the app.
- `Installed::manifest` is what the host gets; what is shown comes from the other fields, which are cut and went through `visible`.
- `ext/host.rs` is the host as the app sees it (`Host`, `FromHost`, `ToHost`: plain values), `ext/native.rs` its thread, `ext/off.rs` both without the feature `extensions`. Only `native.rs`, `settings_native.rs` and
  `store_native.rs` name a type of the vendored crates. `Host::fake()` gives a test the other ends, without a process.
- `Host::stop`, `send` and `take` never wait. Dropping a `Host` ends the host too. The thread of `stop` ends once the process is gone: up to about 9 s if it has to be killed. What the app does not take holds up the
  session (256), then the crate's reader (256 messages or 64 MB), then the host.
- `ToHost` goes out in the order sent, calls and answers. A `FromHost::Call` needs one answer, or the extension waits for ever.
- Who answers a call says the table `services::SERVICES`: `Session`; `Seen`, the session too, and `Ide::take_seen` gets a copy; `App`, which is `Ide::take_call`; `Nothing`. The last, and what is not in the table, `forward` in `native.rs`
  answers with `undefined` itself, and the app never hears of it, but for a line in the log at the 1st, 10th, 100th time. To add a service: a row, an arm in `take_call` (answer at once or keep `req`), then
  `OPENIDE_WRITE_LIST=1 cargo test -p openide the_list_is_current`, which writes `docs/extension-services.md`. What it keeps of a host goes in `Ide::forget_host`.
- `ext/output.rs`: write to the channel `Extension Host` with `Ide::log_host` (a pump takes at most 1,000 lines or 256 kB, `lsp::Room`). The host does not say which extension wrote to the console: `who_wrote` finds its folder in the
  stack that `includeStack` adds, and any extension can lie about that; without one the line begins with `[extension]`, so that none passes for ours. `native::console` parses and cuts such a line on the session's thread:
  whatever takes time for each byte or part of an argument belongs there, or needs a limit before it, as a path has in `path_of` and `in_logs`. A failure of a running extension comes twice, as `$onExtensionRuntimeError` and then as `$onUnexpectedError`.
- Channels of extensions, 100 at most, are files below `extensions-data/logs`, checked by `in_logs` without a look behind a link. The host tells of new text only for the channel it was told to be visible: `tick_channels` compares that with what shows,
  so nothing else has to say so. It reads the last 256 kB, 100 ms after the news, off the UI thread, one file at a time for all channels (one that takes over 10 s holds up no other, three at most), and asks the open file for its real path. `Source::from` of a plain channel never goes back. A log (`{ log: true }`) comes from `$registerLogger`, has its own id for the host (`Source::named`), and its places leave out the times in the file.
- `ext/commands.rs`: `Ide::execute_for_extension` is the one way from an extension to a command of ours: one of `services::ALLOWED`, with no overlay and no question of the agent, within 2 s of `Ext::pressed`. Whatever the user presses
  that belongs to an extension calls `Ext::note_press`; every other key or press, and the first command that runs, end it. Never add a command to `ALLOWED` that opens a list, writes, answers or starts something. For the user or an item of an
  extension: `run_extension_command`. What `$executeCommand` waits for is bounded (`MAX_RUNNING`, `MAX_ARGS`); the user's own press is not. `$getCommands` is answered at the end of a pump, from `ExtCommands::list`, 16 calls at a time and the next only once the session took those: set that to `None` with every change of the commands.
- What an extension says is shown with the extension's name, also in a notice, and through `messages::one_line` or `visible`: its title and its error are its own words.
- `ext/messages.rs`: messages at the lower right, beside the agent panel and above the bottom one, so that they cover no question. Their buttons count 500 ms after they came or moved (`note_seen`, `note_moved`): in a script
  wait that long. Whatever takes a message out of the column pushes `Effect::LeaveGone`, or Rune gives the keyboard that was on it to the agent's Stop or Send. Their 12 s stand still under an overlay and while the keyboard is on one. `modal: true` is `Overlay::ExtensionMessage`, opened by `tick_messages` 100 ms after the last overlay closed (before that `Ide::back` is not right yet), and goes by `Ext::care` as the folder's question does.
- `ext/status_bar.rs`: items get only what our own leave (`status/items` grows from nothing), so give them no width of their own; one that is not wholly in there is drawn as nothing and `inert` (`StatusItems::shows`). A change of an item does not draw the window: `StatusItems::tick` does, every 100 ms at most, so `pump_ext` says
  `false` for it. A press counts if the item was under the pointer for all of the last 500 ms, for which `Shown::places` keeps where it was: an item beside a clock moves all the time and can still be pressed. A key counts if the item had the keyboard as long, as Rune gives it to the neighbour of one that goes; `Ide::leave_item` takes it back to where it was. The layout calls for the row and for each item come one after the other, so nothing is decided in them: `place_items` waits for the frame. A press without pointer and keyboard is a screen reader's and counts. So an item is the same `Button` with and without a command. In a script an item is `status/ext-<n>`, from 1.
- `Launch::kept` takes what the user must hear of the settings file, also from a host that was stopped: nobody reads its `FromHost` any more.
- Bun is not Node: its HTTP server had no `_connectionKey`, and Live Server took each start for a port that is taken. `tools/exthost/bun-gaps.js` runs before the host (`--preload`) and adds what is missing; more of that kind goes in there, with a
  test: `bun test` in `tools/exthost`, with a Bun of the version in `ext/runtime.rs` (`target/exthost/bun.exe test bun-gaps.test.js` there). `tools/exthost.py` copies it, and a folder without it is refused as not complete. Look at such things with `target/exthost/bun.exe --no-install x.js` beside `node x.js`.
- On Windows Bun ends what an extension started when it ends, except what was started with `detached: true` (both seen with `ping`). That is what outlives a normal stop.
- `$reveal` never takes the keyboard, does nothing over a question or a menu, and leaves a view of the panel that has the keyboard.
- `ext/settings_native.rs` has the settings of extensions: their defaults and VS Code's, over them `editor_defaults` (eight values of `EditorConfig`, and nothing else of `config.json`), over all `extensions-data/User/settings.json`.
  That file is read and written there, never by the crate, which has no limit. So `Settings` is loaded without any file. Every text goes through `check`, also the one to be written, and `edit` looks first whether
  a language's block is an object: the crate's `set_property` panics if not. It is written with `bulk::write_doc`, once more if another window was faster.
- The crate compares names of settings each with each (`compare`, `set_registry`, `push_distinct`): with many extensions that took minutes. Use `changed`, make a registry only at the start, and count names in `Room`, which also bounds
  dots: each is an object in another. What an extension has beyond that is left out, and the log says how much.
- `Session::configuration` is set only while `Session::begin` runs. With it the session would take each `update()` itself, wait for an answer to `("workbench", "updateConfiguration")`, and serve the next one inside of that. `Link::handle` answers them.
- `pump_ext` compares `Ext::editor` with `cfg.editor`: whatever changes the editor's settings has not to tell the host. An own file of the app, as this one, goes into `Ide::is_settings_file`, `Ide::saved` and the list in `lsp/edits.rs`.
- We let go what the host started if it ended by itself, following Terminate, with exit code 0 (`Group::let_go`): then only what was `detached` goes on, as above. After a kill, a crash, or a connection that broke first it is ended.
  A program that was let go and still holds the host's pipe or stderr keeps the thread that reads from it alive until it ends.
- A message, and what goes into one, is also bounded by what it takes in memory: `rpc::MAX_MARKS`, `session::MAX_RESTORED`, and `fits` in `native.rs`. A `serde_json::Value` is 72 bytes, so 1 MB of `[0],[0]` was 90 MB.
- The end of the process is seen also while another program holds the host's pipe, but only on Windows (`watch` in the crate). Elsewhere such a crash shows once that program ends.
- The host gets only the variables in `native::PASSED`. One more goes in there, if it can hold no secret.
- The fake host is the example `fake_exthost`, which a test puts in the place of `bun.exe` (its script is described there). `testing::exthost()` is the real one, if it was made, and `testing::install_hello` installs `tests/hello`.
- `ext/mod.rs` decides when the host runs. Only `Ide::check_extensions` starts one; call it after whatever may change that. A good `save_cfg` does at its end, not before the file is written: it reads the settings file
  again before each start, and what that says of disabled extensions wins over a change that is not in it yet. It also has the store list what is installed, and goes on with `Done::Listed`: meanwhile the state is `Waiting`.
  A list that cannot be read (`Done::Listed(Err(..))`) leaves `Ext::installed` as it was; one that is empty because each entry was left out counts, and `Ext::left_out` says why.
- `ext/view.rs` is the Extensions view with installing and uninstalling. `Ext::busy` is set while the store does anything for the user, `Ext::changing` from an install or uninstall until the list has been read again: until then
  `check_extensions` starts no host, wherever it is called from. The job waits in `Ext::job` until `Ext::ending` is empty (`start_change`, from `tick_ext`). Every change ends with a `Job::List`, also one that failed. Only that list ends it (`Ext::list_ends`): one that was asked for before the change does not.
- Whatever changes `disabled_extensions` goes through `Ide::save_enabled`: it reads the file first, as the whole list is written and another window may have disabled one. After it call `check_extensions` whatever `save_cfg` returned: a failed one does not.
- `Ext::package` is the package that the user is asked about: while it is there and no overlay is open, `tick_ext` asks. So a question that another took the place of comes again. `Ext::asks_install` says that the open question is the package's own: only then an answer or `openide.confirm.cancel` is about it. While a package waits no other is read.
- A button of a row sets `Ext::target` and runs its command. One that has the keyboard and is turned off or goes hands it on in `keep_in_extensions`.
- `Ide::stop_host` for whatever stops it on purpose (`stop_extensions` is the user's button: it stays stopped). What belongs to a host is dropped in `Ide::forget_host`. A new one waits in `State::Waiting` until the threads in `Ext::ending` are done: two would share the stored state.
- Without a runtime there is no question about the folder: `check_extensions_at` looks for it first. Why extensions are off goes to the log through `log_off`, for the click on `Extensions off`.
- Ask `Ide::extensions_allowed(folder)`, never the settings: an answer that could not be saved is in `Ext::unsaved`, until the file says something else than it did then. While `Ext::asked` or `ask_due` is set nothing runs, also with an older yes.
- The folder's question comes from `tick_ext`, once no overlay is open, and again if another took its place. `Ext::care` lets no key or click answer it, or the ones about installing and uninstalling (`ext::safe_button`, `app::confirm`), before it was there for 500 ms and 500 ms after the last
  key: in a script wait that long. A `Then` may stop or restart the host: after one compare `Ext::number` before the rest of what the old host said counts.
- Tests: `ide.attach_fake_host(extensions)` gives the other ends of a host that is `Starting`; send `FromHost::Ready`, then `pump_ext`. `Ext::start` and `Ext::find` are there to be replaced.
- `.in-use` below `extensions-data/logs/<start>` is locked while a host writes there. The start of the app deletes the folders without a lock but the newest 10.
- `@vscode/spdlog` in what we build is `tools/exthost/spdlog`, tested with `bun test` there. Without it every output channel stays empty.

## Follow mode
- `follow.rs`: `Follow` is the model (baselines, queue, session), `Following` the threads and what is on screen. `watch.rs` calls `follow_batch` before
  open documents are read again. Whatever writes, renames or deletes files for the user must say so: `follow.learn(path, text, eol, true)` after a write
  (`Ide::learn_saved` does), `follow.own(path)` for a rename or deletion. Else it shows as an agent's change.
- It never pushes `Effect::Focus`, and shows nothing while the keyboard is inside `editor/pane` or `explorer/tree` (both only with a tab open), the tab in front is
  unsaved, or an overlay is open.
- A change that no input caused (made in `poll`) mounts and unmounts **at once**, whatever its `.transition(..)`: call `tx.animated()` there.
- `poll` does not run in an idle window. For a deadline: `tx.wake_after_key(WakeKey::new(n), duration)`, which replaces the one before it.
- Diffs of large texts off the UI thread: `PreparedDiff::new(vec![FileDiff::from_texts(..)])` is `Send`; `DiffState::from_prepared(..)` takes it.
- Bars beside lines: `CodeEditor::gutter_line_fills([GutterLineFill::new(first, last).left_bar(3.0, color)])`, lines from 0.
- To see a motion: `--start 3.2 --frames 80 --fps 25 --out <dir>` instead of `--at`, one PNG each. A copy of `ping.exe` named `claude.exe` stands in for an agent.
- A click on a button takes the keyboard, so a dialog it opens gives the keyboard back to the button. Not so with `.keyboard_focus_only().preserve_focus_on_press(true)` on the built element.
