//! OpenIDE: a native IDE with a built-in coding agent.

// Else a release build started from the Explorer opens a console window too.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod agent_panel;
mod app;
mod bulk;
mod chord;
mod commands;
mod doc;
mod editor;
mod editor_page;
mod explorer;
mod ext;
mod file_ops;
mod find;
mod follow;
mod git;
mod groups;
mod icons;
mod inline_edit;
mod keymap;
mod keys;
mod lines;
mod lsp;
mod markdown;
mod menu_bar;
mod output;
mod problems;
mod procs;
mod quick_open;
mod save;
mod scm;
mod scm_view;
mod search;
mod search_view;
mod settings;
mod status;
mod terminal;
mod terminal_view;
#[cfg(test)]
mod testing;
mod text_pos;
mod watch;

use std::path::Path;

use openide_agent::config::config_path;
use rune::{App, AppSpec};

// Nothing calls it yet, which cargo warns about.
#[cfg(feature = "extensions")]
use exthost as _;

fn init() -> app::Ide {
    let mut ide = app::Ide::new(config_path());
    ide.open_start(rune::extra_args().first().map(Path::new));
    ide
}

fn main() {
    rune::fast_exit(openide_agent::tools::start_no_more);
    // The window's and the taskbar's icon; the file's own icon in Explorer needs a resource.
    rune::set_app_icon(&include_bytes!("../assets/icon/icon.png")[..]).ok();
    App::new(AppSpec {
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(app::Ide::set_waker),
        // Runs again after each handler, so effects left by one that had no `Tx` are done here.
        poll: Some(|s: &mut app::Ide, _, tx| {
            let hit = app::poll(s) | follow::poll(s, tx) | app::timers(s, tx);
            s.run_effects(tx);
            hit
        }),
        // Half of a screen of 1920 by 1080 pixels at 150 %, and all of a small laptop's height.
        min_size: Some((640.0, 400.0)),
        ..AppSpec::new("OpenIDE", (1200.0, 760.0), init, app::view)
    })
    .on_key_capture(app::on_key)
    .on_focus(app::on_focus)
    .on_ime(terminal_view::on_ime)
    .on_close_request(app::on_close_request)
    .run();
}
