//! The centre of the window: tabs, the notice bar, and the editor of the active document.

use std::time::Instant;

use rune::{El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use rune_kit::shell::{TabItem, TabItemStatus, TabOrientation, TabReorder, TabStrip};
use rune_kit::{Button, CodeEditor, IconButton, IconButtonVariant, IndentStyle, Kit, file_icon};
use rune_theme_opencode::icons;

use crate::app::{Effect, Ide, run_command};
use crate::{find, follow, scm_view, search_view};

/// The face of code at this size, in points.
pub fn font(size: f32, k: &Kit) -> TextStyle {
    TextStyle {
        size,
        line_height: (size * 1.5).round(),
        ..k.ty.mono
    }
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
        parts.push(tabs(s, strip_width, k));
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
            let (bars, first) = follow::editor_marks(s, doc, k);
            marks.extend(first);
            if s.reveal {
                marks.push(search_view::reveal_mark(&doc.text));
            }
            // Keyed by file, so that one file's scroll position is not used for another.
            col()
                .key(format!("editor/doc/{}", s.tab_id(&doc.path)))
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
                        .gutter_line_fills(bars)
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
                        })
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

fn tabs(s: &Ide, width: Option<f32>, k: &Kit) -> El {
    let active = s.active_doc().map(|d| s.tab_id(&d.path));
    let items = s.docs.iter().map(|d| {
        let id = s.tab_id(&d.path);
        let name = d
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let tab = TabItem::new(id.clone(), name.clone())
            .icon(file_icon(&name))
            .help(if d.untitled { name } else { id });
        if d.dirty() {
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
        .label("Open files")
        .drag_state(&s.tab_drag, |s: &mut Ide| &mut s.tab_drag)
        .on_select(|s: &mut Ide, id, tx| {
            if let Some(i) = s.tab_index(id) {
                s.show_tab(i);
                s.following.keep(&s.docs[i].path);
                s.effects.push(Effect::Focus("editor/code"));
                s.run_effects(tx);
            }
        })
        .on_close(|s: &mut Ide, id, tx| {
            s.target = s.tab_index(id).map(|i| s.docs[i].path.clone());
            run_command(s, "workbench.action.closeActiveEditor", tx);
        })
        .on_reorder(|s: &mut Ide, r: TabReorder, _| s.move_tab(r.from, r.to))
        .build(k)
        // Closing a tab with its button leaves the keyboard in the file tree.
        .preserve_focus_on_press(true);
    row()
        .w_full()
        .h(40.0)
        .px(6.0)
        .center_y()
        .fill(k.c.bg_deep)
        .child(strip)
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
