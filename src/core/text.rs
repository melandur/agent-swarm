//! Display-width helpers shared by the CLI tables and the TUI.
//!
//! Widths are terminal cells: grapheme clusters, clusters with a control
//! character dropped (as terminals and ratatui do), `unicode-width` per
//! cluster.
//!
//! Two flavours ([`Cells`]) differ in one detail. The free functions
//! measure the way a terminal draws text: the CLI prints straight to one,
//! so CJK titles line up in `agent-swarm list`. ratatui (0.30) lays text
//! out in its buffer with one extra cell for each halfwidth katakana sound
//! mark (U+FF9E/U+FF9F), which `unicode-width` 0.2 already counts; the TUI
//! must measure like its buffer, or a truncated title would overflow its
//! column there, so it uses [`Cells::Ratatui`] (see `tui::text`).

use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// How cells are counted: like a terminal, or like ratatui's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cells {
    /// What a terminal emulator draws (the CLI).
    Terminal,
    /// What ratatui writes into its buffer (the TUI).
    Ratatui,
}

/// Grapheme clusters of `s` as drawn by a terminal: clusters containing a
/// control character are dropped.
fn graphemes(s: &str) -> impl Iterator<Item = &str> {
    s.graphemes(true).filter(|g| !g.contains(char::is_control))
}

/// `s` without its control characters.
fn without_controls(s: &str) -> Cow<'_, str> {
    if s.contains(char::is_control) {
        Cow::Owned(s.chars().filter(|c| !c.is_control()).collect())
    } else {
        Cow::Borrowed(s)
    }
}

impl Cells {
    /// Cells one grapheme cluster occupies.
    fn cluster(self, g: &str) -> usize {
        if g.len() == 1 {
            return 1;
        }
        match self {
            Cells::Terminal => g.width(),
            // ratatui-core's `cell_width` adds one per halfwidth sound mark.
            Cells::Ratatui => {
                g.width()
                    + g.chars()
                        .filter(|c| matches!(*c, '\u{FF9E}' | '\u{FF9F}'))
                        .count()
            }
        }
    }

    /// Display width of `s` in cells (control characters count 0).
    pub fn width(self, s: &str) -> usize {
        graphemes(s).map(|g| self.cluster(g)).sum()
    }

    /// Truncate `s` to at most `max` cells, ending with `…` when cut. A
    /// wide character that does not fit is dropped whole, and so are
    /// control characters (removed before the text is split into
    /// clusters, so what is kept is exactly what gets drawn: dropping a
    /// control can join its neighbours into one, wider cluster).
    pub fn truncate(self, s: &str, max: usize) -> Cow<'_, str> {
        if self.width(s) <= max {
            return Cow::Borrowed(s);
        }
        if max == 0 {
            return Cow::Borrowed("");
        }
        let visible = without_controls(s);
        let mut kept: Vec<&str> = Vec::new();
        let mut used = 0;
        for g in visible.graphemes(true) {
            let w = self.cluster(g);
            if used + w > max - 1 {
                break;
            }
            kept.push(g);
            used += w;
        }
        // The cut clusters plus `…` re-segment as they were; the loop only
        // guards that promise.
        loop {
            let mut out = kept.concat();
            out.push('…');
            if kept.is_empty() || self.width(&out) <= max {
                return Cow::Owned(out);
            }
            kept.pop();
        }
    }

    /// Truncate keeping the *end* of `s` (for paths): `…/tail`. Control
    /// characters are dropped as in [`Cells::truncate`].
    pub fn truncate_start(self, s: &str, max: usize) -> Cow<'_, str> {
        if self.width(s) <= max {
            return Cow::Borrowed(s);
        }
        if max == 0 {
            return Cow::Borrowed("");
        }
        let visible = without_controls(s);
        let clusters: Vec<&str> = visible.graphemes(true).collect();
        let mut used = 0;
        let mut start = clusters.len();
        for (i, g) in clusters.iter().enumerate().rev() {
            let w = self.cluster(g);
            if used + w > max - 1 {
                break;
            }
            used += w;
            start = i;
        }
        loop {
            let mut out = String::from("…");
            out.extend(clusters[start..].iter().copied());
            if start == clusters.len() || self.width(&out) <= max {
                return Cow::Owned(out);
            }
            start += 1;
        }
    }

    /// `s` truncated to `w` cells and padded with spaces to exactly `w`.
    pub fn fit(self, s: &str, w: usize) -> String {
        let t = self.truncate(s, w);
        let pad = w.saturating_sub(self.width(&t));
        let mut out = t.into_owned();
        out.extend(std::iter::repeat_n(' ', pad));
        out
    }

    /// `s` padded with spaces on the right to at least `w` cells (never
    /// cut).
    pub fn pad_right(self, s: &str, w: usize) -> String {
        let pad = w.saturating_sub(self.width(s));
        let mut out = String::with_capacity(s.len() + pad);
        out.push_str(s);
        out.extend(std::iter::repeat_n(' ', pad));
        out
    }
}

/// Display width of `s` in terminal cells (control characters count 0).
pub fn width(s: &str) -> usize {
    Cells::Terminal.width(s)
}

/// [`Cells::truncate`] in terminal cells.
pub fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    Cells::Terminal.truncate(s, max)
}

/// [`Cells::truncate_start`] in terminal cells.
pub fn truncate_start(s: &str, max: usize) -> Cow<'_, str> {
    Cells::Terminal.truncate_start(s, max)
}

/// [`Cells::fit`] in terminal cells.
pub fn fit(s: &str, w: usize) -> String {
    Cells::Terminal.fit(s, w)
}

/// [`Cells::pad_right`] in terminal cells.
pub fn pad_right(s: &str, w: usize) -> String {
    Cells::Terminal.pad_right(s, w)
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
        assert_eq!(width("👍🏽"), 2);
        // a terminal draws ｶ and ﾞ in a cell each; ratatui's buffer
        // gives the mark one more (see tui::text)
        assert_eq!(width("ｶﾞ"), 2);
        assert_eq!(Cells::Ratatui.width("ｶﾞ"), 3);
        assert_eq!(Cells::Ratatui.width("日本"), 4);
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
        assert_eq!(fit("ｶﾞｷﾞ", 4), "ｶﾞｷﾞ");
        assert_eq!(Cells::Ratatui.fit("ｶﾞｷﾞ", 4), "ｶﾞ…");
    }

    /// Dropping a control can join its neighbours into one wider cluster
    /// ("❤" ESC VS16 is drawn as "❤" once truncated: "❤️", two cells).
    #[test]
    fn truncation_never_rejoins_clusters_past_the_limit() {
        for cells in [Cells::Terminal, Cells::Ratatui] {
            let s = "\u{2764}\u{1b}\u{fe0f}xxxxx";
            for max in 0..8 {
                let t = cells.truncate(s, max);
                assert!(cells.width(&t) <= max, "{max}: {t:?}");
                assert_eq!(cells.width(&cells.fit(s, max)), max);
            }
            let s = "xxxxx\u{2764}\u{1b}\u{fe0f}";
            for max in 0..8 {
                let t = cells.truncate_start(s, max);
                assert!(cells.width(&t) <= max, "{max}: {t:?}");
            }
            assert_eq!(cells.truncate("a\u{7}b\u{1b}cdef", 4), "abc…");
        }
    }
}
