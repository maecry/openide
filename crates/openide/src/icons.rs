//! The icons of files and folders: those of Material Icon Theme, or Rune's plain ones.

use std::cell::Cell;

use rune::Icon;
use rune_kit::syntax::lang_for_path;
use rune_kit::{file_icon, glyphs};

#[rustfmt::skip]
mod table;

use table::{EXTENSIONS, FOLDERS, ICONS, LANGUAGES, NAMES};

/// A key in lower case, sorted by its bytes, and the places in `ICONS` for the dark and the light theme.
type Entry = (&'static str, u16, u16);

macro_rules! icon {
    ($name:literal) => {
        Icon::svg(
            $name,
            include_str!(concat!("../../assets/material-icons/", $name, ".svg")),
        )
    };
}
use icon;

thread_local! {
    /// Whether the theme is dark, or `None` for the plain icons. Here because the rows of a `Tree`
    /// are made without the state.
    static LOOK: Cell<Option<bool>> = const { Cell::new(Some(true)) };
}

/// Called by the view before anything asks for an icon.
pub fn set_look(look: Option<bool>) {
    LOOK.set(look);
}

fn find(table: &[Entry], key: &str, dark: bool) -> Option<usize> {
    let lower = || key.bytes().map(|b| b.to_ascii_lowercase());
    let at = table.binary_search_by(|e| e.0.bytes().cmp(lower())).ok()?;
    Some(usize::from(if dark { table[at].1 } else { table[at].2 }))
}

/// By the whole name, then the longest ending that is known, then the language.
pub fn for_file(name: &str) -> &'static Icon {
    let Some(dark) = LOOK.get() else {
        return file_icon(name);
    };
    let mut endings = name.match_indices('.').map(|(dot, _)| &name[dot + 1..]);
    // Rune takes a bare `c` or `go` for the ending.
    let language = || lang_for_path(name).filter(|_| name.contains('.'));
    let at = find(&NAMES, name, dark)
        .or_else(|| endings.find_map(|e| find(&EXTENSIONS, e, dark)))
        .or_else(|| find(&LANGUAGES, language()?, dark));
    &ICONS[at.unwrap_or(0)]
}

pub fn for_folder(name: &str, open: bool) -> &'static Icon {
    match LOOK.get() {
        Some(dark) => &ICONS[find(&FOLDERS, name, dark).unwrap_or(1) + usize::from(open)],
        None if open => &glyphs::FOLDER_OPEN,
        None => &glyphs::FOLDER,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::app::canonical_file;
    use crate::testing::{Fixture, window};

    #[test]
    fn names_beat_extensions() {
        assert_eq!(for_file("data.json").name, "json");
        assert_eq!(for_file("package.json").name, "nodejs");
        assert_eq!(for_file(".gitignore").name, "git");
        assert_eq!(for_file("Dockerfile").name, "docker");
    }

    #[test]
    fn the_longest_extension_wins() {
        assert_eq!(for_file("index.ts").name, "typescript");
        assert_eq!(for_file("a.d.ts").name, "typescript-def");
        assert_eq!(for_file("a.b.d.ts").name, "typescript-def");
        assert_eq!(for_file("a.b.rs").name, "rust");
        // None knows this one, but its language has an icon.
        assert_eq!(for_file("a.hrl").name, "erlang");
    }

    #[test]
    fn folders_have_open_variants() {
        for (name, icon) in [
            ("src", "folder-src"),
            ("node_modules", "folder-node"),
            (".github", "folder-github"),
            ("no such name", "folder"),
        ] {
            assert_eq!(for_folder(name, false).name, icon);
            assert_eq!(for_folder(name, true).name, format!("{icon}-open"));
        }
        for (name, dark, light) in &FOLDERS {
            for at in [*dark, *light].map(usize::from) {
                let (closed, open) = (ICONS[at].name, ICONS[at + 1].name);
                let (start, end) = open.rsplit_once("-open").unwrap();
                assert_eq!(format!("{start}{end}"), closed, "{name}");
            }
        }
    }

    #[test]
    fn unknown_files_get_the_default() {
        for name in ["x.unknown", "unknown", "go", "", ".", "a.", "../..", "é.ü"] {
            assert_eq!(for_file(name).name, "file", "{name}");
        }
        for name in ["", "...", "a\0.rs\0", "\0", "/src", "src\\src", "ไทย😀"] {
            assert_eq!(for_file(name).name, "file", "{name:?}");
            assert_eq!(for_folder(name, false).name, "folder", "{name:?}");
        }
        for name in ["a", ".", "é"].map(|part| part.repeat(64 << 10)) {
            assert_eq!(for_file(&name).name, "file");
            assert_eq!(for_folder(&name, true).name, "folder-open");
        }
    }

    #[test]
    fn every_icon_in_the_table_exists() {
        // Rune draws one that does not say a colour in this way in the colour of the text.
        for icon in &ICONS {
            let colour = ["fill=\"#", "stroke=\"#", "stop-color=\"#"];
            assert!(colour.iter().any(|c| icon.body.contains(c)), "{icon:?}");
            let size = rune::SvgRasterOptions::new(32);
            let (_, _, pixels) = rune::svg_rgba_with_options(icon.body.as_bytes(), &size).unwrap();
            assert!(pixels.chunks(4).any(|p| p[3] > 0), "{} is empty", icon.name);
            // As Rune itself reads them.
            assert!(icon.view_box().is_some(), "{}", icon.name);
        }
        for table in [&NAMES[..], &EXTENSIONS, &LANGUAGES, &FOLDERS] {
            assert!(table.is_sorted_by(|a, b| a.0.as_bytes() < b.0.as_bytes()));
            for (name, dark, light) in table {
                assert_eq!(*name, name.to_ascii_lowercase());
                assert!(usize::from(*dark.max(light)) < ICONS.len(), "{name}");
            }
        }
        // And nothing else is there.
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/material-icons");
        let files = fs::read_dir(dir).unwrap().map(|f| f.unwrap().path());
        let svgs = files.filter(|f| f.extension().is_some_and(|e| e == "svg"));
        assert_eq!(svgs.count(), ICONS.len());
    }

    #[test]
    fn lookups_ignore_case() {
        assert_eq!(for_file("PACKAGE.Json").name, "nodejs");
        assert_eq!(for_file("MAIN.RS").name, "rust");
        assert_eq!(for_folder("SRC", false).name, "folder-src");
    }

    #[test]
    fn the_setting_turns_them_off() {
        let mut f = Fixture::new(&["src/main.rs"]);
        f.ide.cfg.dark = Some(false);
        let path = f.ide.cfg_path.clone();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut rt = window(f.ide);
        assert_eq!(for_file("a.toml").name, "toml_light");
        for (json, on) in [
            (r#"{"workbench.iconTheme": null}"#, false),
            (r#"{"workbench.iconTheme": "material-icon-theme"}"#, true),
            (r#"{"workbench.iconTheme": null, "dark": true}"#, false),
            (r#"{"workbench.iconTheme": "another"}"#, true),
            (r#"{"workbench.iconTheme": 3}"#, true),
            ("{}", true),
        ] {
            fs::write(&path, json).unwrap();
            // By its real path, as each document has it.
            let real = canonical_file(&path).unwrap();
            rt.update(|s, _| s.saved(&real));
            rt.frame(0.1);
            assert_eq!(rt.state.cfg_error, None);
            assert_eq!(for_file("main.rs").name == "rust", on, "{json}");
            assert_eq!(for_folder("src", true).name == "folder-src-open", on);
            // Whatever it says is still there after the app has written the file.
            rt.state.save_cfg();
            let said: serde_json::Value = serde_json::from_str(json).unwrap();
            let kept = fs::read_to_string(&path).unwrap();
            let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
            if let Some(said) = said.get("workbench.iconTheme") {
                assert_eq!(&kept["workbench.iconTheme"], said);
            }
        }
        assert!(std::ptr::eq(for_file("x"), &ICONS[0]));
        set_look(None);
        assert!(std::ptr::eq(for_file("main.rs"), file_icon("main.rs")));
        assert!(std::ptr::eq(for_folder("src", false), &glyphs::FOLDER));
    }
}
