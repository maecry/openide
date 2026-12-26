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
                let found = self.0.find_iter(line).filter(|m| !m.is_empty());
                found.map(move |m| {
                    let hit = Hit {
                        line: n,
                        start: m.start(),
                        end: m.end(),
                    };
                    (start, line, hit)
                })
            })
    }

    pub fn hits(&self, text: &str) -> Vec<Hit> {
        self.scan(text).map(|(_, _, hit)| hit).collect()
    }

    /// The hits as offsets in `text`.
    pub fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        let ranges = self.scan(text);
        ranges.map(|(at, _, h)| at + h.start..at + h.end).collect()
    }

    /// What goes in place of `hit`. In regex mode `$1`, `${name}` and `$$` are read from `with`;
    /// any other `$` stands for itself. A hit that `line` does not have is left as it is.
    pub fn replacement(&self, line: &str, hit: &Hit, with: &str) -> String {
        if !self.1 {
            return with.to_owned();
        }
        let line = bare(line);
        let found = self.0.captures_at(line, hit.start);
        let found = found.filter(|c| c.get(0).is_some_and(|m| m.range() == (hit.start..hit.end)));
        let Some(captures) = found else {
            return line.get(hit.start..hit.end).unwrap_or_default().to_owned();
        };
        let mut out = String::new();
        captures.expand(&template(with), &mut out);
        out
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
    /// Not sent when the search was cancelled.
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

/// The globs of a comma list; a comma inside `{}` does not split. `None` for an empty list. A glob
/// that cannot be read matches nothing.
fn globs(list: &str) -> Option<Gitignore> {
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
        let _ = set.add_line(None, glob);
    }
    any.then(|| set.build().unwrap_or_else(|_| Gitignore::empty()))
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
    let include = globs(&job.include);
    let exclude = globs(&job.exclude);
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
            assert_eq!(m.replacement("n=1", &hit, with), want, "{with}");
        }
        let named = matcher(Query {
            regex: true,
            ..query("(?<k>a)$")
        });
        let hit = named.hits("a\r\n")[0].clone();
        assert_eq!(named.replacement("a\r", &hit, "${k}${k}"), "aa");
        // A hit the line no longer has is left as it is.
        assert_eq!(named.replacement("b", &hit, "z"), "b");
        let plain = matcher(query("n=1"));
        let hit = plain.hits("n=1")[0].clone();
        assert_eq!(plain.replacement("n=1", &hit, "$1"), "$1");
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
