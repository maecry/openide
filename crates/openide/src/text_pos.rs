//! Positions in a text as bytes, lines and UTF-16 units, and changes given as such positions.

/// What a column counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Bytes,
    Utf16,
}

impl Unit {
    fn len(self, c: char) -> usize {
        match self {
            Unit::Bytes => c.len_utf8(),
            Unit::Utf16 => c.len_utf16(),
        }
    }
}

/// A place as line and column, both from 0; the column counts in a `Unit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Spot {
    pub line: usize,
    pub col: usize,
}

/// `new` in place of what lies from `start` to `end`.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub start: Spot,
    pub end: Spot,
    pub new: String,
}

/// A text and where its lines start.
pub struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    pub fn new(text: &'a str) -> Lines<'a> {
        let after = text.match_indices('\n').map(|(i, _)| i + 1);
        let starts = std::iter::once(0).chain(after).collect();
        Lines { text, starts }
    }

    /// A line without its ending.
    fn line(&self, line: usize) -> &'a str {
        let end = self.starts.get(line + 1).copied();
        let s = &self.text[self.starts[line]..end.unwrap_or(self.text.len())];
        match s.strip_suffix('\n') {
            Some(s) => s.strip_suffix('\r').unwrap_or(s),
            None => s,
        }
    }

    /// Past the line's end: its end. Past the last line: the text's end. Inside a character: its
    /// start.
    pub fn offset(&self, at: Spot, unit: Unit) -> usize {
        let Some(&start) = self.starts.get(at.line) else {
            return self.text.len();
        };
        let line = self.line(at.line);
        if unit == Unit::Bytes {
            // At once: a long line may have thousands of changes.
            return start + line.floor_char_boundary(at.col);
        }
        let mut col = 0;
        for (i, c) in line.char_indices() {
            col += unit.len(c);
            if col > at.col {
                return start + i;
            }
        }
        start + line.len()
    }

    /// `offset` of each of these. However long the lines are, it goes through the text only once.
    pub fn offsets(&self, spots: &[Spot], unit: Unit) -> Vec<usize> {
        self.find(spots, unit).0
    }

    /// The same for places from outside. `None` if one is not in the text exactly, where `offset`
    /// goes to the nearest.
    pub fn exact(&self, spots: &[Spot], unit: Unit) -> Option<Vec<usize>> {
        let (bytes, exact) = self.find(spots, unit);
        exact.then_some(bytes)
    }

    /// The offsets, and whether all the places are there.
    fn find(&self, spots: &[Spot], unit: Unit) -> (Vec<usize>, bool) {
        let mut order: Vec<_> = (0..spots.len()).collect();
        order.sort_by_key(|&i| spots[i]);
        let mut out = vec![self.text.len(); spots.len()];
        // Where the one before was: its place, and the byte of that.
        let (mut before, mut byte) = (Spot { line: 0, col: 0 }, 0);
        let mut exact = true;
        for i in order {
            let at = spots[i];
            let Some(&start) = self.starts.get(at.line) else {
                exact = false;
                break;
            };
            if at.line != before.line {
                (before, byte) = (
                    Spot {
                        line: at.line,
                        col: 0,
                    },
                    start,
                );
            }
            for c in self.text[byte..start + self.line(at.line).len()].chars() {
                if before.col + unit.len(c) > at.col {
                    break;
                }
                before.col += unit.len(c);
                byte += c.len_utf8();
            }
            exact &= before == at;
            out[i] = byte;
        }
        (out, exact)
    }

    /// The reverse of `offset`, with the same rounding.
    pub fn spot(&self, offset: usize, unit: Unit) -> Spot {
        let offset = self.text.floor_char_boundary(offset);
        let line = self.starts.partition_point(|&s| s <= offset) - 1;
        let s = self.line(line);
        let before = &s[..s.len().min(offset - self.starts[line])];
        let col = before.chars().map(|c| unit.len(c)).sum();
        Spot { line, col }
    }
}

/// Makes all the changes, each placed in `text` as it is now. New lines get the ending of the
/// first line.
pub fn apply(text: &str, changes: &[Change], unit: Unit) -> Result<String, &'static str> {
    const OVERLAP: &str = "the changes overlap";
    let lines = Lines::new(text);
    let first = text.find('\n');
    let crlf = first.is_some_and(|i| text[..i].ends_with('\r'));
    let eol = if crlf { "\r\n" } else { "\n" };
    let spots: Vec<_> = changes.iter().flat_map(|c| [c.start, c.end]).collect();
    let bytes = lines.offsets(&spots, unit);
    let mut found: Vec<_> = changes
        .iter()
        .zip(bytes.as_chunks::<2>().0)
        .map(|(c, &[start, end])| (start, end, &c.new))
        .collect();
    // Stable: insertions at one place keep their order, and come before a replacement there.
    found.sort_by_key(|&(start, end, _)| (start, end));
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (start, end, new) in found {
        if start < done || end < start {
            return Err(OVERLAP);
        }
        out.push_str(&text[done..start]);
        out.push_str(&new.replace("\r\n", "\n").replace('\n', eol));
        done = end;
    }
    out.push_str(&text[done..]);
    Ok(out)
}

/// `apply` for changes from outside: fails if a place is not in the text exactly.
pub fn apply_exact(text: &str, changes: &[Change], unit: Unit) -> Result<String, &'static str> {
    let spots: Vec<_> = changes.iter().flat_map(|c| [c.start, c.end]).collect();
    let there = Lines::new(text).exact(&spots, unit);
    there.ok_or("a place is not in the text")?;
    apply(text, changes, unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(line: usize, col: usize) -> Spot {
        Spot { line, col }
    }

    fn change(start: Spot, end: Spot, new: &str) -> Change {
        let new = new.to_owned();
        Change { start, end, new }
    }

    #[test]
    fn utf16_columns() {
        let text = "a😀b\r\nไทย\n";
        let lines = Lines::new(text);
        assert_eq!(lines.offset(at(0, 3), Unit::Utf16), 5);
        assert_eq!(lines.offset(at(0, 2), Unit::Utf16), 1);
        assert_eq!(lines.offset(at(0, 99), Unit::Utf16), 6);
        assert_eq!(lines.offset(at(1, 1), Unit::Utf16), 11);
        assert_eq!(lines.offset(at(9, 0), Unit::Utf16), text.len());
        let mut spots = vec![at(9, 0), at(usize::MAX, usize::MAX)];
        spots.extend(
            (0..3)
                .rev()
                .flat_map(|line| [0, 3, 1, 2, 2, 4, 99].map(|col| at(line, col))),
        );
        for unit in [Unit::Utf16, Unit::Bytes] {
            let each: Vec<_> = spots.iter().map(|&s| lines.offset(s, unit)).collect();
            assert_eq!(lines.offsets(&spots, unit), each);
            for &s in &spots {
                let byte = lines.offset(s, unit);
                let there = (lines.spot(byte, unit) == s).then(|| vec![byte]);
                assert_eq!(lines.exact(&[s], unit), there, "{s:?}");
            }
            assert_eq!(lines.exact(&spots, unit), None);
            assert_eq!(lines.exact(&[at(1, 0), at(0, 0)], unit), Some(vec![8, 0]));
        }
        assert_eq!(lines.spot(5, Unit::Utf16), at(0, 3));
        assert_eq!(lines.spot(5, Unit::Bytes), at(0, 5));
        // Between "\r" and "\n", inside a character, past the end.
        assert_eq!(lines.spot(7, Unit::Bytes), at(0, 6));
        assert_eq!(lines.spot(3, Unit::Utf16), at(0, 1));
        assert_eq!(lines.spot(999, Unit::Utf16), at(2, 0));
    }

    #[test]
    fn an_empty_text_has_one_empty_line() {
        let lines = Lines::new("");
        assert_eq!(lines.offset(at(0, 3), Unit::Bytes), 0);
        assert_eq!(lines.offset(at(2, 0), Unit::Bytes), 0);
        assert_eq!(lines.spot(5, Unit::Utf16), at(0, 0));
    }

    #[test]
    fn apply_keeps_each_lines_ending() {
        let b = change(at(1, 0), at(1, 1), "x\ny");
        assert_eq!(
            apply("a\r\nb\nc\r\n", &[b], Unit::Bytes).unwrap(),
            "a\r\nx\r\ny\nc\r\n"
        );

        let p = at(0, 1);
        let two = [change(p, p, "1"), change(p, p, "2")];
        assert_eq!(apply("ab", &two, Unit::Bytes).unwrap(), "a12b");
        // An insertion goes before a replacement at its place, however they are listed.
        let mixed = [change(p, at(0, 2), "B"), change(p, p, "+")];
        assert_eq!(apply("ab", &mixed, Unit::Bytes).unwrap(), "a+B");

        let over = [
            change(at(0, 0), at(0, 2), ""),
            change(at(0, 1), at(0, 3), ""),
        ];
        assert_eq!(apply("abc", &over, Unit::Bytes), Err("the changes overlap"));
        let backwards = [change(at(0, 2), at(0, 0), "")];
        assert!(apply("abc", &backwards, Unit::Bytes).is_err());
    }
}
