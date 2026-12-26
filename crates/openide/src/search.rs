//! Finding text: the expression a query stands for, and the thread that searches the files.

use std::collections::HashMap;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::SystemTime;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexBuilder};

use crate::app::Wake;
use crate::doc::MAX_LEN;
use crate::explorer::{id_of, walker};

/// The most matches one search gives.
pub const MAX_HITS: usize = 10_000;
/// How much of a line with a match is kept to be shown.
const SHOWN: usize = 300;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub text: String,
    pub case: bool,
    pub word: bool,
    pub regex: bool,
}

/// A query made ready. The flag: whether it is a regular expression.
#[derive(Clone)]
pub struct Matcher(Regex, bool);

/// A match: its line from 0, and its bytes within that line.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// A line without "\n" or "\r\n".
fn bare(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// Where line `n` starts for a match: after a byte order mark, which only the first can have.
fn mark(n: usize, line: &str) -> usize {
    if n == 0 && line.starts_with('\u{feff}') {
        '\u{feff}'.len_utf8()
    } else {
        0
    }
}

impl Matcher {
    /// Err: what is wrong with the expression, one line.
    pub fn new(q: &Query) -> Result<Matcher, String> {
        let build = |pattern: &str| {
            let mut re = RegexBuilder::new(pattern);
            re.case_insensitive(!q.case).build().map_err(|e| {
                // A syntax error draws the expression first; what is wrong comes last.
                let all = e.to_string();
                let last = all.lines().last().unwrap_or_default();
                last.trim_start_matches("error: ").to_owned()
            })
        };
        let pattern = if q.regex {
            q.text.clone()
        } else {
            regex::escape(&q.text)
        };
        // Built alone first: inside the group below, `a)(b` would pass.
        let mut re = build(&pattern)?;
        if q.word {
            re = build(&format!(r"\b{{start-half}}(?:{pattern})\b{{end-half}}"))?;
        }
        Ok(Matcher(re, q.regex))
    }

    /// Each match that is not empty, with where its line starts and the line itself.
    fn scan<'a>(&'a self, text: &'a str) -> impl Iterator<Item = (usize, &'a str, Hit)> {
        let mut next = 0;
        text.split_inclusive('\n')
            .enumerate()
            .flat_map(move |(n, whole)| {
                let start = next;
                next += whole.len();
                let line = bare(whole);
                let mark = mark(n, line);
                let found = self.0.find_iter(&line[mark..]).filter(|m| !m.is_empty());
                found.map(move |m| {
                    let hit = Hit {
                        line: n,
                        start: mark + m.start(),
                        end: mark + m.end(),
                    };
                    (start, line, hit)
                })
            })
    }

    #[cfg(test)]
    pub fn hits(&self, text: &str) -> Vec<Hit> {
        self.scan(text).map(|(_, _, hit)| hit).collect()
    }

    /// The hits, each with where it is in `text`.
    pub fn places(&self, text: &str) -> Vec<(Range<usize>, Hit)> {
        let hits = self.scan(text);
        hits.map(|(at, _, h)| (at + h.start..at + h.end, h))
            .collect()
    }

    #[cfg(test)]
    fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        self.places(text).into_iter().map(|(at, _)| at).collect()
    }

    /// What goes in place of `hit`, or `None` if `line` no longer has that match. `line` is the
    /// whole line as it is now, never the shortened one of `FileHits::lines`. In regex mode `$1`,
    /// `${name}` and `$$` are read from `with`; any other `$` stands for itself.
    pub fn replacement(&self, line: &str, hit: &Hit, with: &str) -> Option<String> {
        let line = bare(line);
        // Within the line, and in whole characters: the search below panics past the end.
        line.get(hit.start..hit.end)?;
        let mark = mark(hit.line, line);
        let start = hit.start.checked_sub(mark)?;
        let captures = self.0.captures_at(&line[mark..], start)?;
        if captures.get(0)?.range() != (start..hit.end - mark) {
            return None;
        }
        if !self.1 {
            return Some(with.to_owned());
        }
        let mut out = String::new();
        captures.expand(&template(with), &mut out);
        Some(out)
    }
}

/// `with` as the `regex` crate reads it: it would take `$1c` for a group named `1c`, and `$x` for
/// one named `x`.
fn template(with: &str) -> String {
    let mut out = String::new();
    let mut rest = with;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        if digits > 0 {
            out.push_str(&format!("${{{}}}", &rest[..digits]));
            rest = &rest[digits..];
        } else if rest.starts_with('{') {
            out.push('$');
        } else {
            out.push_str("$$");
            rest = rest.strip_prefix('$').unwrap_or(rest);
        }
    }
    out.push_str(rest);
    out
}

/// A file's time and length, as `Doc` keeps them.
pub type Stamp = (Option<SystemTime>, u64);

pub struct FileHits {
    pub path: PathBuf,
    pub id: String,
    pub stamp: Stamp,
    pub hits: Vec<Hit>,
    /// What is shown, one for each hit: the start of its line.
    pub lines: Vec<String>,
    /// What was searched, if it came from `Job::unsaved`.
    pub text: Option<String>,
}

pub struct Job {
    pub root: PathBuf,
    pub matcher: Matcher,
    /// Comma lists of globs.
    pub include: String,
    pub exclude: String,
    /// Text to search in place of what is on disk.
    pub unsaved: HashMap<PathBuf, String>,
}

pub enum Found {
    File(FileHits),
    /// Not sent once the search has seen its cancel; one set at the very end may come too late.
    /// So whoever cancels drops the receiver, and a channel that closes is the end too.
    Done {
        skipped: usize,
        cut: bool,
    },
}

/// Searches on a thread. The channel closes when it ends.
pub fn start(job: Job, cancel: Arc<AtomicBool>, wake: Wake) -> Receiver<Found> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        search(job, &cancel, &tx, &wake);
        // Closed before the last wake, so that the end is seen.
        drop(tx);
        wake();
    });
    rx
}

/// What is wrong with the globs of a job, if something is. Such a job finds nothing.
pub fn glob_error(include: &str, exclude: &str) -> Option<String> {
    globs(include).err().or(globs(exclude).err())
}

/// The globs of a comma list; a comma inside `{}` does not split. `None` for an empty list. On
/// Windows `\` separates folders, so a literal `[` is written `[[]` there, not `\[`.
fn globs(list: &str) -> Result<Option<Gitignore>, String> {
    // Else `src\*.rs` would ask for a file named `src*.rs`.
    let list = if cfg!(windows) {
        list.replace('\\', "/")
    } else {
        list.to_owned()
    };
    let mut depth = 0usize;
    let items = list.split(|c| {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    });
    let mut set = GitignoreBuilder::new("");
    let mut any = false;
    for glob in items.map(str::trim).filter(|g| !g.is_empty()) {
        any = true;
        let glob = match glob.strip_prefix('.') {
            // From the folder itself, which these rules write as a leading `/`.
            Some(rest) if rest.starts_with('/') => rest.to_owned(),
            // Else it would be a comment.
            _ if glob.starts_with('#') => format!("\\{glob}"),
            _ => glob.to_owned(),
        };
        set.add_line(None, &glob).map_err(|e| e.to_string())?;
    }
    if !any {
        return Ok(None);
    }
    set.build().map(Some).map_err(|e| e.to_string())
}

/// The text of a file, unless it is too large, binary, not UTF-8 or cannot be read.
fn read(path: &Path, len: u64) -> Option<String> {
    if len > MAX_LEN {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    if bytes.iter().take(8 * 1024).any(|b| *b == 0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// The start of a line, in whole characters.
fn shown(line: &str) -> String {
    line[..line.floor_char_boundary(SHOWN)].to_owned()
}

fn search(mut job: Job, cancel: &AtomicBool, tx: &Sender<Found>, wake: &Wake) {
    // `glob_error` says why. Going on without a glob would find what it was to leave out.
    let (Ok(include), Ok(exclude)) = (globs(&job.include), globs(&job.exclude)) else {
        return;
    };
    let matches =
        |set: &Gitignore, path: &Path| set.matched_path_or_any_parents(path, false).is_ignore();
    let mut skipped = 0;
    let mut left = MAX_HITS;
    let mut cut = false;
    let walk = walker(&job.root).sort_by_file_name(|a, b| a.cmp(b)).build();
    for entry in walk {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let Ok(entry) = entry else {
            skipped += 1;
            continue;
        };
        // Links are not followed: replacing through one could write outside the folder.
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(relative) = path.strip_prefix(&job.root) else {
            continue;
        };
        if include.as_ref().is_some_and(|set| !matches(set, relative))
            || exclude.as_ref().is_some_and(|set| matches(set, relative))
        {
            continue;
        }
        // Read before the content: a write in between then shows as changed, not as seen.
        let meta = fs::metadata(path).ok();
        let stamp = meta.map_or((None, 0), |m| (m.modified().ok(), m.len()));
        let unsaved = job.unsaved.remove(path);
        let from_disk;
        let text = match &unsaved {
            Some(text) => text,
            None => match read(path, stamp.1) {
                Some(text) => {
                    from_disk = text;
                    &from_disk
                }
                None => {
                    skipped += 1;
                    continue;
                }
            },
        };
        let mut hits = Vec::new();
        let mut lines = Vec::new();
        // shortcut: a cancel waits for the file to end, and a slow expression on one line of
        // several MB can take long; search such lines in pieces if that shows.
        for (_, line, hit) in job.matcher.scan(text) {
            if hits.len() == left {
                cut = true;
                break;
            }
            hits.push(hit);
            lines.push(shown(line));
        }
        left -= hits.len();
        if !hits.is_empty() {
            let file = FileHits {
                path: path.to_owned(),
                id: id_of(relative),
                stamp,
                hits,
                lines,
                text: unsaved,
            };
            if tx.send(Found::File(file)).is_err() {
                return;
            }
            wake();
        }
        if cut {
            break;
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let _ = tx.send(Found::Done { skipped, cut });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;

    fn query(text: &str) -> Query {
        Query {
            text: text.to_owned(),
            ..Query::default()
        }
    }

    fn matcher(q: Query) -> Matcher {
        Matcher::new(&q).unwrap()
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)] // one match is one range
    fn matcher_cases() {
        let plain = query("ab");
        let case = Query {
            case: true,
            ..query("ab")
        };
        let word = |t| Query {
            word: true,
            ..query(t)
        };
        let regex = |t| Query {
            regex: true,
            ..query(t)
        };
        for (q, text, want) in [
            (plain, "Ab ab", vec![0..2, 3..5]),
            (case, "Ab ab", vec![3..5]),
            (word("ab"), "ab abc -ab", vec![0..2, 8..10]),
            (word("-ab"), "x -ab", vec![2..5]),
            (regex("x*"), "axx", vec![1..3]),
            (query("a.b"), "axb a.b", vec![4..7]),
            (regex("b$"), "ab\r\nb", vec![1..2, 4..5]),
            (query(""), "ab", vec![]),
            (query("É"), "é É", vec![0..2, 3..5]),
            (word("né"), "né nés ané", vec![0..3]),
        ] {
            assert_eq!(matcher(q.clone()).ranges(text), want, "{q:?} in {text:?}");
        }
        for q in [
            regex("("),
            Query {
                word: true,
                ..regex("a)(b")
            },
        ] {
            let err = Matcher::new(&q).err().unwrap();
            assert!(!err.is_empty() && !err.contains('\n'), "{err:?}");
        }
        assert_eq!(
            matcher(query("ab")).hits("x\r\nไab"),
            [Hit {
                line: 1,
                start: 3,
                end: 5
            }]
        );
    }

    #[test]
    fn replacement_cases() {
        let m = matcher(Query {
            regex: true,
            ..query(r"(\w+)=(\d+)")
        });
        let hit = m.hits("n=1")[0].clone();
        for (with, want) in [
            ("$2:$1", "1:n"),
            ("$1c", "nc"),
            ("${1}c", "nc"),
            ("$$1", "$1"),
            ("$x $", "$x $"),
            ("$0;", "n=1;"),
        ] {
            let got = m.replacement("n=1", &hit, with);
            assert_eq!(got.as_deref(), Some(want), "{with}");
        }
        let named = matcher(Query {
            regex: true,
            ..query("(?<k>a)$")
        });
        let hit = named.hits("a\r\n")[0].clone();
        assert_eq!(named.replacement("a\r", &hit, "${k}${k}").unwrap(), "aa");
        let plain = matcher(query("n=1"));
        let hit = plain.hits("n=1")[0].clone();
        assert_eq!(plain.replacement("N=1", &hit, "$1").unwrap(), "$1");
        // Far into a long line.
        let long = format!("{}n=1", "ก".repeat(200));
        let hit = m.hits(&long).pop().unwrap();
        assert!(hit.end > SHOWN);
        assert_eq!(m.replacement(&long, &hit, "$2").unwrap(), "1");
    }

    #[test]
    fn a_hit_the_line_no_longer_has_gets_no_replacement() {
        let at = |start, end| Hit {
            line: 0,
            start,
            end,
        };
        let regex = Query {
            regex: true,
            ..query("[ab]b")
        };
        for q in [query("ab"), regex] {
            let m = matcher(q);
            assert!(m.replacement("xab", &at(1, 3), "z").is_some());
            for (line, hit) in [
                ("b", at(4, 5)),
                ("xa", at(1, 3)),
                ("", at(0, 2)),
                ("xcb", at(1, 3)),
                ("xab", at(0, 2)),
                ("xab", at(1, 2)),
                // Inside a character.
                ("กab", at(1, 3)),
            ] {
                assert_eq!(m.replacement(line, &hit, "z"), None, "{line} {hit:?}");
            }
        }
    }

    #[test]
    fn a_byte_order_mark_is_no_part_of_the_first_line() {
        let m = matcher(Query {
            regex: true,
            ..query("^ab")
        });
        let text = "\u{feff}ab\nab";
        assert_eq!(m.ranges(text), [3..5, 6..8]);
        let hit = &m.hits(text)[0];
        assert_eq!((hit.start, hit.end), (3, 5));
        assert_eq!(m.replacement("\u{feff}ab", hit, "z").unwrap(), "z");
    }

    fn folder(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    fn job(root: &Path, text: &str) -> Job {
        Job {
            root: root.to_owned(),
            matcher: matcher(query(text)),
            include: String::new(),
            exclude: String::new(),
            unsaved: HashMap::new(),
        }
    }

    /// Every message until the thread ends.
    fn run(job: Job) -> (Vec<FileHits>, Option<(usize, bool)>) {
        let rx = start(job, Arc::default(), Arc::new(|| {}));
        let mut files = Vec::new();
        let mut done = None;
        for found in rx {
            match found {
                Found::File(f) => files.push(f),
                Found::Done { skipped, cut } => done = Some((skipped, cut)),
            }
        }
        (files, done)
    }

    #[test]
    fn search_obeys_ignore_rules_and_globs() {
        let dir = folder(&[
            (".gitignore", b"*.log\n"),
            ("a.rs", b"needle\n"),
            ("b.ts", b"needle\n"),
            ("x.log", b"needle\n"),
            ("out/c.rs", b"needle\n"),
            (".git/d.rs", b"needle\n"),
        ]);
        for (include, exclude, want) in [
            ("", "", vec!["a.rs", "b.ts", "out/c.rs"]),
            ("*.{rs,log}", "", vec!["a.rs", "out/c.rs"]),
            ("*.rs, *.ts", "out", vec!["a.rs", "b.ts"]),
            // A glob that cannot be read names no file; it does not widen the search.
            ("a{", "", vec![]),
        ] {
            let mut job = job(dir.path(), "needle");
            job.include = include.to_owned();
            job.exclude = exclude.to_owned();
            let ids: Vec<_> = run(job).0.into_iter().map(|f| f.id).collect();
            assert_eq!(ids, want, "{include:?} {exclude:?}");
        }
    }

    #[test]
    fn search_skips_and_counts() {
        let big = vec![b'x'; MAX_LEN as usize + 1];
        let dir = folder(&[("big", &big), ("zero", b"x\0"), ("latin", &[0xff])]);
        let (files, done) = run(job(dir.path(), "x"));
        assert!(files.is_empty());
        assert_eq!(done, Some((3, false)));
    }

    #[test]
    fn search_is_cut_and_stops() {
        let many = "x\n".repeat(MAX_HITS + 1);
        let dir = folder(&[("a", many.as_bytes()), ("b", b"x")]);
        let (files, done) = run(job(dir.path(), "x"));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].hits.len(), MAX_HITS);
        assert_eq!(files[0].lines.len(), MAX_HITS);
        assert_eq!(done, Some((0, true)));

        // Exactly the limit is not cut.
        let exact = "x\n".repeat(MAX_HITS);
        let dir = folder(&[("a", exact.as_bytes())]);
        assert_eq!(run(job(dir.path(), "x")).1, Some((0, false)));

        let cancel = Arc::new(AtomicBool::new(true));
        let rx = start(job(dir.path(), "x"), cancel, Arc::new(|| {}));
        assert!(rx.iter().next().is_none());
    }

    #[test]
    fn a_cancelled_search_goes_silent() {
        // The wake that comes with the first file cancels: during the walk, and at its end.
        for names in [vec!["a", "b"], vec!["a"]] {
            let files: Vec<_> = names.iter().map(|n| (*n, &b"x"[..])).collect();
            let dir = folder(&files);
            let cancel = Arc::new(AtomicBool::new(false));
            let set = cancel.clone();
            let wake: Wake = Arc::new(move || set.store(true, Ordering::Relaxed));
            let found: Vec<_> = start(job(dir.path(), "x"), cancel, wake).iter().collect();
            assert!(matches!(&found[..], [Found::File(f)] if f.id == "a"));
        }
    }

    #[test]
    fn bad_globs_are_said_and_search_nothing() {
        assert_eq!(glob_error("*.{rs,toml}, src", ""), None);
        for (include, exclude) in [("a{", ""), ("", "a{, secrets"), ("", "[z-a]")] {
            let err = glob_error(include, exclude).unwrap();
            assert!(!err.is_empty() && !err.contains('\n'), "{err:?}");
        }
        // It must not search what the user meant to leave out.
        let dir = folder(&[("secrets/a", b"x")]);
        let mut job = job(dir.path(), "x");
        job.exclude = "a{, secrets".to_owned();
        assert!(run(job).0.is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn a_glob_takes_both_separators() {
        let dir = folder(&[("src/a.rs", b"x"), ("b.rs", b"x")]);
        let mut job = job(dir.path(), "x");
        job.include = r"src\*.rs".to_owned();
        let ids: Vec<_> = run(job).0.into_iter().map(|f| f.id).collect();
        assert_eq!(ids, ["src/a.rs"]);
    }

    #[test]
    fn globs_that_git_would_read_another_way() {
        let files = ["#a.rs", "a[1].rs", "sub/a[1].rs"];
        let dir = folder(&files.map(|f| (f, &b"x"[..])));
        for (include, want) in [
            // Git takes the first for a comment, and finds nothing for the second.
            ("#a.rs", vec!["#a.rs"]),
            ("./a[[]1].rs", vec!["a[1].rs"]),
            ("a[[]1].rs", vec!["a[1].rs", "sub/a[1].rs"]),
            #[cfg(windows)]
            (r".\sub", vec!["sub/a[1].rs"]),
        ] {
            let mut job = job(dir.path(), "x");
            job.include = include.to_owned();
            let ids: Vec<_> = run(job).0.into_iter().map(|f| f.id).collect();
            assert_eq!(ids, want, "{include}");
        }
    }

    #[test]
    fn unsaved_text_is_searched_instead() {
        let long = format!("{}needle", "ก".repeat(200));
        let dir = folder(&[("a", b"needle\n"), ("b", long.as_bytes())]);
        let mut job = job(dir.path(), "needle");
        let given = "one\r\ntwo needle\r\n".to_owned();
        job.unsaved.insert(dir.path().join("a"), given.clone());
        let (files, _) = run(job);
        assert_eq!(
            files[0].hits,
            [Hit {
                line: 1,
                start: 4,
                end: 10
            }]
        );
        assert_eq!(files[0].lines, ["two needle"]);
        assert_eq!(files[0].text.as_ref(), Some(&given));
        assert_eq!(files[0].path, dir.path().join("a"));
        assert_eq!(files[1].text, None);
        assert_eq!(files[1].stamp.1, long.len() as u64);
        // Cut to whole characters.
        assert_eq!(files[1].lines, ["ก".repeat(100)]);
    }
}
