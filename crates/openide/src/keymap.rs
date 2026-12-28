//! `keybindings.json`: the user's own keys. It comes from disk and may hold anything.

use serde_json::Value;

use crate::agent_panel::visible;
use crate::chord::Keys;
use crate::commands::{Commands, clash};

/// Entries looked at. Each key press goes through all that count.
const MAX_KEYS: usize = 1000;

pub struct Loaded {
    /// Keys as `chord::Keys` reads them, and the command.
    pub keys: Vec<(String, &'static str)>,
    /// One sentence for each entry that does not count, or for the file.
    pub problems: Vec<String>,
}

/// Reads `[{"key": "ctrl+shift+f", "command": "id"}]`. An entry that is not understood is left out,
/// a file that is no such list binds nothing.
pub fn read(json: &str, commands: &Commands) -> Loaded {
    let (mut keys, mut problems) = (Vec::new(), Vec::new());
    // Some editors on Windows put a byte order mark in front.
    let json = json.strip_prefix('\u{feff}').unwrap_or(json);
    let list = without_comments(json).map_err(|at| {
        let line = json[..at].matches('\n').count() + 1;
        format!("Line {line}: the comment that begins here has no end")
    });
    let list = list.and_then(|json| {
        serde_json::from_slice::<Vec<Value>>(&json).map_err(|e| {
            let (line, column) = (e.line(), e.column());
            format!("Line {line}, column {column}: this is not a list of key bindings in JSON")
        })
    });
    let entries = list.unwrap_or_else(|why| {
        problems.push(format!("{why}. The default keys count."));
        Vec::new()
    });
    if entries.len() > MAX_KEYS {
        problems.push(format!(
            "Only the first {MAX_KEYS} of {} entries count.",
            entries.len()
        ));
    }
    let mut chords: Vec<(Keys, &str)> = Vec::new();
    for (i, entry) in entries.iter().take(MAX_KEYS).enumerate() {
        match binding(entry, commands, &chords) {
            Ok((key, chord, id)) => {
                chords.push((chord, id));
                keys.push((key.to_owned(), id));
            }
            Err(why) => problems.push(format!("Entry {}: {why}.", i + 1)),
        }
    }
    Loaded { keys, problems }
}

/// The text with blanks for comments and for a comma after the last item, which VS Code allows in its
/// own file. All else stays in its line and column.
/// The place of a comment that does not end, if there is one.
fn without_comments(json: &str) -> Result<Vec<u8>, usize> {
    let mut out = json.as_bytes().to_vec();
    // The last comma, while nothing has come after it.
    let (mut i, mut comma) = (0, None);
    while i < out.len() {
        let comment = match &json.as_bytes()[i..] {
            [b'/', b'/', ..] => json[i..].find('\n').unwrap_or(json.len() - i),
            [b'/', b'*', ..] => json[i + 2..].find("*/").ok_or(i)? + 4,
            _ => 0,
        };
        if comment > 0 {
            let blank = out[i..i + comment].iter_mut().filter(|b| **b != b'\n');
            blank.for_each(|b| *b = b' ');
            i += comment;
            continue;
        }
        match out[i] {
            b',' => comma = Some(i),
            b if b.is_ascii_whitespace() => {}
            b => {
                if let (b']' | b'}', Some(at)) = (b, comma) {
                    out[at] = b' ';
                }
                comma = None;
                if b == b'"' {
                    i += 1;
                    while i < out.len() && out[i] != b'"' {
                        i += if out[i] == b'\\' { 2 } else { 1 };
                    }
                }
            }
        }
        i += 1;
    }
    Ok(out)
}

fn binding<'a>(
    entry: &'a Value,
    commands: &Commands,
    before: &[(Keys, &str)],
) -> Result<(&'a str, Keys, &'static str), String> {
    let text = |field| entry.get(field).and_then(Value::as_str);
    let (Some(key), Some(command)) = (text("key"), text("command")) else {
        return Err("it needs a \"key\" and a \"command\", both text".into());
    };
    // VS Code's condition. Without it the key would work in more places than was asked for.
    // And `args`, without which the command would do something else.
    for field in ["when", "args"] {
        if entry.get(field).is_some() {
            return Err(format!("\"{field}\" is not supported"));
        }
    }
    let keys = Keys::parse(key).ok_or_else(|| {
        let key = shown(key);
        format!("{key} is neither a key with its modifiers nor two of them with a space between")
    })?;
    if keys.ends_in_escape() {
        return Err(format!(
            "{}: Escape ends the wait for a second key",
            shown(key)
        ));
    }
    if !keys.first.is_free() {
        return Err(format!(
            "{} needs Ctrl or Alt, or it could not be typed any more",
            shown(key)
        ));
    }
    let Some(id) = commands.bindable(command) else {
        let known = commands.all().iter().any(|c| c.id == command);
        return Err(match known {
            true => format!("{} cannot have a key", shown(command)),
            false => format!("there is no command {}", shown(command)),
        });
    };
    if (before.iter()).any(|(k, other)| k.overlaps(&keys) && clash(id, other)) {
        return Err(format!(
            "{} is bound already by an entry before it, or one of them is the other's first key",
            shown(key)
        ));
    }
    Ok((key, keys, id))
}

/// A text from the file, in quotes, for a message.
fn shown(text: &str) -> String {
    let start: String = text.chars().take(60).collect();
    let cut = if start.len() < text.len() { "..." } else { "" };
    format!("\"{}{cut}\"", visible(&start.replace(['\n', '\t'], " ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Commands, PLACES, Press};
    use rune::{Key, KeyEvent, Mods, Tx};

    const SAVE: &str = "workbench.action.files.save";

    fn entry(key: &str, command: &str) -> String {
        serde_json::json!([{ "key": key, "command": command }]).to_string()
    }

    fn load(json: &str) -> Loaded {
        read(json, &Commands::default_set())
    }

    #[test]
    fn user_keys_cases() {
        for (key, command, good) in [
            ("ctrl+shift+f", SAVE, true),
            ("Ctrl + Shift + F", SAVE, true),
            ("mod+alt+x", SAVE, true),
            ("alt+x", SAVE, true),
            ("f9", SAVE, true),
            ("shift+f24", SAVE, true),
            ("ctrl+y", "openide.agent.allow", false),
            ("ctrl+y", "openide.agent.allowSession", false),
            ("ctrl+y", "openide.agent.deny", false),
            ("ctrl+y", "openide.quit.discard", false),
            ("ctrl+y", "openide.bulk.confirm", false),
            ("ctrl+y", "no.such", false),
            ("ctrl+y", "", false),
            ("ctrl+y", "-workbench.action.files.save", false),
            ("a", SAVE, false),
            ("shift+a", SAVE, false),
            ("super+a", SAVE, false),
            ("enter", SAVE, false),
            ("escape", SAVE, false),
            ("shift+tab", SAVE, false),
            ("delete", SAVE, false),
            ("", SAVE, false),
            ("ctrl", SAVE, false),
            ("ctrl+", SAVE, false),
            ("f25", SAVE, false),
            ("ctrl+nokey", SAVE, false),
            ("ctrl+k ctrl+o", SAVE, true),
            ("Ctrl + K s", SAVE, true),
            // More spaces are one.
            ("ctrl+k   ctrl+o", SAVE, true),
            ("f9 f9", SAVE, true),
            ("ctrl+numpad0", SAVE, true),
            ("k ctrl+o", SAVE, false),
            ("ctrl+k ctrl+", SAVE, false),
            ("ctrl+k escape", SAVE, false),
            ("ctrl+k ctrl+o ctrl+p", SAVE, false),
            ("numpad0", SAVE, false),
            ("ctrl+k, ctrl+o", SAVE, false),
        ] {
            let got = load(&entry(key, command));
            if good {
                assert_eq!(got.keys, [(key.to_owned(), command)], "{key}");
                assert!(got.problems.is_empty(), "{:?}", got.problems);
            } else {
                assert!(got.keys.is_empty(), "{key} {command}");
                assert_eq!(got.problems.len(), 1, "{key} {command}");
            }
        }
        assert!(load("[]").problems.is_empty());
        assert!(load("\u{feff}[]").problems.is_empty());
    }

    #[test]
    fn a_bad_entry_does_not_spoil_the_others() {
        let json = r#"[1, null, "f9", [], {}, {"key": 5, "command": "x"}, {"key": "f9"},
            {"key": "f8", "command": "workbench.action.files.save", "when": "never"},
            {"key": "f8", "command": "workbench.action.files.save", "args": {}},
            {"key": "f7", "command": "workbench.action.files.save"}]"#;
        let got = load(json);
        assert_eq!(got.keys, [("f7".to_owned(), SAVE)]);
        assert_eq!(got.problems.len(), 9);
        assert!(got.problems[8].contains("Entry 9"), "{:?}", got.problems);
    }

    #[test]
    fn the_first_of_two_on_one_key_counts() {
        let json = r#"[{"key": "ctrl+y", "command": "workbench.action.files.save"},
            {"key": "mod+Y", "command": "workbench.action.closeWindow"},
            {"key": "ctrl+y", "command": "workbench.action.files.save"},
            {"key": "f6", "command": "renameFile"},
            {"key": "f6", "command": "deleteFile"}]"#;
        let got = load(json);
        let want = [("ctrl+y".to_owned(), SAVE), ("f6".to_owned(), "renameFile")];
        assert_eq!(got.keys, want);
        assert_eq!(got.problems.len(), 3);
    }

    #[test]
    fn what_is_no_list_names_the_line_and_binds_nothing() {
        for json in [
            "",
            "{}",
            "null",
            "[1,,]",
            "[] /* x",
            "/",
            "[\"a",
            r#"["\"#,
            &"[".repeat(9999),
        ] {
            let got = load(json);
            assert!(got.keys.is_empty());
            assert_eq!(got.problems.len(), 1);
            assert!(got.problems[0].starts_with("Line "), "{:?}", got.problems);
        }
        assert!(load("[ // \u{e9}\n{\"key\": }]").problems[0].starts_with("Line 2,"));
    }

    #[test]
    fn comments_and_a_last_comma_are_allowed() {
        let json = r#"// Place your key bindings in this file, "é"
            [ /* one, ] */ {"key": "ctrl+/", /*"*/ "command": "workbench.action.files.save", }, // [
              {"key": "f9", "command": "a//b /* c */ \" // ,]"}
              , /**/ ] // end"#;
        let got = load(json);
        assert_eq!(got.keys, [("ctrl+/".to_owned(), SAVE)]);
        assert_eq!(got.problems.len(), 1);
        let said = &got.problems[0];
        assert!(said.contains(r#"a//b /* c */ " // ,]"#), "{said}");
    }

    #[test]
    fn a_comment_without_an_end_is_named() {
        let got = load(&format!("[\n1, {}", "/*".repeat(200_000)));
        assert!(
            got.problems[0].starts_with("Line 2: the comment"),
            "{:?}",
            got.problems
        );
        assert_eq!((got.keys.len(), got.problems.len()), (0, 1));
    }

    #[test]
    fn a_huge_list_is_cut() {
        let one = |i: usize| {
            let c = char::from_u32(0x4e00 + i as u32).unwrap();
            serde_json::json!({ "key": format!("ctrl+{c}"), "command": SAVE })
        };
        let json = serde_json::Value::from_iter((0..10_000).map(one)).to_string();
        let got = load(&json);
        assert_eq!((got.keys.len(), got.problems.len()), (MAX_KEYS, 1));
        let json = serde_json::Value::from_iter(vec![5; 10_000]).to_string();
        assert_eq!(load(&json).problems.len(), MAX_KEYS + 1);
    }

    #[test]
    fn what_the_file_says_is_shown_as_it_is_and_cut() {
        let got = load(&entry("ctrl+y", &format!("a\n\u{202e}{}", "x".repeat(500))));
        let said = &got.problems[0];
        assert!(
            said.len() < 200 && !said.contains(['\n', '\u{202e}']),
            "{said}"
        );
    }

    /// The file, the list in memory, and the key itself: each alone keeps an approval from a key.
    #[test]
    fn approvals_can_never_be_bound() {
        let defaults = Commands::default_set();
        let untitled = (defaults.all().iter()).filter(|c| c.title.is_empty());
        let ids: Vec<_> = untitled.map(|c| c.id).collect();
        for id in [
            "openide.agent.allow",
            "openide.agent.allowSession",
            "openide.lsp.allow",
            "openide.lsp.deny",
            "openide.extensions.allow",
            "openide.extensions.deny",
        ] {
            assert!(ids.contains(&id));
        }
        let f9 = KeyEvent {
            key: Key::Function(9),
            mods: Mods::NONE,
        };
        for id in ids {
            assert_eq!(defaults.bindable(id), None, "{id}");
            assert!(load(&entry("f9", id)).keys.is_empty(), "{id}");
            let mut commands = Commands::default_set();
            commands.set_user_keys(vec![("f9".into(), id)]);
            assert!(!commands.has_user_keys(), "{id}");
            commands.force_user_key("f9", id);
            for place in PLACES {
                assert_eq!(commands.for_event(&f9, &Tx::default(), place), None, "{id}");
            }
            assert!(commands.keys_for(id).is_none_or(|k| k != "f9"), "{id}");

            // Nor in two steps: the first starts nothing, and the second runs nothing.
            assert!(load(&entry("f9 f9", id)).keys.is_empty(), "{id}");
            let mut commands = Commands::default_set();
            commands.set_user_keys(vec![("f9 f9".into(), id)]);
            assert!(!commands.has_user_keys(), "{id}");
            commands.force_user_key("f9 f9", id);
            let first = Keys::parse("f9").unwrap().first;
            for place in PLACES {
                for before in [None, Some(&first)] {
                    let got = commands.press(before, &f9, &Tx::default(), place);
                    assert!(matches!(got, Press::Nothing), "{id}");
                }
            }
        }
    }
}
