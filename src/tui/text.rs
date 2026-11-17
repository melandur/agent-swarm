//! Display-width helpers for the TUI: [`crate::core::text`] measured the
//! way ratatui lays text out in its buffer ([`Cells::Ratatui`]), and the
//! `~` path helper from [`crate::core::util`].
//!
//! ratatui gives a halfwidth katakana sound mark (U+FF9E/U+FF9F) a cell
//! more than a terminal draws. Measuring like the buffer keeps every
//! column within its area there; on screen the crossterm backend moves the
//! cursor before the cell after any wide cluster, so the extra cell does
//! not shift the rest of the row.

use std::borrow::Cow;

use crate::core::text::Cells;
pub use crate::core::util::tilde;

/// Display width of `s` in buffer cells (control characters count 0).
pub fn width(s: &str) -> usize {
    Cells::Ratatui.width(s)
}

/// [`Cells::truncate`] in buffer cells.
pub fn truncate(s: &str, max: usize) -> Cow<'_, str> {
    Cells::Ratatui.truncate(s, max)
}

/// [`Cells::truncate_start`] in buffer cells.
pub fn truncate_start(s: &str, max: usize) -> Cow<'_, str> {
    Cells::Ratatui.truncate_start(s, max)
}

/// [`Cells::fit`] in buffer cells.
pub fn fit(s: &str, w: usize) -> String {
    Cells::Ratatui.fit(s, w)
}

/// [`width`] with a fast path for printable ASCII (one cell per byte):
/// the view measures every span it draws, and most are ASCII.
pub fn cells(s: &str) -> usize {
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        s.len()
    } else {
        width(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::CellWidth;
    use ratatui::style::Style;
    use ratatui::text::Span;
    use std::path::Path;

    #[test]
    fn widths() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("a\u{1b}b"), 2);
        assert_eq!(width(""), 0);
        assert_eq!(width("e\u{301}"), 1); // combining accent
        assert_eq!(width("ｶﾞ"), 3); // as ratatui lays it out
    }

    #[test]
    fn cells_is_width() {
        for s in [
            "",
            "plain ascii ~!@#",
            "tab\tand\u{1b}[31mescape",
            "\r\n",
            "日本語",
            "● running · 2m",
            "e\u{301}",
            "\u{7f}del",
        ] {
            assert_eq!(cells(s), width(s), "{s:?}");
        }
    }

    /// The TUI's widths must agree with what ratatui draws.
    #[test]
    fn width_matches_ratatui() {
        let corpus = [
            "plain ascii",
            "日本語のタイトル",
            "ｶﾞｷﾞ halfwidth",
            "e\u{301}\u{302} stacked",
            "emoji 👍🏽 family 👨‍👩‍👧",
            "tab\tand\u{1b}[31mescape",
            "한국어 텍스트",
            "mixed 中文 and ascii",
            "\u{200b}zero width",
        ];
        for s in corpus {
            let ratatui: usize = Span::raw(s)
                .styled_graphemes(Style::default())
                .map(|g| usize::from(g.symbol.cell_width()))
                .sum();
            assert_eq!(width(s), ratatui, "{s:?}");
        }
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
        assert_eq!(width(&fit("ｶﾞｷﾞ", 4)), 4);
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
