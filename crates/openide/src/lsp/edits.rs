//! Renaming a symbol and formatting a file. A server says what changes, and it reads the folder's
//! files: what it says is refused whole if any of it lies outside the folder, fits no text exactly
//! or is about texts that have changed since. Only a format may name a place past the end.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use lsp_types::{
    AnnotatedTextEdit, DocumentChangeOperation, DocumentChanges, OneOf, ServerCapabilities,
    TextDocumentEdit, TextEdit, Uri, WorkspaceEdit,
};
use serde_json::{Value, json};

use super::client::Ask;
use super::jump::{on_word, word_at};
use super::typing::is_word;
use super::uri::{path_of, uri_of};
use crate::agent_panel::visible;
use crate::app::{Effect, Ide, Overlay, canonical_file};
use crate::bulk::{FileEdit, RENAME, is_behind_link, stamp_in};
use crate::doc::{Doc, MAX_LEN};
use crate::lines::Part;
use crate::problems::{MAX_URI, below};
use crate::quick_open::Picker;
use crate::save::{folded, same_file};
use crate::text_pos::{Change, Lines, Spot, Unit, apply, apply_exact};

const LIMIT: Duration = Duration::from_secs(30);
/// Of one answer, the sizes in bytes.
const MAX_FILES: usize = 2_000;
const MAX_EDITS: usize = 50_000;
const MAX_NEW: usize = 1024 * 1024;
const MAX_ALL_NEW: usize = 16 * 1024 * 1024;
/// Of what the user types, in bytes.
const MAX_NAME: usize = 200;

const ODD: &str = "The language server's answer could not be read. Nothing was changed.";
const TOO_MUCH: &str = "The language server wants to change too much at once. Nothing was changed.";
const OUTSIDE: &str =
    "The language server wants to change a file outside the open folder. Nothing was changed.";
const OWN: &str =
    "The language server wants to change files of Git or OpenIDE's settings. Nothing was changed.";
const LINK: &str =
    "The language server wants to change a file that is behind a link. Nothing was changed.";
const NO_FIT: &str = "The language server's changes do not fit the text. Nothing was changed.";
const COVERED: &str =
    "The language server's answer came while the text was covered. Nothing was changed.";
const CHANGED: &str = "The files changed while the symbol was being renamed.";
const RETYPED: &str = "The text changed while the new name was typed. Nothing was renamed.";
const NOTHING: &str = "There is nothing to rename here.";
const NO_ANSWER: &str = "The language server gave no answer. Nothing was changed.";
const NO_SERVER: &str = "No language server has this file open.";

/// Each file with the version that the server had of it, if it says so.
type Edits = Vec<(PathBuf, Option<i32>, Vec<Change>)>;

/// `apply` or `apply_exact`.
type Make = fn(&str, &[Change], Unit) -> Result<String, &'static str>;

fn is_rename(ask: &Ask) -> bool {
    matches!(ask, Ask::Rename { .. })
}

fn is_edit(ask: &Ask) -> bool {
    is_rename(ask) || matches!(ask, Ask::Format { .. })
}

/// What was typed, if it can be a name.
pub fn new_name(typed: &str) -> Option<&str> {
    let name = typed.trim();
    let fits = !name.is_empty() && name.len() <= MAX_NAME && !name.contains(['\n', '\r']);
    fits.then_some(name)
}

/// The word that the caret is in or at the end of, and where it starts.
fn name_at_caret(doc: &Doc) -> Option<(usize, &str)> {
    let text = &doc.text.text;
    let word = word_at(text, on_word(text, doc.text.focus))?;
    Some((word.start, &text[word])).filter(|(_, word)| word.starts_with(is_word))
}

fn in_bounds<'a>(edits: impl Iterator<Item = &'a TextEdit>) -> Result<(), String> {
    let mut all = 0;
    for (i, edit) in edits.enumerate() {
        let new = edit.new_text.len();
        all += new;
        if i >= MAX_EDITS || new > MAX_NEW || all > MAX_ALL_NEW {
            return Err(TOO_MUCH.to_owned());
        }
    }
    Ok(())
}

fn change_of(edit: TextEdit) -> Change {
    let spot = |at: lsp_types::Position| Spot {
        line: at.line as usize,
        col: at.character as usize,
    };
    Change {
        start: spot(edit.range.start),
        end: spot(edit.range.end),
        new: edit.new_text,
    }
}

/// The text with the changes of a server.
fn changed(text: &str, changes: &[Change], make: Make) -> Result<String, String> {
    let new = make(text, changes, Unit::Utf16).map_err(|_| NO_FIT)?;
    match new.len() as u64 > MAX_LEN {
        true => Err(TOO_MUCH.to_owned()),
        false => Ok(new),
    }
}

/// What a server wants to change in the files of the folder `root`, by path. Fails for all of it if
/// a part is not allowed. Looks at no disk.
pub fn file_edits(edit: WorkspaceEdit, root: &Path) -> Result<Edits, String> {
    type Named = (Uri, Option<i32>, Vec<TextEdit>);
    let named = |edit: TextDocumentEdit| -> Named {
        let plain = |e: OneOf<TextEdit, AnnotatedTextEdit>| match e {
            OneOf::Left(edit) => edit,
            OneOf::Right(noted) => noted.text_edit,
        };
        let edits = edit.edits.into_iter().map(plain).collect();
        (edit.text_document.uri, edit.text_document.version, edits)
    };
    // A server that sends both forms says the same in them.
    let all: Vec<Named> = match edit.document_changes {
        Some(DocumentChanges::Edits(all)) => all.into_iter().map(named).collect(),
        Some(DocumentChanges::Operations(all)) => {
            let all = all.into_iter().map(|one| match one {
                DocumentChangeOperation::Edit(edit) => Ok(named(edit)),
                DocumentChangeOperation::Op(_) => Err(
                    "The language server wants to make, rename or delete files, which OpenIDE does not do for it. Nothing was changed.",
                ),
            });
            all.collect::<Result<_, _>>()?
        }
        None => {
            let all = edit.changes.into_iter().flatten();
            all.map(|(uri, edits)| (uri, None, edits)).collect()
        }
    };
    if all.len() > MAX_FILES {
        return Err(TOO_MUCH.to_owned());
    }
    in_bounds(all.iter().flat_map(|(.., edits)| edits))?;
    let mut out = Edits::new();
    let mut seen = HashMap::new();
    for (uri, version, edits) in all {
        let uri = Some(uri).filter(|uri| uri.as_str().len() <= MAX_URI);
        let path = uri.and_then(|uri| below(root, &path_of(&uri)?));
        let path = path.ok_or(OUTSIDE)?;
        let mut parts = path.strip_prefix(root).unwrap_or(&path).iter();
        if parts.any(|part| part.eq_ignore_ascii_case(".git")) {
            return Err(OWN.to_owned());
        }
        if edits.is_empty() {
            continue;
        }
        let edits = edits.into_iter().map(change_of);
        let at = *seen.entry(folded(&path)).or_insert(out.len());
        match out.get_mut(at) {
            Some((_, first, _)) if *first != version => return Err(ODD.to_owned()),
            Some((.., changes)) => changes.extend(edits),
            None => out.push((path, version, edits.collect())),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

impl Ide {
    /// The document in front, if its server can do this. Else says why not.
    fn doc_to_edit(&mut self, what: &str, able: fn(&ServerCapabilities) -> bool) -> Option<&Doc> {
        let front = self.active_doc();
        if front.is_some_and(|d| self.following.covers(&d.path)) {
            // As in `Ide::edit_text`.
            self.following.leave();
            return None;
        }
        let path = self.shown_doc()?.path.clone();
        let cannot = match self.server_for(&path) {
            Some(client) if able(&client.caps) => None,
            Some(client) => Some(format!("{} can't {what} this file.", visible(&client.name))),
            None => Some(NO_SERVER.to_owned()),
        };
        if let Some(why) = cannot {
            self.say(why);
            return None;
        }
        self.shown_doc()
    }

    fn doc_to_rename(&mut self) -> Option<&Doc> {
        self.doc_to_edit("rename symbols in", |caps| {
            !matches!(caps.rename_provider, None | Some(OneOf::Left(false)))
        })
    }

    /// Asks for the new name of the symbol at the caret. A rename still on its way does not come.
    pub fn start_rename_symbol(&mut self) {
        self.forget_edits(is_rename);
        let Some(doc) = self.doc_to_rename() else {
            return;
        };
        let Some((at, old)) = name_at_caret(doc) else {
            return self.say(NOTHING.to_owned());
        };
        let (path, old) = (doc.path.clone(), old.to_owned());
        let mut input = rune::TextEdit::new(old.clone());
        input.set_selection(0, input.text.len());
        self.lsp.renaming = Some((path, at, old));
        self.overlay = Overlay::RenameSymbol(Picker {
            input,
            ..Picker::default()
        });
        self.fill_picker();
        self.effects.push(Effect::Focus("quick-open/input"));
    }

    /// Asks the server what changes if the symbol that the box was opened for gets this name.
    pub fn rename_symbol(&mut self, name: &str) {
        let (Some(name), Some((path, at, old))) = (new_name(name), self.lsp.renaming.take()) else {
            return;
        };
        if name == old {
            return;
        }
        let Some(doc) = self.doc_to_rename() else {
            return;
        };
        let same = word_at(&doc.text.text, at) == Some(at..at + old.len())
            && doc.text.text[at..].starts_with(&old);
        if doc.path != path || !same {
            return self.say(RETYPED.to_owned());
        }
        let sent = doc.text.text.clone();
        let at = Lines::new(&sent).spot(at, Unit::Utf16);
        let params = json!({
            "textDocument": {"uri": uri_of(&path)},
            "position": {"line": at.line, "character": at.col},
            "newName": name,
        });
        self.ask_edit("textDocument/rename", params, path, sent, Some(name));
    }

    pub fn format_document(&mut self) {
        let mut clients = self.lsp.clients.iter();
        if clients.any(|c| c.is_waiting(is_rename)) {
            return self.say("A symbol is still being renamed.".to_owned());
        }
        let options = json!({
            "tabSize": self.cfg.editor.tab_size,
            "insertSpaces": self.cfg.editor.insert_spaces,
        });
        let doc = self.doc_to_edit("format", |caps| {
            let able = &caps.document_formatting_provider;
            !matches!(able, None | Some(OneOf::Left(false)))
        });
        let Some(doc) = doc else { return };
        let (path, sent) = (doc.path.clone(), doc.text.text.clone());
        let params = json!({"textDocument": {"uri": uri_of(&path)}, "options": options});
        self.ask_edit("textDocument/formatting", params, path, sent, None);
    }

    fn ask_edit(
        &mut self,
        method: &str,
        params: Value,
        path: PathBuf,
        sent: String,
        rename: Option<&str>,
    ) {
        self.forget_edits(is_edit);
        let now = Instant::now();
        let Some(client) = self.server_to_ask(&path, &sent, now) else {
            return self.say(NO_SERVER.to_owned());
        };
        let ask = if let Some(name) = rename {
            let docs = client.docs.iter();
            let docs = docs.map(|(path, doc)| (path.clone(), doc.version, doc.sent.clone()));
            Ask::Rename {
                path: path.clone(),
                name: name.to_owned(),
                docs: docs.collect(),
                asked: SystemTime::now(),
            }
        } else {
            let path = path.clone();
            Ask::Format { path, sent }
        };
        client.request(method, params, ask, LIMIT, now);
        self.lsp.edits_for = Some(path);
    }

    fn forget_edits(&mut self, which: fn(&Ask) -> bool) {
        for client in &mut self.lsp.clients {
            client.cancel(which);
        }
        if !self.awaits_edits() {
            self.lsp.edits_for = None;
        }
    }

    fn awaits_edits(&self) -> bool {
        self.lsp.clients.iter().any(|c| c.is_waiting(is_edit))
    }

    /// Drops what is awaited for a document that is no longer in front in its group, and says so if no answer
    /// can come any more: the limit has passed, or the server ended.
    pub fn check_edits(&mut self) -> bool {
        let Some(path) = &self.lsp.edits_for else {
            return false;
        };
        if self.in_front(path).is_none() {
            self.forget_edits(is_edit);
            return false;
        }
        if self.awaits_edits() {
            return false;
        }
        self.lsp.edits_for = None;
        self.say(NO_ANSWER.to_owned());
        true
    }

    /// The answer to a rename or format. It is about the document that was asked about, also if the
    /// user has gone to the other group since.
    pub fn take_edits(&mut self, ask: Ask, reply: Result<Value, String>) {
        self.lsp.edits_for = None;
        let (Ask::Rename { path, .. } | Ask::Format { path, .. }) = &ask else {
            return;
        };
        let Some(i) = self.in_front(path) else {
            return;
        };
        let done = match reply {
            Err(why) => Err(format!("The language server refused: {why}")),
            Ok(_) if !self.is_uncovered(&self.docs[i]) => Err(COVERED.to_owned()),
            Ok(reply) => match ask {
                Ask::Rename {
                    path,
                    name,
                    docs,
                    asked,
                } => {
                    self.bulk.new_name = name;
                    self.take_rename(i, &path, &docs, asked, reply)
                }
                Ask::Format { sent, .. } => self.take_format(i, &sent, reply),
                _ => return,
            },
        };
        if let Err(why) = done {
            self.say(why);
        }
    }

    /// `docs` is what the server had of the open documents at `asked`, which the answer is about.
    fn take_rename(
        &mut self,
        i: usize,
        front: &Path,
        docs: &[(PathBuf, i32, String)],
        asked: SystemTime,
        reply: Value,
    ) -> Result<(), String> {
        let Some(root) = self.folder.clone() else {
            return Ok(());
        };
        let edit: Option<WorkspaceEdit> = serde_json::from_value(reply).map_err(|_| ODD)?;
        let all = file_edits(edit.unwrap_or_default(), &root)?;
        if all.is_empty() {
            return Err(NOTHING.to_owned());
        }
        let own = [
            self.cfg_path.clone(),
            self.keys_path(),
            self.extension_settings_path(),
        ];
        let own = own.map(|path| canonical_file(&path).unwrap_or(path));
        let open: HashMap<_, _> = self.docs.iter().map(|d| (folded(&d.path), d)).collect();
        let docs: HashMap<_, _> = docs.iter().map(|d| (folded(&d.0), d)).collect();
        // The server that was asked.
        let asked_of = (self.lsp.clients.iter()).find(|c| c.docs.contains_key(front));
        let mut edits = Vec::new();
        for (path, version, changes) in all {
            if own.iter().any(|own| same_file(own, &path)) {
                return Err(OWN.to_owned());
            }
            let file = folded(&path);
            let (path, stamp, buffer) = match (open.get(&file), docs.get(&file)) {
                (Some(doc), Some((_, had, text)))
                    if doc.text.text == *text && version.is_none_or(|v| v == *had) =>
                {
                    changed(text, &changes, apply_exact)?;
                    let stamp = (doc.disk_mtime, doc.disk_len);
                    (doc.path.clone(), stamp, Some(text.clone()))
                }
                (None, None) => {
                    if is_behind_link(&root, &path) {
                        return Err(LINK.to_owned());
                    }
                    let meta = path.symlink_metadata().map_err(|_| CHANGED)?;
                    if meta.modified().map_err(|_| CHANGED)? > asked {
                        return Err(CHANGED.to_owned());
                    }
                    (path, stamp_in(&meta), None)
                }
                (Some(doc), None) if asked_of.is_none_or(|c| !c.docs.contains_key(&doc.path)) => {
                    let file = visible(&self.tab_id(&doc.path));
                    return Err(format!(
                        "{file} is open but not known to the language server. Nothing was changed."
                    ));
                }
                // Also for a tab closed since: the server had its text, and not that of the file.
                _ => return Err(CHANGED.to_owned()),
            };
            edits.push(FileEdit {
                path,
                stamp,
                buffer,
                changes,
                unit: Unit::Utf16,
                matcher: None,
            });
        }
        match &edits[..] {
            [one] if one.path == front => self.change_doc(i, &one.changes, apply_exact)?,
            _ => {
                self.bulk_edit(RENAME, edits, true);
                // The question gives the keyboard to the group that asked.
                if matches!(self.overlay, Overlay::Confirm(_)) {
                    self.focus_group(self.docs[i].group);
                }
            }
        }
        Ok(())
    }

    fn take_format(&mut self, i: usize, sent: &str, reply: Value) -> Result<(), String> {
        if self.docs[i].text.text != sent {
            return Err("The file changed while it was being formatted.".to_owned());
        }
        let edits: Option<Vec<TextEdit>> = serde_json::from_value(reply).map_err(|_| ODD)?;
        let edits = edits.unwrap_or_default();
        in_bounds(edits.iter())?;
        let changes: Vec<_> = edits.into_iter().map(change_of).collect();
        // Past the end is the end, as the protocol has it. That could make these look right.
        if changes.iter().any(|c| c.end < c.start) {
            return Err(NO_FIT.to_owned());
        }
        self.change_doc(i, &changes, apply)
    }

    /// Changes document `i` as one step. The caret stays on its line and column as far as there are
    /// such.
    fn change_doc(&mut self, i: usize, changes: &[Change], make: Make) -> Result<(), String> {
        let doc = &self.docs[i];
        let new = changed(&doc.text.text, changes, make)?;
        if new == doc.text.text {
            return Ok(());
        }
        self.edit_doc(i, |before| {
            let at = Lines::new(before.text).spot(before.focus, Unit::Utf16);
            let caret = Lines::new(&new).offset(at, Unit::Utf16);
            Some(Part {
                text: new,
                anchor: caret,
                focus: caret,
            })
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{FORMAT, Place, RENAME as RENAME_SYMBOL, applies};
    use crate::lsp::client::State;
    use crate::quick_open::choose;
    use crate::testing::{Fixture, link_dir, poll_until, told};
    use std::fs;
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<String>>>;

    fn edit(line: u32, from: u32, to: u32, new: &str) -> Value {
        json!({"newText": new, "range": {
            "start": {"line": line, "character": from}, "end": {"line": line, "character": to}
        }})
    }

    fn total(line: u32, from: u32, to: u32) -> Value {
        edit(line, from, to, "total")
    }

    /// The first file in front, the others on the disk, and a server with this answer to `method`.
    fn open(files: &[(&str, &str)], method: &str, reply: Value) -> (Fixture, Log) {
        open_with(files, json!({"replies": {method: reply}}))
    }

    fn open_with(files: &[(&str, &str)], mut script: Value) -> (Fixture, Log) {
        let names: Vec<_> = files.iter().map(|f| f.0).collect();
        let mut f = Fixture::new(&names);
        for (name, text) in files {
            fs::write(f.path(name), text).unwrap();
        }
        // So that the clock of the disk is past them.
        std::thread::sleep(Duration::from_millis(50));
        f.open(files[0].0);
        if script["capabilities"].is_null() {
            script["capabilities"] = json!({
                "textDocumentSync": 1, "renameProvider": true, "documentFormattingProvider": {}
            });
        }
        let log = f.ide.attach_fake("rs", script);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].state == State::Ready);
        (f, log)
    }

    const ASK: &str = "textDocument/rename";
    const TIDY: &str = "textDocument/formatting";

    /// F2, the name, Enter.
    fn ask(f: &mut Fixture, name: &str) {
        f.ide.notice = None;
        f.run(RENAME_SYMBOL);
        let Overlay::RenameSymbol(p) = &mut f.ide.overlay else {
            panic!("no box: {:?}", f.ide.notice)
        };
        p.input.insert(name);
        f.ide.fill_picker();
        let Overlay::RenameSymbol(p) = &f.ide.overlay else {
            unreachable!()
        };
        assert_eq!(p.rows[0].label, format!("Rename to {name}"));
        let id = p.rows[0].id.clone();
        choose(&mut f.ide, &id);
    }

    fn wait(f: &mut Fixture) {
        poll_until(&mut f.ide, |s| s.lsp.edits_for.is_none());
    }

    fn rename(f: &mut Fixture) {
        ask(f, "total");
        wait(f);
    }

    /// Presses Rename in the question, and waits for the job.
    fn agree(f: &mut Fixture) {
        f.answer("openide.bulk.confirm");
        poll_until(&mut f.ide, |s| !s.writing());
    }

    fn message(f: &Fixture) -> &str {
        match &f.ide.overlay {
            Overlay::Confirm(c) => &c.message,
            _ => panic!("no question: {:?}", f.ide.notice),
        }
    }

    fn notice(f: &Fixture) -> &str {
        f.ide.notice.as_deref().unwrap_or_default()
    }

    fn text(f: &Fixture, i: usize) -> &str {
        &f.ide.docs[i].text.text
    }

    fn disk(f: &Fixture, name: &str) -> String {
        fs::read_to_string(f.path(name)).unwrap()
    }

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\work" } else { "/work" })
    }

    fn read(edit: Value) -> Result<Edits, String> {
        let base = uri_of(&root()).unwrap().as_str().to_owned();
        let edit = edit.to_string().replace("$ROOT", &base);
        file_edits(serde_json::from_str(&edit).unwrap(), &root())
    }

    fn of(uri: &str, version: Value, edits: Value) -> Value {
        json!({"textDocument": {"uri": uri, "version": version}, "edits": edits})
    }

    #[test]
    fn file_edits_reads_both_forms() {
        let change = |line, start, end| Change {
            start: Spot { line, col: start },
            end: Spot { line, col: end },
            new: "total".into(),
        };
        let (a, b) = (root().join("a.rs"), root().join("b.rs"));
        let got = read(json!({"changes": {
            "$ROOT/b.rs": [total(2, 0, 1)], "$ROOT/a.rs": [total(0, 1, 2), total(1, 3, 4)],
            "$ROOT/c.rs": []
        }}));
        let first = vec![change(0, 1, 2), change(1, 3, 4)];
        let want = vec![
            (a.clone(), None, first.clone()),
            (b.clone(), None, vec![change(2, 0, 1)]),
        ];
        assert_eq!(got, Ok(want));
        // With notes on them, and one file named twice.
        let mut noted = total(1, 3, 4);
        noted["annotationId"] = json!("x");
        let got = read(json!({"documentChanges": [
            of("$ROOT/a.rs", json!(7), json!([total(0, 1, 2)])),
            of("$ROOT/b.rs", Value::Null, json!([total(2, 0, 1)])),
            of("$ROOT/a.rs", json!(7), json!([noted])),
        ]}));
        let want = vec![(a, Some(7), first), (b, None, vec![change(2, 0, 1)])];
        assert_eq!(got, Ok(want));
        assert_eq!(read(json!({})), Ok(Vec::new()));
    }

    #[test]
    fn file_edits_refuses() {
        let good = of("$ROOT/a.rs", Value::Null, json!([total(0, 0, 1)]));
        for op in [
            json!({"kind": "create", "uri": "$ROOT/new.rs"}),
            json!({"kind": "delete", "uri": "$ROOT/a.rs"}),
            json!({"kind": "rename", "oldUri": "$ROOT/a.rs", "newUri": "$ROOT/b.rs"}),
        ] {
            let got = read(json!({"documentChanges": [good, op]}));
            assert!(got.unwrap_err().contains("make, rename or delete"), "{op}");
        }
        for (uri, why) in [
            ("$ROOT/../x.rs", OUTSIDE),
            ("$ROOT/%2E%2E/x.rs", OUTSIDE),
            ("$ROOTx/a.rs", OUTSIDE),
            ("$ROOT", OUTSIDE),
            ("untitled:Untitled-1", OUTSIDE),
            ("https://example.com/a.rs", OUTSIDE),
            ("file://server/share/a.rs", OUTSIDE),
            ("$ROOT/.git/config", OWN),
            ("$ROOT/sub/.GIT/hooks/post-checkout", OWN),
        ] {
            let bad = of(uri, Value::Null, json!([total(0, 0, 1)]));
            let got = read(json!({"documentChanges": [good, bad]}));
            assert_eq!(got, Err(why.to_owned()), "{uri}");
            let got = read(json!({"changes": {"$ROOT/a.rs": [total(0, 0, 1)], uri: []}}));
            assert_eq!(got, Err(why.to_owned()), "{uri}");
        }
        let two = [json!(1), json!(2)].map(|v| of("$ROOT/a.rs", v, json!([total(0, 0, 1)])));
        assert_eq!(read(json!({"documentChanges": two})), Err(ODD.to_owned()));
    }

    #[test]
    fn a_huge_answer_is_refused_whole() {
        let zero = lsp_types::Position::new(0, 0);
        let edit = |new: &str| TextEdit::new(lsp_types::Range::new(zero, zero), new.to_owned());
        let try_it = |files: usize, edits: Vec<TextEdit>| {
            let uri = |i| uri_of(&root().join(format!("{i}.rs"))).unwrap();
            #[allow(clippy::mutable_key_type)] // as `lsp_types` has it
            let changes = (0..files).map(|i| (uri(i), edits.clone())).collect();
            file_edits(WorkspaceEdit::new(changes), &root()).map(|all| all.len())
        };
        let too_much = || Err(TOO_MUCH.to_owned());
        assert_eq!(try_it(1, vec![edit(""); MAX_EDITS]), Ok(1));
        assert_eq!(try_it(1, vec![edit(""); MAX_EDITS + 1]), too_much());
        assert_eq!(try_it(2, vec![edit(""); 50_000]), too_much());
        assert_eq!(try_it(MAX_FILES, vec![edit("")]), Ok(MAX_FILES));
        assert_eq!(try_it(MAX_FILES + 1, vec![edit("")]), too_much());
        let large = "x".repeat(MAX_NEW);
        assert_eq!(try_it(1, vec![edit(&large); 16]), Ok(1));
        assert_eq!(try_it(1, vec![edit(&large); 17]), too_much());
        assert_eq!(try_it(1, vec![edit(&(large + "x"))]), too_much());

        let many = vec![total(0, 0, 1); 100_000];
        let all = json!({"changes": {"$ROOT/a.rs": many, "$ROOT/b.rs": [total(0, 0, 1)]}});
        let (mut f, _) = open(&[("a.rs", "x"), ("b.rs", "x")], ASK, all);
        rename(&mut f);
        assert!(!f.asks());
        assert_eq!((notice(&f), text(&f, 0)), (TOO_MUCH, "x"));
        assert_eq!(disk(&f, "b.rs"), "x");
    }

    #[test]
    fn rename_in_one_file_stays_unsaved_and_undoes_at_once() {
        let before = "/*😀*/ let é = é;";
        let changes = json!({"changes": {"$ROOT/a.rs": [total(0, 11, 12), total(0, 15, 16)]}});
        let (mut f, log) = open(&[("a.rs", before)], ASK, changes);
        // At the end of the word.
        f.ide.docs[0].text.set_caret(before.len() - 1);
        rename(&mut f);
        assert!(!f.asks() && f.ide.notice.is_none(), "{}", notice(&f));
        assert_eq!(text(&f, 0), "/*😀*/ let total = total;");
        assert!(f.ide.docs[0].dirty() && f.ide.docs[0].edited.is_some());
        assert_eq!(disk(&f, "a.rs"), before);
        f.ide.docs[0].text.undo();
        assert_eq!(text(&f, 0), before);
        let sent = told(&mut f.ide, &log);
        let (_, params) = sent.iter().find(|(m, _)| m == ASK).unwrap();
        assert_eq!(params["position"], json!({"line": 0, "character": 15}));
        assert_eq!(params["newName"], "total");
    }

    fn across() -> (Fixture, Log) {
        let files = [("a.rs", "let x = x;\n"), ("b.rs", "one\r\nuse x;\r\n")];
        let changes = json!({"changes": {
            "$ROOT/b.rs": [total(1, 4, 5)], "$ROOT/a.rs": [total(0, 4, 5), total(0, 8, 9)]
        }});
        let (mut f, log) = open(&files, ASK, changes);
        f.ide.docs[0].text.set_caret(4);
        (f, log)
    }

    #[test]
    fn rename_across_files_asks() {
        let (mut f, _) = across();
        f.ide.docs[0].text.set_caret(11);
        f.edit();
        assert_eq!(text(&f, 0), "let x = x;\nnew ");
        f.ide.docs[0].text.set_caret(4);
        rename(&mut f);
        let asked = "Rename 3 places in 2 files to \"total\"?";
        assert!(message(&f).starts_with(asked), "{}", message(&f));
        assert!(message(&f).contains("1 open file has unsaved edits"));
        assert_eq!(text(&f, 0), "let x = x;\nnew ");
        assert_eq!(disk(&f, "b.rs"), "one\r\nuse x;\r\n");
        agree(&mut f);
        assert_eq!(disk(&f, "b.rs"), "one\r\nuse total;\r\n");
        assert_eq!(text(&f, 0), "let total = total;\nnew ");
        assert_eq!(disk(&f, "a.rs"), "let x = x;\n");
        assert_eq!(
            notice(&f),
            "Renamed 3 places in 2 files, 1 of them not saved yet."
        );
    }

    #[test]
    fn a_rename_that_is_not_agreed_to_changes_nothing() {
        let (mut f, _) = across();
        rename(&mut f);
        // Nothing else of ours starts meanwhile.
        f.run(FORMAT);
        assert!(f.asks() && f.ide.lsp.edits_for.is_none());
        f.answer("openide.confirm.cancel");
        assert!(f.ide.bulk.asked.is_none() && !f.ide.writing());
        assert_eq!(text(&f, 0), "let x = x;\n");
        assert_eq!(disk(&f, "b.rs"), "one\r\nuse x;\r\n");
    }

    #[test]
    fn an_old_version_is_refused_whole() {
        let changes = json!({"documentChanges": [
            of("$ROOT/a.rs", json!(3), json!([total(0, 0, 1)])),
            of("$ROOT/b.rs", Value::Null, json!([total(0, 0, 1)])),
        ]});
        let (mut f, _) = open(&[("a.rs", "x"), ("b.rs", "x")], ASK, changes);
        rename(&mut f);
        assert!(!f.asks());
        assert_eq!((notice(&f), text(&f, 0)), (CHANGED, "x"));
        assert_eq!(disk(&f, "b.rs"), "x");
        // The one that the server has by then.
        for new in ["y", "x"] {
            f.ide.docs[0].text.set_selection(0, 1);
            f.ide.docs[0].text.insert(new);
            f.ide.sync_docs(Instant::now(), true);
        }
        rename(&mut f);
        assert!(message(&f).contains("2 places in 2 files"));
    }

    #[test]
    fn a_tab_edited_in_between_refuses_the_rename() {
        let all = json!({"changes": {
            "$ROOT/a.rs": [total(0, 0, 1)], "$ROOT/b.rs": [total(0, 0, 1)],
            "$ROOT/c.rs": [total(0, 0, 1)]
        }});
        let start = || {
            let files = [("a.rs", "x"), ("b.rs", "x"), ("c.rs", "x")];
            let (mut f, _) = open(&files, ASK, all.clone());
            f.open("b.rs");
            f.ide.docs[1].text.insert(" ");
            f.ide.show_tab(0);
            ask(&mut f, "total");
            f
        };
        let refused = |f: &mut Fixture, b: &str, c: &str| {
            wait(f);
            assert!(!f.asks());
            assert_eq!((notice(f), text(f, 0)), (CHANGED, "x"));
            assert_eq!(f.ide.docs.get(1).map_or("", |d| &d.text.text), b);
            assert_eq!((disk(f, "b.rs"), disk(f, "c.rs")), ("x".into(), c.into()));
        };
        let mut f = start();
        f.ide.docs[1].text.insert("y");
        refused(&mut f, " yx", "x");

        let mut f = start();
        std::thread::sleep(Duration::from_millis(50));
        fs::write(f.path("c.rs"), "x y").unwrap();
        refused(&mut f, " x", "x y");
        // The server had the text of this one, and the file has another.
        let mut f = start();
        f.ide.docs.remove(1);
        refused(&mut f, "", "x");
        // And one that has opened since.
        let mut f = start();
        f.open("c.rs");
        f.ide.show_tab(0);
        f.ide.sync_docs(Instant::now(), true);
        refused(&mut f, " x", "x");
        // Unless nothing changed.
        let mut f = start();
        wait(&mut f);
        assert!(message(&f).contains("3 places in 3 files"));
    }

    #[test]
    fn a_rename_answer_changes_the_document_it_was_asked_about() {
        // `a.rs` on the right asks, and the user goes to `b.rs` on the left before the answer.
        let start = |all: Value| {
            let reply = json!({"changes": all});
            let (mut f, _) = open(&[("a.rs", "x"), ("b.rs", "x")], ASK, reply);
            f.open("b.rs");
            f.ide.show_tab(0);
            f.ide.split_editor();
            ask(&mut f, "total");
            f.ide.effects.clear();
            f.ide.focus_group(0);
            f
        };
        let here = || json!({"$ROOT/a.rs": [total(0, 0, 1)]});
        let texts = |f: &Fixture| (text(f, 0).to_owned(), text(f, 1).to_owned());
        let mut f = start(here());
        assert_eq!(f.names(), ["b.rs", "a.rs"]);
        wait(&mut f);
        assert_eq!(texts(&f), ("x".into(), "total".into()));
        assert_eq!((f.ide.groups.focused, f.ide.effects.len()), (0, 0));
        // It has other text by now.
        let mut f = start(here());
        f.ide.docs[1].text.insert("y");
        wait(&mut f);
        assert_eq!(texts(&f), ("x".into(), "yx".into()));
        assert_eq!(notice(&f), CHANGED);
        // Another tab is in front in its group.
        let mut f = start(here());
        f.ide.focus_group(1);
        f.ide.new_untitled();
        f.ide.focus_group(0);
        wait(&mut f);
        assert_eq!(texts(&f), ("x".into(), "x".into()));
        // The question goes back to where the rename came from.
        let mut f = start(json!({
            "$ROOT/a.rs": [total(0, 0, 1)], "$ROOT/b.rs": [total(0, 0, 1)]
        }));
        wait(&mut f);
        assert!(message(&f).contains("2 places in 2 files"));
        assert_eq!(f.ide.editor_key("editor/code"), "editor2/code");
        agree(&mut f);
        assert_eq!(texts(&f), ("total".into(), "total".into()));

        // A format too.
        let (mut f, _) = open(
            &[("a.rs", "x"), ("b.rs", "x")],
            TIDY,
            json!([total(0, 0, 1)]),
        );
        f.open("b.rs");
        f.ide.show_tab(0);
        f.ide.split_editor();
        f.run(FORMAT);
        f.ide.focus_group(0);
        wait(&mut f);
        assert_eq!(texts(&f), ("x".into(), "total".into()));
    }

    /// What changes while the question is open.
    #[test]
    fn a_file_written_during_the_question_stops_all_of_it() {
        let (mut f, _) = across();
        rename(&mut f);
        std::thread::sleep(Duration::from_millis(50));
        fs::write(f.path("b.rs"), "one\r\nuse x; //\r\n").unwrap();
        agree(&mut f);
        assert_eq!(
            notice(&f),
            "Nothing was renamed because of b.rs: it changed."
        );
        assert_eq!(disk(&f, "b.rs"), "one\r\nuse x; //\r\n");
        assert_eq!(disk(&f, "a.rs"), "let x = x;\n");
        // The same for unsaved text.
        let (mut f, _) = across();
        f.ide.docs[0].text.insert("");
        f.ide.docs[0].text.set_caret(11);
        f.ide.docs[0].text.insert("//");
        f.ide.docs[0].text.set_caret(4);
        rename(&mut f);
        f.ide.docs[0].text.insert("y");
        agree(&mut f);
        assert!(notice(&f).contains("because of a.rs"), "{}", notice(&f));
        assert_eq!(disk(&f, "b.rs"), "one\r\nuse x;\r\n");
    }

    #[test]
    fn a_place_past_the_end_of_a_line_changes_nothing_anywhere() {
        // In the open file it is known at once, in the other once the user agreed.
        for (a, b, asks) in [
            (total(0, 0, 2), total(0, 0, 1), false),
            (total(0, 0, 1), total(0, 1, 9), true),
            (total(0, 0, 1), total(2, 0, 0), true),
            (total(0, 0, 1), total(0, 1, 0), true),
        ] {
            // The first, so that it would be written before the bad one is looked at.
            let good = json!([total(0, 0, 1)]);
            let all = json!({"changes": {
                "$ROOT/a.rs": [a], "$ROOT/0.rs": good, "$ROOT/b.rs": [b]
            }});
            let files = [("a.rs", "x"), ("0.rs", "x\r\n"), ("b.rs", "x\r\n")];
            let (mut f, _) = open(&files, ASK, all);
            rename(&mut f);
            assert_eq!(f.asks(), asks);
            match asks {
                true => {
                    agree(&mut f);
                    assert!(notice(&f).contains("because of b.rs"), "{}", notice(&f));
                }
                false => assert_eq!(notice(&f), NO_FIT),
            }
            assert_eq!(text(&f, 0), "x");
            let now = ["a.rs", "0.rs", "b.rs"].map(|name| disk(&f, name));
            assert_eq!(now, ["x", "x\r\n", "x\r\n"]);
        }
    }

    #[test]
    fn an_edit_through_a_link_is_refused() {
        let all = json!({"changes": {
            "$ROOT/a.rs": [total(0, 0, 1)], "$ROOT/link/s.rs": [total(0, 0, 1)]
        }});
        let (mut f, _) = open(&[("a.rs", "x")], ASK, all);
        let out = f.dir.path().join("out");
        fs::create_dir(&out).unwrap();
        fs::write(out.join("s.rs"), "x").unwrap();
        if !link_dir(&out, &f.path("link")) {
            println!("skipped: no link could be made");
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
        rename(&mut f);
        assert!(!f.asks());
        assert_eq!(notice(&f), LINK);
        // The folder becomes a link while the question is open.
        fs::remove_dir(f.path("link")).unwrap();
        fs::create_dir(f.path("link")).unwrap();
        fs::write(f.path("link/s.rs"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        rename(&mut f);
        assert!(f.asks(), "{}", notice(&f));
        fs::remove_dir_all(f.path("link")).unwrap();
        assert!(link_dir(&out, &f.path("link")));
        agree(&mut f);
        assert!(notice(&f).contains("behind a link"), "{}", notice(&f));
        assert_eq!(fs::read(out.join("s.rs")).unwrap(), b"x");
        assert_eq!((text(&f, 0), disk(&f, "a.rs")), ("x", "x".into()));
    }

    #[test]
    fn the_settings_and_git_are_not_changed() {
        for file in ["cfg.rs", ".git/x.rs"] {
            let all = json!({"changes": {
                "$ROOT/a.rs": [total(0, 0, 1)], format!("$ROOT/{file}"): [total(0, 0, 1)]
            }});
            let (mut f, _) = open(&[("a.rs", "x"), (file, "x")], ASK, all);
            f.ide.cfg_path = f.path("cfg.rs");
            rename(&mut f);
            assert!(!f.asks());
            assert_eq!((notice(&f), disk(&f, file)), (OWN, "x".into()));
            assert_eq!(text(&f, 0), "x");
        }
    }

    #[test]
    fn a_rename_without_an_answer_is_said() {
        let script = json!({"ignore": [ASK]});
        let (mut f, _) = open_with(&[("a.rs", "x")], script);
        ask(&mut f, "total");
        // Keys do not cancel it, and a format waits for it.
        f.ide.forget_jump();
        assert!(!f.ide.check_edits() && f.ide.lsp.edits_for.is_some());
        f.run(FORMAT);
        assert_eq!(notice(&f), "A symbol is still being renamed.");
        f.ide.notice = None;
        let late = Instant::now() + LIMIT - Duration::from_secs(1);
        f.ide.lsp.clients[0].pump(late);
        assert!(!f.ide.check_edits());
        f.ide.lsp.clients[0].pump(late + Duration::from_secs(1));
        assert!(f.ide.check_edits());
        assert_eq!(notice(&f), NO_ANSWER);
        assert!(!f.ide.check_edits());
        // The server ends.
        let script = json!({"exit_on": ASK});
        let (mut f, _) = open_with(&[("a.rs", "x")], script);
        rename(&mut f);
        assert!(notice(&f).contains(NO_ANSWER), "{}", notice(&f));
        // It refuses.
        let script = json!({"refuse": [ASK]});
        let (mut f, _) = open_with(&[("a.rs", "x")], script);
        rename(&mut f);
        assert_eq!(notice(&f), "The language server refused: no");
        // It has nothing.
        let (mut f, _) = open(&[("a.rs", "x")], ASK, Value::Null);
        rename(&mut f);
        assert_eq!(notice(&f), NOTHING);
    }

    #[test]
    fn another_tab_or_another_rename_drops_the_rename() {
        let all = json!({"changes": {"$ROOT/a.rs": [total(0, 0, 1)]}});
        let files = [("a.rs", "x"), ("b.rs", "x")];
        let (mut f, log) = open(&files, ASK, all);
        ask(&mut f, "total");
        f.open("b.rs");
        wait(&mut f);
        assert_eq!((text(&f, 0), notice(&f)), ("x", ""));
        f.ide.show_tab(0);
        // Also if the user is back before it comes.
        ask(&mut f, "total");
        f.ide.show_tab(1);
        f.ide.check_edits();
        f.ide.show_tab(0);
        told(&mut f.ide, &log);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
        assert_eq!((text(&f, 0), notice(&f)), ("x", ""));
        ask(&mut f, "total");
        f.run(RENAME_SYMBOL);
        assert!(f.ide.lsp.edits_for.is_none());
        f.ide.close_picker();
        told(&mut f.ide, &log);
        poll_until(&mut f.ide, |s| s.lsp.clients[0].next_limit().is_none());
        assert_eq!(text(&f, 0), "x");
        // It comes while something lies over the text.
        ask(&mut f, "total");
        f.run("workbench.action.showCommands");
        wait(&mut f);
        assert_eq!((text(&f, 0), notice(&f)), ("x", COVERED));
        assert!(matches!(f.ide.overlay, Overlay::Palette(_)));
    }

    #[test]
    fn a_name_has_limits() {
        for bad in ["", "  ", "a\nb", "a\rb", &"é".repeat(101)] {
            assert_eq!(new_name(bad), None);
        }
        let long = "é".repeat(100);
        assert_eq!(new_name(&long), Some(&long[..]));
        assert_eq!(new_name(" a "), Some("a"));
        let (mut f, log) = open(&[("a.rs", "one + two")], ASK, Value::Null);
        told(&mut f.ide, &log);
        f.ide.docs[0].text.set_caret(3);
        f.run(RENAME_SYMBOL);
        let Overlay::RenameSymbol(p) = &mut f.ide.overlay else {
            panic!("no box")
        };
        assert_eq!(p.input.selected(), "one");
        p.input.insert("");
        p.input.set_selection(0, p.input.text.len());
        p.input.insert(" ");
        f.ide.fill_picker();
        assert!(matches!(&f.ide.overlay, Overlay::RenameSymbol(p) if p.rows.is_empty()));
        f.ide.close_picker();
        f.ide.rename_symbol("a\nb");
        f.ide.docs[0].text.set_caret(4);
        f.run(RENAME_SYMBOL);
        assert_eq!(notice(&f), NOTHING);
        let sent = told(&mut f.ide, &log);
        assert!(sent.iter().all(|(m, _)| m != ASK));
    }

    #[test]
    fn a_server_that_cannot_is_not_asked() {
        let caps = json!({"capabilities": {"textDocumentSync": 1, "renameProvider": false}});
        let (mut f, _) = open_with(&[("a.rs", "x")], caps);
        f.run(FORMAT);
        assert_eq!(notice(&f), "rust-analyzer can't format this file.");
        f.run(RENAME_SYMBOL);
        let said = "rust-analyzer can't rename symbols in this file.";
        assert_eq!(notice(&f), said);
        assert!(!f.ide.has_overlay() && f.ide.lsp.edits_for.is_none());
        f.ide.stop_servers(|_| true);
        f.run(FORMAT);
        assert_eq!(notice(&f), NO_SERVER);
    }

    #[test]
    fn f2_means_what_has_the_keyboard() {
        for id in [RENAME_SYMBOL, FORMAT] {
            assert!(applies(id, Place::Editor) && !applies(id, Place::Explorer));
        }
        assert!(applies("renameFile", Place::Explorer) && !applies("renameFile", Place::Editor));
    }

    fn format(f: &mut Fixture) {
        f.ide.notice = None;
        f.run(FORMAT);
    }

    #[test]
    fn format_is_one_undo() {
        let edits = json!([
            edit(0, 0, 2, ""),
            edit(1, 0, 0, "    "),
            edit(1, 3, 3, ";\n")
        ]);
        let (mut f, log) = open(&[("a.rs", "  a\nb c")], TIDY, edits);
        format(&mut f);
        wait(&mut f);
        assert_eq!((text(&f, 0), notice(&f)), ("a\n    b c;\n", ""));
        assert!(f.ide.docs[0].dirty() && f.ide.docs[0].edited.is_some());
        assert_eq!(disk(&f, "a.rs"), "  a\nb c");
        f.ide.docs[0].text.undo();
        assert_eq!(text(&f, 0), "  a\nb c");
        let sent = told(&mut f.ide, &log);
        let (_, params) = sent.iter().find(|(m, _)| m == TIDY).unwrap();
        let want = json!({"tabSize": 4, "insertSpaces": true});
        assert_eq!(params["options"], want);
    }

    #[test]
    fn format_after_typing_is_dropped() {
        let (mut f, _) = open(&[("a.rs", "  a")], TIDY, json!([edit(0, 0, 2, "")]));
        format(&mut f);
        f.ide.docs[0].text.insert("b");
        wait(&mut f);
        assert_eq!(text(&f, 0), "b  a");
        let said = "The file changed while it was being formatted.";
        assert_eq!(notice(&f), said);
    }

    #[test]
    fn format_keeps_the_caret_line() {
        let edits = json!([edit(0, 0, 0, "é é"), edit(1, 0, 4, ""), edit(2, 0, 2, "")]);
        let (mut f, _) = open(&[("a.rs", "\n    one\n  two")], TIDY, edits);
        // Line 2, column 5: past the end once the line is shorter.
        f.ide.docs[0].text.set_caret(14);
        format(&mut f);
        wait(&mut f);
        assert_eq!(text(&f, 0), "é é\none\ntwo");
        assert_eq!(f.ide.docs[0].text.focus, "é é\none\ntwo".len());
        f.ide.docs[0].text.undo();
        f.ide.docs[0].text.set_caret(3);
        format(&mut f);
        wait(&mut f);
        assert_eq!(f.ide.docs[0].text.focus, "é é\non".len());
    }

    #[test]
    fn overlapping_edits_change_nothing() {
        let over = json!([edit(0, 0, 2, "x"), edit(0, 1, 3, "y")]);
        let (mut f, _) = open(&[("a.rs", "abc"), ("b.rs", "abc")], TIDY, over.clone());
        format(&mut f);
        wait(&mut f);
        assert_eq!((text(&f, 0), notice(&f)), ("abc", NO_FIT));
        let all = json!({"changes": {"$ROOT/a.rs": over, "$ROOT/b.rs": [total(0, 0, 1)]}});
        let (mut f, _) = open(&[("a.rs", "abc"), ("b.rs", "abc")], ASK, all);
        rename(&mut f);
        assert!(!f.asks());
        assert_eq!((text(&f, 0), notice(&f)), ("abc", NO_FIT));
        assert_eq!(disk(&f, "b.rs"), "abc");
    }

    #[test]
    fn a_closed_file_with_a_byte_order_mark_stops_the_rename() {
        let marked = "\u{feff}use x;\r\nx\r\n";
        // As a server counts that takes the mark off.
        for (at, done) in [(total(0, 4, 5), false), (total(1, 0, 1), true)] {
            let all = json!({"changes": {"$ROOT/a.rs": [total(0, 0, 1)],
                "$ROOT/0.rs": [total(0, 0, 1)], "$ROOT/b.rs": [at]}});
            let files = [("a.rs", "x"), ("0.rs", "x"), ("b.rs", marked)];
            let (mut f, _) = open(&files, ASK, all);
            rename(&mut f);
            agree(&mut f);
            if done {
                assert_eq!(disk(&f, "b.rs"), "\u{feff}use x;\r\ntotal\r\n");
                continue;
            }
            let now = ["a.rs", "0.rs", "b.rs"].map(|name| disk(&f, name));
            assert_eq!(now, ["x", "x", marked]);
            assert_eq!(text(&f, 0), "x");
            let said = "because of b.rs: it begins with a byte order mark";
            assert!(notice(&f).contains(said), "{}", notice(&f));
        }
    }

    #[test]
    fn the_question_names_the_files_and_the_typed_name() {
        let files = ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"];
        let new = edit(0, 0, 1, "x: total");
        let all: serde_json::Map<_, _> = (files.iter())
            .map(|name| (format!("$ROOT/{name}"), json!([new])))
            .collect();
        let (mut f, _) = open(&files.map(|name| (name, "x")), ASK, json!({"changes": all}));
        rename(&mut f);
        let asked = "Rename 5 places in 5 files to \"total\"? Files: a.rs, b.rs, c.rs and 2 more.";
        assert_eq!(message(&f), asked);
    }

    #[test]
    fn a_format_past_the_end_goes_to_the_end_and_a_rename_does_not() {
        for end in [
            json!({"line": 3, "character": 0}),
            json!({"line": 4_000_000_000u32, "character": 0}),
            json!({"line": 1, "character": 99}),
        ] {
            let start = json!({"line": 0, "character": 0});
            let whole = json!({"newText": "a\nb\n", "range": {"start": start, "end": end}});
            let reply = json!([whole]);
            let (mut f, _) = open(&[("a.rs", " a\n b")], TIDY, reply.clone());
            format(&mut f);
            wait(&mut f);
            assert_eq!((text(&f, 0), notice(&f)), ("a\nb\n", ""), "{end}");
            assert_eq!(disk(&f, "a.rs"), " a\n b");
            f.ide.docs[0].text.undo();
            assert_eq!(text(&f, 0), " a\n b");
            let all = json!({"changes": {"$ROOT/a.rs": reply}});
            let (mut f, _) = open(&[("a.rs", " a\n b")], ASK, all);
            f.ide.docs[0].text.set_caret(1);
            rename(&mut f);
            assert_eq!((text(&f, 0), notice(&f)), (" a\n b", NO_FIT), "{end}");
        }
        // Backwards, although both ends would come to the same place.
        let (from, to) = (
            json!({"line": 0, "character": 9}),
            json!({"line": 0, "character": 8}),
        );
        let back = json!([{"newText": "x", "range": {"start": from, "end": to}}]);
        let (mut f, _) = open(&[("a.rs", "a")], TIDY, back);
        format(&mut f);
        wait(&mut f);
        assert_eq!((text(&f, 0), notice(&f)), ("a", NO_FIT));
    }

    #[test]
    fn the_same_name_is_not_sent() {
        let (mut f, log) = across();
        told(&mut f.ide, &log);
        ask(&mut f, "x");
        assert!(f.ide.lsp.edits_for.is_none() && f.ide.notice.is_none());
        assert!(told(&mut f.ide, &log).iter().all(|(m, _)| m != ASK));
    }

    #[test]
    fn a_text_that_changed_under_the_box_is_not_renamed() {
        for new in ["let y = x;\n", "let xy = x;\n", ""] {
            let (mut f, log) = across();
            told(&mut f.ide, &log);
            f.run(RENAME_SYMBOL);
            f.ide.docs[0].replace_recorded(new.to_owned(), 4);
            choose(&mut f.ide, "total");
            assert!(!f.ide.has_overlay() && f.ide.lsp.edits_for.is_none());
            let said = "The text changed while the new name was typed. Nothing was renamed.";
            assert_eq!(notice(&f), said);
            assert!(told(&mut f.ide, &log).iter().all(|(m, _)| m != ASK));
        }
    }

    #[test]
    fn an_open_file_that_the_server_does_not_know_is_named() {
        let (mut f, _) = across();
        f.open("b.rs");
        f.ide.docs[1].text = rune::TextEdit::new("x".repeat(1024 * 1024 + 1));
        f.ide.show_tab(0);
        rename(&mut f);
        assert!(!f.asks());
        let said = "b.rs is open but not known to the language server. Nothing was changed.";
        assert_eq!(notice(&f), said);
        assert_eq!(text(&f, 0), "let x = x;\n");
    }
}
