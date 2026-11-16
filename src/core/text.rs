//! Display-width helpers shared by the CLI tables and the TUI.
//!
//! Widths are terminal cells. They follow the rules ratatui uses when it
//! writes text into its buffer (grapheme clusters, control characters
//! dropped, `unicode-width` per cluster, the halfwidth katakana sound marks
//! counted as one cell), so a string truncated here never overflows a TUI
//! column, and CJK titles line up in `agent-swarm list`.

use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Grapheme clusters of `s` as drawn by a terminal: clusters containing a
/// control character are dropped.
fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    s.graphemes(true).filter(|g| !g.contains(char::is_control))
}

/// Cells one grapheme cluster occupies.
fn cluster_width(g: &str) -> usize {
    if g.len() == 1 {
        return 1;
    }
    // unicode-width reports U+FF9E/U+FF9F as zero-width (Grapheme_Extend),
    // but terminals draw them as their own halfwidth cell.
    g.width()
        + g.chars()
            .filter(|c| matches!(*c, '\u{FF9E}' | '\u{FF9F}'))
            .count()
}

/// Display width of `s` in terminal cells (control characters count 0).
pub fn width(s: &str) -> usize {
    graphemes(s).map(cluster_width).sum()
}

/// Truncate `s` to at most `max` cells, ending with `…` when cut. A wide
/// character that does not fit is dropped whole.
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
    for g in graphemes(s) {
        let w = cluster_width(g);
        if used + w > budget {
            break;
        }
        out.push_str(g);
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
    let clusters: Vec<&str> = graphemes(s).collect();
    let mut used = 0;
    let mut start = clusters.len();
    for (i, g) in clusters.iter().enumerate().rev() {
        let w = cluster_width(g);
        if used + w > budget {
            break;
        }
        used += w;
        start = i;
    }
    let mut out = String::from("…");
    for g in &clusters[start..] {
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

/// `s` padded with spaces on the right to at least `w` cells (never cut).
pub fn pad_right(s: &str, w: usize) -> String {
    let pad = w.saturating_sub(width(s));
    let mut out = String::with_capacity(s.len() + pad);
    out.push_str(s);
    out.extend(std::iter::repeat_n(' ', pad));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn widths() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("a\u{1b}b"), 2);
        assert_eq!(width(""), 0);
        assert_eq!(width("e\u{301}"), 1);
        assert_eq!(width("ｶﾞ"), 3); // as ratatui draws it (see tui::text)
        assert_eq!(width("👍🏽"), 2);
    }

    #[test]
    fn truncation_and_padding() {
        assert_eq!(truncate("hello", 4), "hel…");
        assert_eq!(truncate("日本語", 4), "日…");
        assert_eq!(truncate("日本語", 5), "日本…");
        assert_eq!(truncate_start("/a/b/c/d", 5), "…/c/d");
        assert_eq!(fit("日本語", 5), "日本…");
        assert_eq!(width(&fit("日本語", 5)), 5);
        assert_eq!(pad_right("日本", 6), "日本  ");
        assert_eq!(pad_right("toolong", 3), "toolong");
    }
}
