//! The centre of the window: tabs, the notice bar, and the editor of the active document.

use std::time::Instant;

use rune::{
    Cx, El, InputPress, MultiCaretClick, ScrollSpec, Span, TextHighlight, TextStyle, Tx, col, el,
    icon, row, text,
};
use rune_kit::shell::{
    SplitPane, TabItem, TabItemStatus, TabOrientation, TabOverflow, TabReorder, TabStrip,
    TabTearMove, TabTearOut, TearOutSpec,
};
use rune_kit::{Button, CodeEditor, IconButton, IconButtonVariant, IndentStyle, Kit};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{EDITOR, Effect, Ide, Overlay, name, run_command};
use crate::commands::{KEEP, SPLIT};
use crate::doc::Doc;
use crate::icons::for_file;
use crate::lsp::{jump, typing};
use crate::{find, follow, groups, lines, problems, scm, scm_view, search_view};

/// The face of code at this size, in points.
pub fn font(size: f32, k: &Kit) -> TextStyle {
    TextStyle {
        size,
        line_height: (size * 1.5).round(),
        ..k.ty.mono
    }
}

/// The key of the element around a document's editor. By file, so that one file's scroll position is
/// not used for another.
pub fn doc_key(s: &Ide, doc: &Doc) -> String {
    let key = groups::key(doc.group, "editor/doc");
    format!("{key}/{}", s.tab_id(&doc.path))
}

/// What scrolls a document's editor up and down. The end of it is Rune's.
pub fn scroll_key(s: &Ide, doc: &Doc) -> String {
    let code = groups::key(doc.group, EDITOR);
    format!("{}/{code}/scroll-scroll-area/scroll", doc_key(s, doc))
}

pub fn view(s: &Ide, cx: &Cx<Ide>, k: &Kit, layer: &mut Vec<El>) -> El {
    let mut bars = Vec::new();
    if let Some(notice) = &s.notice {
        let id = "notifications.clearAll";
        bars.push(notice_bar(notice, "editor/notice", id, cx, k));
    }
    if !s.kept.is_empty() {
        let id = "openide.kept.dismiss";
        bars.push(notice_bar(&s.kept.join("\n"), "notice/kept", id, cx, k));
    }
    if let Some(said) = &s.key_problems {
        let id = "openide.keys.dismissProblems";
        bars.push(notice_bar(said, "editor/key-problems", id, cx, k));
    }
    let covered = s.scm.shown.is_some();
    let mut above = Vec::new();
    if !covered {
        above.append(&mut bars);
    }
    let width = cx.layout_size("editor/pane").map(|z| z[0]);
    let (bar, marks) = find::view(s, width, k).unzip();
    above.extend(bar);
    let marks = marks.unwrap_or_default();
    // Over both groups: in one of them they would move the text under a press that gives that group
    // the focus.
    let split = s.groups.split;
    let (over, within) = match split {
        true => (above, Vec::new()),
        false => (Vec::new(), above),
    };
    let (first, second) = match s.groups.focused {
        0 => (marks, Vec::new()),
        _ => (Vec::new(), marks),
    };
    let first = group(s, cx, 0, within, first, k, layer);
    let second = match split {
        true => group(s, cx, 1, Vec::new(), second, k, layer),
        false => el(),
    };
    // There also with one group, or its editor would lose its place as the second comes.
    let mut groups = SplitPane::horizontal(if split { s.groups.ratio } else { 1.0 }, first, second)
        .key("editor/split")
        .handle_key("editor/split-handle")
        .label("Resize the editor groups")
        .disabled(!split)
        .divider_width(if split { 1.0 } else { 0.0 })
        // Without room for both of these each gets half.
        .min_sizes(
            if split { MIN_GROUP } else { 0.0 },
            if split { MIN_GROUP } else { 0.0 },
        )
        .on_change(|s: &mut Ide, ratio| s.groups.ratio = ratio)
        .build(k);
    leaves_keyboard(&mut groups, "editor/split-handle");
    let groups = col()
        .key("editor/groups")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(groups);
    let mut parts = over;
    parts.push(groups);
    if covered {
        // They stay, for their place, but nothing typed or pressed may reach them.
        parts = (parts.into_iter())
            .map(|part| part.inert().a11y_hidden())
            .collect();
    }
    col()
        .key("editor/pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        // The find bar needs more room than a narrow window has for it.
        .clip_x()
        // The find bar is in here too, so going there and back leaves nothing.
        .on_focus_within_change(|s: &mut Ide, within, _: &mut Tx| s.left = !within)
        .fill(k.c.bg_base)
        .children(parts)
        .children(scm_view::change_view(s, bars, k))
}

/// The user is in this group now, by the pointer.
fn enter(s: &mut Ide, group: usize) {
    if s.groups.focused != group {
        s.go_to_group(group);
    }
}

/// One editor group: its tabs, `bars`, and the document in front with these marks.
fn group(
    s: &Ide,
    cx: &Cx<Ide>,
    n: usize,
    bars: Vec<El>,
    mut marks: Vec<TextHighlight>,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let key = |key| groups::key(n, key);
    let front = s.front_of(n);
    let focused = s.groups.focused == n;
    let mut parts = Vec::new();
    if s.in_group(n).next().is_some() {
        parts.push(tabs(s, cx, n, front, k, layer));
    }
    if let Some(doc) = front {
        parts.push(breadcrumbs(s, doc, k));
    }
    parts.extend(bars);
    let height = cx.layout_size(key("editor/body")).map(|z| z[1]);
    let body = match front {
        Some(doc) => {
            let (path, changed) = (doc.path.clone(), doc.path.clone());
            let e = &s.cfg.editor;
            // Each of these keys is there once.
            if focused {
                marks.extend(follow::first_line(s, doc, k));
                marks.extend(jump::anchor(s, doc));
                if s.reveal {
                    marks.push(search_view::reveal_mark(&doc.text));
                    marks.push(lines::caret_mark(&doc.text));
                }
            }
            col()
                .key(doc_key(s, doc))
                .w_full()
                .h_full()
                .child(
                    CodeEditor::new(&doc.text)
                        .key(key("editor/code"))
                        .label(["Editor", "Second editor"][n])
                        .plain()
                        .language(doc.language())
                        .scroll_bar(true)
                        .reveal_caret_on_focus(true)
                        .text_highlights(marks)
                        .text_decorations(problems::underlines(s, doc, k))
                        .gutter_line_fills(scm::gutter(s, doc, k))
                        .height(height.unwrap_or(400.0))
                        .style(font(e.font_size, k))
                        // Else a long word would go on out of sight, where nothing scrolls to it.
                        .wrap_anywhere(e.word_wrap)
                        .indent(match e.insert_spaces {
                            true => IndentStyle::Spaces(e.tab_size),
                            false => IndentStyle::Tabs,
                        })
                        .on_edit_opt(move |s: &mut Ide| {
                            s.docs
                                .iter_mut()
                                .find(|d| d.path == path)
                                .map(|d| &mut d.text)
                        })
                        .on_change(move |s: &mut Ide, _: &mut Tx| {
                            s.reveal = false;
                            if let Some(d) = s.docs.iter_mut().find(|d| d.path == changed) {
                                d.edited = Some(Instant::now());
                            }
                            s.text_changed();
                        })
                        .on_key(typing::on_key)
                        // Ctrl is for the definition.
                        .multi_caret_click(MultiCaretClick::Alt)
                        .on_focus_change(move |s: &mut Ide, on, _: &mut Tx| {
                            if on {
                                enter(s, n);
                            }
                        })
                        .on_input_press(move |s: &mut Ide, press: &InputPress, tx: &mut Tx| {
                            // With Ctrl the press gives no focus.
                            enter(s, n);
                            jump::on_press(s, press, tx)
                        })
                        .on_hover_offset(move |s: &mut Ide, at, tx: &mut Tx| {
                            // The card is for the group with the focus.
                            if s.groups.focused == n {
                                jump::on_hover(s, at, tx);
                            }
                        })
                        .build(k),
                )
                .children(follow::diff_view(s, &doc.path, k))
        }
        None if s.folder.is_none() && n == 0 => {
            let button = |id: &'static str, key: &str| {
                Button::new(s.commands.title(id))
                    .on_press(move |s: &mut Ide, tx: &mut Tx| run_command(s, id, tx))
                    .build(k)
                    .key(key)
            };
            col()
                .w_full()
                .h_full()
                .center()
                .gap(8.0)
                .child(button(
                    "workbench.action.files.openFolder",
                    "editor/open-folder",
                ))
                .child(button(
                    "workbench.action.files.openFile",
                    "editor/open-file",
                ))
        }
        None => {
            let empty = col().w_full().h_full().center().child(
                text("Select a file to edit it")
                    .font(k.ty.ui)
                    .color(k.c.text_faint),
            );
            match s.groups.split {
                true => empty
                    .key("editor/empty")
                    .on_press(move |s: &mut Ide| s.go_to_group(n))
                    .focusable(false),
                false => empty,
            }
        }
    };
    // What the inline edit hangs from.
    parts.push(el().key(key("editor/top")).w_full().h(0.0));
    parts.push(
        col()
            .key(key("editor/body"))
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(body),
    );
    col()
        .key(key("editor/group"))
        .w_full()
        .h_full()
        .min_w(0.0)
        .clip_x()
        .children(parts)
}

/// A tab is let go outside its strip. `panes` are the groups as they were drawn last.
fn drop_tab(s: &mut Ide, panes: &[[f32; 4]], out: TabTearOut, tx: &mut Tx) {
    let (Some(i), Some(point)) = (s.tab_index(&out.id), out.window_point) else {
        return;
    };
    let group = s.docs[i].group;
    let slot = s.groups.drags[1 - group].incoming_slot();
    let to = groups::landing(point, panes, group, slot);
    keeping_keyboard(s, tx, |s| s.drop_tab(i, to));
}

/// What a drag does to the tabs. The keyboard goes along only if it was in an editor.
fn keeping_keyboard(s: &mut Ide, tx: &mut Tx, act: impl FnOnce(&mut Ide)) {
    let typing = [0, 1].map(|g| tx.focus_within(groups::key(g, EDITOR))) != [false; 2];
    s.note_back(tx);
    act(s);
    if !typing {
        // A question that this led to gives it back to where it was too.
        if let (Overlay::Confirm(c), true) = (&mut s.overlay, s.lsp.asked.is_some()) {
            c.focus = s.back;
        }
        (s.effects).retain(|e| !matches!(e, Effect::Focus(EDITOR) | Effect::Blur));
    }
    s.run_effects(tx);
}

/// The least width of a group, if there is room for two.
const MIN_GROUP: f32 = 120.0;

/// Height of a tab.
const TAB: f32 = 35.0;

/// The active tab goes on into the editor below it: its background, and a line at the top if its
/// group has the focus. Its close button always shows.
fn active_tab(mut tab: El, unsaved: bool, focused: bool, k: &Kit) -> El {
    for part in &mut tab.children {
        // A dot has the place of the button until the pointer comes.
        if part.key_ref() == Some("close") && !unsaved {
            *part = std::mem::replace(part, el()).group_opacity(1.0, 1.0);
        }
    }
    let color = match focused {
        true => k.c.text_accent,
        false => k.c.border_muted,
    };
    // The border of the card takes the first point.
    let line = el().key("tab-line").h(2.0).fill(color);
    tab.child(line.pin(Some(0.0), Some(0.0), Some(0.0), None))
}

/// Has a press on the element with this key, in `part`, leave the keyboard where it is. Whether it is
/// there.
pub fn leaves_keyboard(part: &mut El, key: &str) -> bool {
    if part.key_ref() == Some(key) {
        *part = std::mem::replace(part, el()).preserve_focus_on_press(true);
        return true;
    }
    (part.children.iter_mut()).any(|part| leaves_keyboard(part, key))
}

/// The name of a tab that the next file may take.
fn slanted(mut part: El, len: usize) -> El {
    for child in &mut part.children {
        *child = slanted(std::mem::replace(child, el()), len);
    }
    match part.key_ref() {
        Some("label" | "label-rest") => part.spans(vec![Span::new(0, len).italic()]),
        _ => part,
    }
}

fn tabs(
    s: &Ide,
    cx: &Cx<Ide>,
    group: usize,
    active: Option<&Doc>,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    // Where a tab can be dropped. Splitting is for the text only: a tab let go beside the others of
    // its strip is not meant for a second group.
    let panes: Option<Vec<_>> = match s.groups.split {
        true => (0..2)
            .map(|g| cx.window_layout(groups::key(g, "editor/group")))
            .collect(),
        false => cx.window_layout("editor/body").map(|pane| vec![pane]),
    };
    let panes = panes.unwrap_or_default();
    let other_strip = cx.window_layout(groups::key(1 - group, "tabs"));
    let width = cx.layout_size(groups::key(group, "tabs")).map(|z| z[0]);
    let focused = s.groups.focused == group;
    let active = active.map(|d| s.tab_id(&d.path));
    // `TabStrip` lays this over the active tab.
    let mut look = k.clone();
    look.c.pressed = k.c.bg_base;
    let docs = s.in_group(group).map(|i| &s.docs[i]);
    let items = docs.map(|d| {
        let id = s.tab_id(&d.path);
        let name = d
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let tab = TabItem::new(id.clone(), name.clone())
            .icon(for_file(&name))
            .help(if d.untitled { name.clone() } else { id.clone() });
        let (front, unsaved) = (active.as_ref() == Some(&id), d.dirty());
        let (preview, len) = (d.is_preview(), name.len());
        let tab = tab.decorate(move |tab, _| {
            let mut tab = if preview { slanted(tab, len) } else { tab };
            // Also for a drag.
            leaves_keyboard(&mut tab, "pill");
            match front {
                true => active_tab(tab, unsaved, focused, k),
                false => tab,
            }
        });
        let tab = if preview {
            tab.description("Preview")
        } else {
            tab
        };
        if unsaved {
            tab.status(Some(TabItemStatus::Unread))
                .description("Unsaved changes")
        } else {
            tab
        }
    });
    let strip = TabStrip::new(groups::key(group, "tabs"), TabOrientation::Horizontal)
        .tabs(items)
        .active(active.as_deref())
        .viewport_width(width)
        // As wide as the name.
        .overflow(TabOverflow::Scroll { fade_width: 16.0 })
        .tab_max_width(f32::INFINITY)
        .row_height(TAB)
        .tab_radius(0.0)
        .gap(0.0)
        .label(["Open files", "Open files of the second group"][group])
        .drag_state(&s.groups.drags[group], move |s: &mut Ide| {
            &mut s.groups.drags[group]
        })
        // The press may be the start of a drag, and going to a tab takes the keyboard.
        .select_on_drag_start(false)
        .on_select(|s: &mut Ide, id, tx| {
            if let Some(i) = s.tab_index(id) {
                s.go_to_tab(i);
                s.run_effects(tx);
            }
        })
        .on_double_click(|s: &mut Ide, id, tx| {
            if let Some(i) = s.tab_index(id) {
                s.target = Some(s.docs[i].path.clone());
                run_command(s, KEEP, tx);
            }
        })
        .on_close(|s: &mut Ide, id, tx| {
            // Without a target the command closes what is in front.
            if let Some(i) = s.tab_index(id) {
                s.target = Some(s.docs[i].path.clone());
                run_command(s, "workbench.action.closeActiveEditor", tx);
            }
        })
        .on_reorder(move |s: &mut Ide, r: TabReorder, tx| {
            keeping_keyboard(s, tx, |s| s.move_tab(group, r.from, r.to));
        })
        .tear_out(Some(TearOutSpec {
            detach_distance: 36.0,
            reattach_distance: 24.0,
            lone: true,
        }))
        .on_tear_move(move |s: &mut Ide, tab: TabTearMove, _| {
            let over = |strip: &[f32; 4]| tab.torn && groups::within(tab.window_point, *strip);
            let point = other_strip.filter(over).map(|_| tab.window_point);
            s.groups.drags[1 - group].set_incoming(point);
        })
        .on_tear_out(move |s: &mut Ide, tab, tx| drop_tab(s, &panes, tab, tx))
        .build_layered(&look, layer)
        // Closing a tab with its button leaves the keyboard in the file tree.
        .preserve_focus_on_press(true);
    let split = (!s.groups.split).then(|| {
        IconButton::new(&icons::SPLIT)
            .variant(IconButtonVariant::GhostMuted)
            .label(s.commands.title(SPLIT))
            .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, SPLIT, tx))
            .build(k)
            .keyboard_focus_only()
            .preserve_focus_on_press(true)
            .key("editor/split-button")
    });
    row()
        .w_full()
        .h(TAB)
        .center_y()
        .fill(k.c.bg_deep)
        .child(strip.grow(1.0).shrink().min_w(0.0))
        .children(split)
}

/// Where the document is in the open folder. A file outside it and one without a file have a name
/// only.
fn breadcrumbs(s: &Ide, doc: &Doc, k: &Kit) -> El {
    let name = visible(&name(&doc.path));
    let id = match s.is_inside(&doc.path) {
        true => visible(&s.tab_id(&doc.path)),
        false => String::new(),
    };
    let above = id.rsplit_once('/').map(|(dir, _)| {
        text(format!("{} ›", dir.replace('/', " › ")))
            .font(k.ty.small)
            .color(k.c.text_muted)
            .truncate_head()
            .shrink()
    });
    let mark = icon(for_file(&name), 14.0)
        .color(k.c.icon_muted)
        .a11y_hidden();
    row()
        .key(groups::key(doc.group, "editor/breadcrumbs"))
        .w_full()
        .h(22.0)
        .px(12.0)
        .gap(4.0)
        .center_y()
        .children(above)
        .child(mark)
        .child(
            text(name)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .truncate_head()
                .shrink(),
        )
}

/// The height of a notice from which on it scrolls.
const NOTICE: f32 = 140.0;

fn notice_bar(notice: &str, key: &str, dismiss: &'static str, cx: &Cx<Ide>, k: &Kit) -> El {
    let part = format!("{key}-text");
    // Nothing else shows that there is more: scroll bars are hidden while idle.
    let cut = cx.layout_size(&part).is_some_and(|z| z[1] > NOTICE - 1.0);
    let hint = cut.then(|| {
        text("Scroll to see all of it.")
            .key(format!("{key}-more"))
            .font(k.ty.small)
            .color(k.c.text_muted)
    });
    row()
        .key(key.to_owned())
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .radius(k.radius.md)
        .fill(k.c.layer_02)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(
                    // It may name each file of a Replace All.
                    col()
                        .key(part)
                        .w_full()
                        .max_h(NOTICE)
                        .scroll(ScrollSpec {
                            stick_bottom: false,
                        })
                        .child(
                            text(notice.to_owned())
                                .font(k.ty.ui)
                                .color(k.c.text_base)
                                .wrap_anywhere(),
                        ),
                )
                .children(hint),
        )
        .child(
            IconButton::new(&icons::XMARK_SMALL)
                .variant(IconButtonVariant::GhostMuted)
                .label("Dismiss")
                .on_press(|s: &mut Ide, tx: &mut Tx| run_command(s, dismiss, tx))
                .build(k)
                .key(format!("{key}-close")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{Fixture, window};
    use rune::{ElementInfo, Runtime};

    fn below(rt: &Runtime<Ide>, key: &str) -> Vec<ElementInfo> {
        let mut all = rt.elements();
        let at = all.iter().find(|e| e.key.as_deref() == Some(key)).unwrap();
        let path = at.path.clone();
        all.retain(|e| e.path.starts_with(&path));
        all
    }

    #[test]
    fn tabs_show_unsaved_as_a_dot() {
        let mut f = Fixture::new(&["a.txt", "a file with a longer name.txt"]);
        f.open("a file with a longer name.txt");
        f.open("a.txt");
        let mut rt = window(f.ide);
        rt.frame(0.5);
        // The opacity of the dot and of the close button of the tab in front.
        let marks = |rt: &Runtime<Ide>, tab: &str| {
            let all = below(rt, tab);
            let of = |key: &str| {
                let part = all.iter().find(|e| e.key.as_deref() == Some(key));
                part.map(|e| e.opacity)
            };
            (of("status-mark"), of("close"))
        };
        assert_eq!(marks(&rt, "t-a.txt"), (None, Some(1.0)));
        let other = "t-a file with a longer name.txt";
        assert_eq!(marks(&rt, other), (None, Some(0.0)));
        rt.update(|s, _| s.docs[1].text.insert("new "));
        rt.frame(0.5);
        assert_eq!(marks(&rt, "t-a.txt"), (Some(1.0), Some(0.0)));
        // Under the pointer it is the button again.
        let (x, y) = rt.find("t-a.txt").unwrap();
        rt.pointer_move(x, y);
        rt.frame(0.5);
        assert_eq!(marks(&rt, "t-a.txt"), (Some(0.0), Some(1.0)));
        // Each is as wide as its name.
        let width = |key: &str| below(&rt, key)[0].rect[2];
        assert!(width(other) > width("t-a.txt") + 80.0);
        assert!(width("t-a.txt") < 110.0);
    }

    #[test]
    fn a_notice_that_is_cut_says_so() {
        let mut rt = window(Fixture::new(&[]).ide);
        for (lines, cut) in [(3, false), (30, true), (1, false)] {
            rt.update(move |s, _| {
                s.notice = Some("left\n".repeat(lines).trim_end().to_owned());
                s.kept = vec!["left".to_owned(); lines];
            });
            rt.frame(0.3);
            rt.frame(0.3);
            for key in ["editor/notice-more", "notice/kept-more"] {
                assert_eq!(rt.find(key).is_some(), cut, "{key} {lines}");
            }
        }
    }

    #[test]
    fn the_tab_in_front_is_brought_into_view() {
        let names: Vec<_> = (0..12).map(|i| format!("a longer name {i}.txt")).collect();
        let mut f = Fixture::new(&names.iter().map(String::as_str).collect::<Vec<_>>());
        f.open(&names[0]);
        let paths: Vec<_> = names.iter().map(|n| f.path(n)).collect();
        let mut rt = window(f.ide);
        rt.poll = Some(|s: &mut Ide, _, tx| crate::app::timers(s, tx));
        for path in &paths {
            rt.update(|s, _| s.open_file(path));
            rt.frame(0.1);
        }
        rt.frame(1.0);
        let strip = below(&rt, "tabs")[0].rect;
        let tab = below(&rt, "t-a longer name 11.txt")[0].rect;
        assert!(
            tab[0] + tab[2] <= strip[0] + strip[2] + 1.0,
            "{tab:?} {strip:?}"
        );
        assert!(below(&rt, "t-a longer name 0.txt")[0].rect[0] < strip[0]);
    }

    #[test]
    fn tabs_are_dragged_and_closed_by_the_middle_button() {
        let mut f = Fixture::new(&["a.txt", "b.txt", "c.txt"]);
        for name in ["a.txt", "b.txt", "c.txt"] {
            f.open(name);
        }
        let mut rt = window(f.ide);
        let names = |rt: &Runtime<Ide>| {
            let docs = rt.state.docs.iter();
            docs.map(|d| name(&d.path)).collect::<Vec<_>>()
        };
        let ((x, y), (to, _)) = (rt.find("t-a.txt").unwrap(), rt.find("t-c.txt").unwrap());
        rt.pointer_down(x, y);
        for i in 1..=10 {
            rt.pointer_move(x + (to + 10.0 - x) * i as f32 / 10.0, y);
            rt.frame(0.05);
        }
        rt.pointer_up(to + 10.0, y);
        rt.frame(0.5);
        assert_eq!(names(&rt), ["b.txt", "c.txt", "a.txt"]);
        let (x, y) = rt.find("t-c.txt").unwrap();
        rt.button_down(x, y, rune::PointerButton::Middle);
        rt.button_up(x, y, rune::PointerButton::Middle);
        rt.frame(0.5);
        assert_eq!(names(&rt), ["b.txt", "a.txt"]);
    }

    #[test]
    fn breadcrumbs_follow_the_tab() {
        let mut f = Fixture::new(&["src/ui/view.rs", "a.txt"]);
        let out = f.dir.path().join("out.txt");
        std::fs::write(&out, "").unwrap();
        f.open("src/ui/view.rs");
        f.open("a.txt");
        f.ide.open_file(&out);
        f.ide.new_untitled();
        let mut rt = window(f.ide);
        let shown = |rt: &mut Runtime<Ide>, i: usize| {
            rt.update(|s, _| s.show_tab(i));
            rt.frame(0.3);
            let all = below(rt, "editor/breadcrumbs");
            let texts: Vec<_> = all.into_iter().filter_map(|e| e.text).collect();
            texts.join(" ")
        };
        assert_eq!(shown(&mut rt, 0), "src › ui › view.rs");
        assert_eq!(shown(&mut rt, 1), "a.txt");
        assert_eq!(shown(&mut rt, 2), "out.txt");
        assert_eq!(shown(&mut rt, 3), "Untitled-1");
    }

    #[test]
    fn a_long_name_is_cut_in_the_breadcrumbs() {
        let path = "src/a_very_long_name_that_has_no_room_beside_both_of_the_side_panels.rs";
        let mut f = Fixture::new(&[path]);
        f.open(path);
        let env = rune::Env::new(true, 1.0);
        let mut rt = Runtime::new(f.ide, crate::app::view, (800.0, 500.0), env);
        rt.frame(0.0);
        rt.frame(0.3);
        let all = below(&rt, "editor/breadcrumbs");
        let bar = all
            .iter()
            .find(|e| e.key.as_deref() == Some("editor/breadcrumbs"));
        let end = |r: [f32; 4]| r[0] + r[2];
        let room = end(bar.unwrap().rect);
        for e in all.iter().filter(|e| e.text.is_some()) {
            assert!(end(e.rect) <= room, "{:?} {:?} {room}", e.text, e.rect);
            // Room for the ellipsis at least.
            assert!(e.rect[2] > 5.0, "{:?} {:?}", e.text, e.rect);
        }
    }
}
