//! Screen layout, shared by the reducer (scrolling, preview size) and the
//! view, so both always agree.
//!
//! ```text
//!  agent-swarm  ◐ 1 waiting · ● 2 running …      pass 1.2ms · tmux ✓ · v0.1.0   header
//!   All 9   ◐ 1   ● 2   ○ 3   ✕ 1   ■ 2   /api                                  chips
//!  SESSIONS 9 ─────────────────────┬─ PREVIEW ──────────────────────────────────  titles
//! ›▾ work (3)                ◐1 ●1 │ api  ● running              claude  work     list_inner │ preview.header
//!  ├─ ● api            claude   2m │ Status   ● running · 2m ago
//!  │  └─ ◐ api-tests   claude   2m │ …
//!                                  │ Output ──────────────────────────────────     preview.separator
//!                                  │ captured pane                                preview.body
//! ─────────────────────────────────┴────────────────────────────────────────────  rule
//!  ⏎ attach  x stop … │ / filter …                           │ ? keys  q quit    footer
//! ```
//!
//! Degrades step by step: no preview below 72 columns, one header line
//! below 16 rows, no rule above the footer below 10 rows, no footer below
//! 8 rows, no header and no section titles below 4 rows. The preview header
//! shrinks with the height (fewer fields).

use ratatui::layout::Rect;

pub const PREVIEW_MIN_WIDTH: u16 = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewAreas {
    /// The preview column (right of the divider, below the header).
    pub outer: Rect,
    /// Title line and labelled fields.
    pub header: Rect,
    /// The "Output" rule between header and body (height 0 if none).
    pub separator: Rect,
    /// The captured pane.
    pub body: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Areas {
    /// App name, counts per status, health indicators.
    pub header: Option<Rect>,
    /// Status filter chips and the text filter.
    pub chips: Option<Rect>,
    /// Section titles ("SESSIONS", "PREVIEW") on a thin rule.
    pub titles: Option<Rect>,
    /// The list column (from the section titles down).
    pub list: Rect,
    /// The list rows.
    pub list_inner: Rect,
    /// The vertical rule between list and preview (from the titles down).
    pub divider: Option<Rect>,
    pub preview: Option<PreviewAreas>,
    /// The full-width rule between the panes and the footer (the divider
    /// ends on it).
    pub rule: Option<Rect>,
    /// Key hints, transient messages, the filter input.
    pub footer: Option<Rect>,
}

/// Rows from which the footer has a rule above it.
pub const RULE_MIN_HEIGHT: u16 = 10;

/// Rows of the preview header for a preview column of height `h`
/// (title line, blank lines, fields).
fn preview_header_height(h: u16) -> u16 {
    match h {
        30.. => 13,
        22.. => 8,
        14.. => 5,
        7.. => 2,
        _ => 1,
    }
}

pub fn compute(area: Rect) -> Areas {
    let header_h: u16 = match area.height {
        16.. => 2,
        4.. => 1,
        _ => 0,
    };
    let footer_h: u16 = u16::from(area.height >= 8);
    let rule_h: u16 = u16::from(area.height >= RULE_MIN_HEIGHT);
    let header = (header_h >= 1).then_some(Rect { height: 1, ..area });
    let chips = (header_h == 2).then(|| Rect {
        y: area.y + 1,
        height: 1,
        ..area
    });
    let footer = (footer_h == 1).then(|| Rect {
        y: area.y + area.height - 1,
        height: 1,
        ..area
    });
    let rule = (rule_h == 1).then(|| Rect {
        y: area.y + area.height - 2,
        height: 1,
        ..area
    });
    let main = Rect {
        y: area.y + header_h,
        height: area.height - header_h - rule_h - footer_h,
        ..area
    };
    let titles_h: u16 = u16::from(main.height >= 5 && main.width >= 16);
    let titles = (titles_h == 1).then_some(Rect { height: 1, ..main });
    let show_preview = main.width >= PREVIEW_MIN_WIDTH && main.height >= 6;
    let list_w = if show_preview {
        (main.width * 2 / 5).clamp(32, 64)
    } else {
        main.width
    };
    let list = Rect {
        width: list_w,
        ..main
    };
    let list_inner = Rect {
        y: list.y + titles_h,
        height: list.height - titles_h,
        ..list
    };
    let divider = show_preview.then(|| Rect {
        x: main.x + list_w,
        width: 1,
        ..main
    });
    let preview = show_preview.then(|| {
        let outer = Rect {
            x: main.x + list_w + 1,
            width: main.width - list_w - 1,
            ..main
        };
        // One column of padding on each side, below the section titles.
        let pin = Rect {
            x: outer.x + 1,
            y: outer.y + titles_h,
            width: outer.width.saturating_sub(2),
            height: outer.height - titles_h,
        };
        let header_h = preview_header_height(pin.height).min(pin.height);
        let sep_h = u16::from(pin.height >= 4).min(pin.height - header_h);
        let header = Rect {
            height: header_h,
            ..pin
        };
        let separator = Rect {
            y: header.y + header.height,
            height: sep_h,
            ..pin
        };
        let body = Rect {
            y: separator.y + separator.height,
            height: pin.height - header.height - separator.height,
            ..pin
        };
        PreviewAreas {
            outer,
            header,
            separator,
            body,
        }
    });
    Areas {
        header,
        chips,
        titles,
        list,
        list_inner,
        divider,
        preview,
        rule,
        footer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn within(inner: Rect, outer: Rect) -> bool {
        inner.width == 0
            || inner.height == 0
            || (inner.x >= outer.x
                && inner.y >= outer.y
                && inner.x + inner.width <= outer.x + outer.width
                && inner.y + inner.height <= outer.y + outer.height)
    }

    fn overlap(a: Rect, b: Rect) -> bool {
        !a.intersection(b).is_empty()
    }

    #[test]
    fn every_size_stays_in_bounds_without_overlaps() {
        for w in 0..=130u16 {
            for h in 0..=40u16 {
                let area = Rect::new(0, 0, w, h);
                let a = compute(area);
                assert!(within(a.list, area), "{w}x{h}");
                assert!(within(a.list_inner, a.list), "{w}x{h}");
                let bars = [a.header, a.chips, a.rule, a.footer];
                for r in bars.iter().flatten().chain(a.titles.iter()) {
                    assert!(within(*r, area), "{w}x{h}");
                    assert!(!overlap(*r, a.list_inner), "{w}x{h}");
                }
                for r in bars.iter().flatten() {
                    assert!(!overlap(*r, a.list), "{w}x{h}");
                }
                // the rule: full width, right above the footer, right
                // below the panes
                assert_eq!(a.rule.is_some(), a.footer.is_some() && h >= RULE_MIN_HEIGHT);
                if let (Some(r), Some(f)) = (a.rule, a.footer) {
                    assert_eq!((r.x, r.width, r.height), (0, w, 1), "{w}x{h}");
                    assert_eq!(r.y + 1, f.y, "{w}x{h}");
                    assert_eq!(a.list.y + a.list.height, r.y, "{w}x{h}");
                }
                if let Some(p) = a.preview {
                    let d = a.divider.unwrap_or_else(|| panic!("divider expected"));
                    assert!(within(p.outer, area));
                    assert!(within(p.header, p.outer));
                    assert!(within(p.separator, p.outer));
                    assert!(within(p.body, p.outer));
                    assert!(!overlap(p.header, p.body));
                    assert!(!overlap(d, a.list) && !overlap(d, p.outer));
                    assert_eq!(a.list.width + d.width + p.outer.width, w);
                    // the divider runs down to the rule (or the footer)
                    let below = a.rule.or(a.footer).map_or(h, |r| r.y);
                    assert_eq!(d.y + d.height, below, "{w}x{h}");
                } else {
                    assert!(a.divider.is_none());
                }
            }
        }
    }

    #[test]
    fn typical_sizes() {
        let a = compute(Rect::new(0, 0, 120, 40));
        assert!(a.header.is_some() && a.chips.is_some() && a.footer.is_some());
        assert!(a.titles.is_some());
        assert_eq!(a.rule, Some(Rect::new(0, 38, 120, 1)));
        assert_eq!(a.footer, Some(Rect::new(0, 39, 120, 1)));
        assert_eq!(a.list.width, 48);
        assert_eq!(a.list_inner.y, 3);
        // header, chips, titles; rule, footer
        assert_eq!(a.list_inner.height, 40 - 2 - 1 - 1 - 1);
        let p = a.preview.unwrap_or_else(|| panic!("preview expected"));
        // 35 rows of preview: title, blank, ten fields, blank; the rule
        assert_eq!(p.header.height, 13);
        assert_eq!(p.separator.height, 1);
        assert_eq!(p.body.height, 35 - 13 - 1);
        // fewer fields when shorter
        let a = compute(Rect::new(0, 0, 100, 30));
        let p = a.preview.unwrap_or_else(|| panic!("preview expected"));
        assert_eq!(p.header.height, 8);
        let a = compute(Rect::new(0, 0, 60, 20));
        assert!(a.preview.is_none() && a.divider.is_none());
        assert_eq!(a.list.width, 60);
        let a = compute(Rect::new(0, 0, 80, 12));
        assert!(a.chips.is_none() && a.header.is_some() && a.footer.is_some());
        assert!(a.rule.is_some());
        // very short: the footer without its rule
        let a = compute(Rect::new(0, 0, 80, 9));
        assert!(a.footer.is_some() && a.rule.is_none());
        let a = compute(Rect::new(0, 0, 40, 6));
        assert!(a.header.is_some() && a.footer.is_none());
        let a = compute(Rect::new(0, 0, 10, 3));
        assert!(a.header.is_none() && a.footer.is_none() && a.titles.is_none());
        assert_eq!(a.list_inner, Rect::new(0, 0, 10, 3));
    }
}
