//! Display-width helpers.
//!
//! Widths are terminal cells computed with the same unicode-width rules
//! ratatui uses when it writes to the buffer (via [`CellWidth`] and
//! [`Span::styled_graphemes`], which also drop control characters), so a
//! string truncated here never overflows its column.

use std::borrow::Cow;

use ratatui::buffer::CellWidth;
use ratatui::style::Style;
use ratatui::text::Span;

/// Display width of `s` in terminal cells (control characters count 0).
pub fn width(s: &str) -> usize {
    let span = Span::raw(s);
    span.styled_graphemes(Style::default())
        .map(|g| usize::from(g.symbol.cell_width()))
        .sum()
}

/// Truncate `s` to at most `max` cells, ending with `…` when cut.
pub fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    if width(s) <= max {
        return Cow::Borrowed(s);
    }
    if max == 0 {
        return Cow::Borrowed("");
    }
    let budget = max - 1;
    let mut out = String::new();
    let mut used = 0;
    let span = Span::raw(s);
    for g in span.styled_graphemes(Style::default()) {
        let w = usize::from(g.symbol.cell_width());
        if used + w > budget {
            break;
        }
        out.push_str(g.symbol);
        used += w;
    }
    out.push('…');
    Cow::Owned(out)
}

/// Truncate keeping the *end* of `s` (for paths): `…/tail`.
pub fn truncate_start(s: &str, max: usize) -> Cow<'_, str> {
    if width(s) <= max {
        return Cow::Borrowed(s);
    }
    if max == 0 {
        return Cow::Borrowed("");
    }
    let budget = max - 1;
    let span = Span::raw(s);
    let graphemes: Vec<&str> = span
        .styled_graphemes(Style::default())
        .map(|g| g.symbol)
        .collect();
    let mut used = 0;
    let mut start = graphemes.len();
    for (i, g) in graphemes.iter().enumerate().rev() {
        let w = usize::from(g.cell_width());
        if used + w > budget {
            break;
        }
        used += w;
        start = i;
    }
    let mut out = String::from("…");
    for g in &graphemes[start..] {
        out.push_str(g);
    }
    Cow::Owned(out)
}

/// `s` truncated to `w` cells and padded with spaces to exactly `w` cells.
pub fn fit(s: &str, w: usize) -> String {
    let t = truncate(s, w);
    let pad = w.saturating_sub(width(&t));
    let mut out = t.into_owned();
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

/// Replace a leading `$HOME` with `~`.
pub fn tilde(path: &str, home: Option<&std::path::Path>) -> String {
    if let Some(h) = home {
        let h = h.to_string_lossy();
        if !h.is_empty() {
            if let Some(rest) = path.strip_prefix(&*h) {
                if rest.is_empty() || rest.starts_with('/') {
                    return format!("~{rest}");
                }
            }
        }
    }
    path.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn widths() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("a\u{1b}b"), 2);
        assert_eq!(width(""), 0);
        assert_eq!(width("e\u{301}"), 1); // combining accent
    }

    #[test]
    fn truncation_by_cells() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("hello", 4), "hel…");
        assert_eq!(truncate("hello", 1), "…");
        assert_eq!(truncate("hello", 0), "");
        // a wide char that does not fit is dropped whole
        assert_eq!(truncate("日本語", 4), "日…");
        assert!(width(&truncate("日本語", 4)) <= 4);
        assert_eq!(truncate("日本語", 5), "日本…");
        assert_eq!(truncate_start("/a/b/c/d", 5), "…/c/d");
        assert_eq!(truncate_start("abc", 3), "abc");
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(width(&fit("日本語", 5)), 5);
    }

    #[test]
    fn tilde_paths() {
        let h = Path::new("/home/u");
        assert_eq!(tilde("/home/u/x", Some(h)), "~/x");
        assert_eq!(tilde("/home/u", Some(h)), "~");
        assert_eq!(tilde("/home/user2", Some(h)), "/home/user2");
        assert_eq!(tilde("/tmp", None), "/tmp");
    }
}
