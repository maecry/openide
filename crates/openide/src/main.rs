//! OpenIDE: a native IDE with a built-in coding agent.

mod app;
mod commands;
mod doc;
mod editor;
mod explorer;

use std::path::Path;

use openide_agent::config::config_path;
use rune::{App, AppSpec};

fn init() -> app::Ide {
    let mut ide = app::Ide::new(config_path());
    ide.open_start(rune::extra_args().first().map(Path::new));
    ide
}

fn main() {
    App::new(AppSpec {
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        ..AppSpec::new("OpenIDE", (1200.0, 760.0), init, app::view)
    })
    .on_key_capture(app::on_key)
    .on_close_request(app::on_close_request)
    .run();
}
