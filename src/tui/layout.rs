//! Screen layout, shared by the reducer (scrolling, preview size) and the
//! view, so both always agree.
//!
//! ```text
//! ┌ sessions ──────────┐┌ preview ──────────────────────┐
//! │ list_inner         ││ header (1 or 3 lines)         │
//! │                    │├───────────────────────────────┤
//! │                    ││ body (captured pane)          │
//! └────────────────────┘└───────────────────────────────┘
//!  hints / flash / filter input
//!  summary
//! ```
//!
//! Degrades step by step: no preview below 72 columns, no borders when
//! tiny, one bottom line below 8 rows, none below 4.

use ratatui::layout::Rect;

pub const PREVIEW_MIN_WIDTH: u16 = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreviewAreas {
    pub outer: Rect,
    pub header: Rect,
    /// The separator line between header and body (height 0 if none).
    pub separator: Rect,
    pub body: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Areas {
    pub list: Rect,
    pub list_inner: Rect,
    pub borders: bool,
    pub preview: Option<PreviewAreas>,
    /// Key hints, transient messages, the filter input.
    pub hints: Option<Rect>,
    /// Counts per status, pass time, tmux indicator.
    pub summary: Option<Rect>,
}

fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x.saturating_add(1),
        y: r.y.saturating_add(1),
        width: r.width.saturating_sub(2),
        height: r.height.saturating_sub(2),
    }
}

pub fn compute(area: Rect) -> Areas {
    let bottom_h = if area.height >= 8 {
        2
    } else if area.height >= 4 {
        1
    } else {
        0
    };
    let main = Rect {
        height: area.height - bottom_h,
        ..area
    };
    let hints = (bottom_h == 2).then(|| Rect {
        y: main.y + main.height,
        height: 1,
        ..area
    });
    let summary = (bottom_h >= 1).then(|| Rect {
        y: area.y + area.height - 1,
        height: 1,
        ..area
    });
    let borders = main.width >= 16 && main.height >= 4;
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
    let list_inner = if borders { inner(list) } else { list };
    let preview = show_preview.then(|| {
        let outer = Rect {
            x: main.x + list_w,
            width: main.width - list_w,
            ..main
        };
        let pin = inner(outer);
        let (header_h, sep_h) = if pin.height >= 10 { (3, 1) } else { (1, 0) };
        let header = Rect {
            height: header_h.min(pin.height),
            ..pin
        };
        let separator = Rect {
            y: header.y + header.height,
            height: sep_h.min(pin.height - header.height),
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
        list,
        list_inner,
        borders,
        preview,
        hints,
        summary,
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

    #[test]
    fn every_size_stays_in_bounds() {
        for w in 0..=130u16 {
            for h in 0..=40u16 {
                let area = Rect::new(0, 0, w, h);
                let a = compute(area);
                assert!(within(a.list, area), "{w}x{h}");
                assert!(within(a.list_inner, a.list), "{w}x{h}");
                if let Some(p) = a.preview {
                    assert!(within(p.outer, area));
                    assert!(within(p.header, p.outer));
                    assert!(within(p.body, p.outer));
                    assert_eq!(a.list.width + p.outer.width, w);
                }
                if let Some(hn) = a.hints {
                    assert!(within(hn, area));
                }
                if let Some(s) = a.summary {
                    assert!(within(s, area));
                }
            }
        }
    }

    #[test]
    fn typical_sizes() {
        let a = compute(Rect::new(0, 0, 120, 40));
        assert!(a.borders);
        assert_eq!(a.list.width, 48);
        let p = a.preview.unwrap_or_else(|| panic!("preview expected"));
        assert_eq!(p.header.height, 3);
        assert_eq!(p.body.height, 40 - 2 - 2 - 3 - 1);
        assert!(a.hints.is_some() && a.summary.is_some());
        let a = compute(Rect::new(0, 0, 60, 20));
        assert!(a.preview.is_none());
        assert_eq!(a.list.width, 60);
        let a = compute(Rect::new(0, 0, 10, 3));
        assert!(!a.borders && a.summary.is_none() && a.hints.is_none());
    }
}
