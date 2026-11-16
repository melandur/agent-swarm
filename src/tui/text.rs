//! Display-width helpers for the TUI: re-exports of [`crate::core::text`]
//! (shared with the CLI tables) and the `~` path helper from
//! [`crate::core::util`].

pub use crate::core::text::{fit, truncate, truncate_start, width};
pub use crate::core::util::tilde;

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
    }

    /// The core implementation must agree with what ratatui draws.
    #[test]
    fn core_width_matches_ratatui() {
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
