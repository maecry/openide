//! The centre of the window: tabs, the notice bar, and the editor of the active document.

use std::time::Instant;

use rune::{El, MultiCaretClick, ScrollSpec, Span, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::shell::{TabItem, TabItemStatus, TabOrientation, TabOverflow, TabReorder, TabStrip};
use rune_kit::{Button, CodeEditor, IconButton, IconButtonVariant, IndentStyle, Kit};
use rune_theme_opencode::icons;

use crate::agent_panel::visible;
use crate::app::{Ide, name, run_command};
use crate::commands::KEEP;
use crate::doc::Doc;
use crate::icons::for_file;
use crate::lsp::{jump, typing};
use crate::{find, follow, lines, problems, scm, scm_view, search_view};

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
    format!("editor/doc/{}", s.tab_id(&doc.path))
}

/// `strip_width` and `height` are what `tabs` and `editor/body` measured last frame.
pub fn view(s: &Ide, strip_width: Option<f32>, height: Option<f32>, k: &Kit) -> El {
    let mut bars = Vec::new();
    if let Some(notice) = &s.notice {
        let id = "notifications.clearAll";
        bars.push(notice_bar(notice, "editor/notice", id, k));
    }
    if !s.kept.is_empty() {
        let id = "openide.kept.dismiss";
        let mut said = s.kept.join("\n");
        if s.kept.len() > 3 {
            // Nothing else shows that there is more: scroll bars are hidden while idle.
            said = format!("{} messages, scroll to see them all:\n{said}", s.kept.len());
        }
        bars.push(notice_bar(&said, "notice/kept", id, k));
    }
    if let Some(said) = &s.key_problems {
        let id = "openide.keys.dismissProblems";
        bars.push(notice_bar(said, "editor/key-problems", id, k));
    }
    let mut parts = Vec::new();
    if !s.docs.is_empty() {
        parts.push(tabs(s, &s.docs, s.active_doc(), strip_width, k));
    }
    if let Some(doc) = s.active_doc() {
        parts.push(breadcrumbs(s, doc, k));
    }
    let covered = s.scm.shown.is_some();
    if !covered {
        parts.append(&mut bars);
    }
    let mut marks = Vec::new();
    if let Some((bar, found)) = find::view(s, strip_width, k) {
        parts.push(bar);
        marks = found;
    }
    let body = match s.active_doc() {
        Some(doc) => {
            let (path, changed) = (doc.path.clone(), doc.path.clone());
            let e = &s.cfg.editor;
            marks.extend(follow::first_line(s, doc, k));
            marks.extend(jump::anchor(s, doc));
            if s.reveal {
                marks.push(search_view::reveal_mark(&doc.text));
                marks.push(lines::caret_mark(&doc.text));
            }
            col()
                .key(doc_key(s, doc))
                .w_full()
                .h_full()
                .child(
                    CodeEditor::new(&doc.text)
                        .key("editor/code")
                        .label("Editor")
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
                        .on_input_press(jump::on_press)
                        .on_hover_offset(jump::on_hover)
                        .build(k),
                )
                .children(follow::diff_view(s, &doc.path, k))
        }
        None if s.folder.is_none() => {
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
        None => col().w_full().h_full().center().child(
            text("Select a file to edit it")
                .font(k.ty.ui)
                .color(k.c.text_faint),
        ),
    };
    // What the inline edit hangs from.
    parts.push(el().key("editor/top").w_full().h(0.0));
    parts.push(
        col()
            .key("editor/body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .child(body),
    );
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

/// Height of a tab.
const TAB: f32 = 35.0;

/// The active tab goes on into the editor below it: its background, and a line at the top. Its close
/// button always shows.
fn active_tab(mut tab: El, unsaved: bool, k: &Kit) -> El {
    for part in &mut tab.children {
        // A dot has the place of the button until the pointer comes.
        if part.key_ref() == Some("close") && !unsaved {
            *part = std::mem::replace(part, el()).group_opacity(1.0, 1.0);
        }
    }
    let line = el().key("tab-line").h(1.0).fill(k.c.text_accent);
    tab.child(line.pin(Some(0.0), Some(0.0), Some(0.0), None))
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

fn tabs(s: &Ide, docs: &[Doc], active: Option<&Doc>, width: Option<f32>, k: &Kit) -> El {
    let active = active.map(|d| s.tab_id(&d.path));
    // `TabStrip` lays this over the active tab.
    let mut look = k.clone();
    look.c.pressed = k.c.bg_base;
    let items = docs.iter().map(|d| {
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
            let tab = if preview { slanted(tab, len) } else { tab };
            match front {
                true => active_tab(tab, unsaved, k),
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
    let strip = TabStrip::new("tabs", TabOrientation::Horizontal)
        .tabs(items)
        .active(active.as_deref())
        .viewport_width(width)
        // As wide as the name.
        .overflow(TabOverflow::Scroll { fade_width: 16.0 })
        .tab_max_width(f32::INFINITY)
        .row_height(TAB)
        .tab_radius(0.0)
        .gap(0.0)
        .label("Open files")
        .drag_state(&s.tab_drag, |s: &mut Ide| &mut s.tab_drag)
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
            s.target = s.tab_index(id).map(|i| s.docs[i].path.clone());
            run_command(s, "workbench.action.closeActiveEditor", tx);
        })
        .on_reorder(|s: &mut Ide, r: TabReorder, _| s.move_tab(r.from, r.to))
        .build(&look)
        // Closing a tab with its button leaves the keyboard in the file tree.
        .preserve_focus_on_press(true);
    row().w_full().h(TAB).fill(k.c.bg_deep).child(strip)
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
        .key("editor/breadcrumbs")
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

fn notice_bar(notice: &str, key: &str, dismiss: &'static str, k: &Kit) -> El {
    row()
        .key(key.to_owned())
        .w_full()
        .px(12.0)
        .py(6.0)
        .gap(8.0)
        .center_y()
        .fill(k.c.layer_02)
        .child(
            // It may name each file of a Replace All.
            col()
                .key(format!("{key}-text"))
                .grow(1.0)
                .min_w(0.0)
                .max_h(140.0)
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
