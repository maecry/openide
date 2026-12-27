//! What Markdown from a model or a server has to pass before Rune draws it.

/// Of lists and quotes in each other.
pub const MAX_DEPTH: usize = 40;

/// Whether lists and quotes may lie so deep in each other that Rune has no stack left to draw them,
/// which ends the app. May be wrong about code that is indented by 80 columns.
/// It looks at each line for itself, so of a text that grows only what is new needs a look, from the
/// start of its line.
pub fn is_deep(markdown: &str) -> bool {
    // Rune also ends a line at a `\r` alone.
    markdown.split(['\n', '\r']).any(|line| {
        let mark = |c: char| c.is_whitespace() || c.is_ascii_digit() || ">-*+.)".contains(c);
        let start = &line[..line.len() - line.trim_start_matches(mark).len()];
        let quotes = start.matches('>').count();
        // A tab goes to the next of the columns 4, 8, 12 and so on.
        let columns = start.chars().count() + 3 * start.matches('\t').count();
        // Each level of a list takes two columns or more: its mark and a space, or as many spaces.
        quotes + (columns - quotes) / 2 > MAX_DEPTH
    })
}
