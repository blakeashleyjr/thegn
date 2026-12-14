//! The panel's "Layout keys" hint block: one dim `chord  label` row per
//! rearranging action (split, swap, resize, zoom, lock, tab and pane moves),
//! read from the live keymap through [`FrameModel::chord_hints`] so a user
//! rebind shows correctly. Pure — `chrome::draw_panel` paints the rows in the
//! blank tail of the panel body, above the pinned Lead footer, and never over
//! panel content, so it needs no hit-table entry.

use crate::chrome::FrameModel;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// `(action id, short label)` in priority order: when the panel is short the
/// tail rows are dropped first. Every id here must be in
/// `chrome::INLINE_CHORD_IDS` (a test pins that).
pub(crate) const ROWS: &[(&str, &str)] = &[
    ("split-right", "split"),
    ("swap-pane-left", "swap pane (+h/j/k/l)"),
    ("resize-left", "resize pane (+arrows)"),
    ("zoom", "zoom pane"),
    ("toggle-key-lock", "lock keys"),
    ("move-tab-left", "move tab left"),
    ("move-tab-right", "move tab right"),
    ("break-pane-to-tab", "pane to own tab"),
    ("move-pane-to-prev-tab", "pane to prev tab"),
    ("move-pane-to-next-tab", "pane to next tab"),
];

/// The block's title row.
pub(crate) const TITLE: &str = " LAYOUT KEYS ";

pub(crate) fn clip(s: &str, max: usize) -> String {
    if UnicodeWidthStr::width(s) <= max {
        return s.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let keep = max.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0;
    for ch in s.chars() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        if width + ch_width > keep {
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    out.push('…');
    out
}

/// The `(chord, label)` rows that fit `cols` columns and `max_rows` rows
/// (title row included). Empty when the block is disabled, the panel is too
/// narrow, or fewer than two rows are available. Actions with no live chord
/// are skipped; overlong chord/label text is truncated with `…`.
pub(crate) fn rows(model: &FrameModel, cols: usize, max_rows: usize) -> Vec<(String, String)> {
    if model.layout_hints_off || cols < 16 || max_rows < 2 {
        return Vec::new();
    }
    let chords: Vec<(String, &str)> = ROWS
        .iter()
        .filter_map(|(id, label)| model.chord_hints.get(*id).map(|c| (c.clone(), *label)))
        .take(max_rows - 1)
        .collect();
    // 1 col left margin, chord, 1 col gap, label.
    let inner = cols.saturating_sub(1);
    let chord_w = chords
        .iter()
        .map(|(c, _)| UnicodeWidthStr::width(c.as_str()))
        .max()
        .unwrap_or(0)
        .min(inner / 2);
    chords
        .into_iter()
        .map(|(c, l)| {
            let label_w = inner.saturating_sub(chord_w + 1);
            (clip(&c, chord_w), clip(l, label_w))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_with_chords() -> FrameModel {
        let mut m = FrameModel::default();
        for (id, _) in ROWS {
            m.chord_hints.insert((*id).to_string(), format!("K-{id}"));
        }
        m
    }

    #[test]
    fn every_row_id_is_resolved_into_chord_hints() {
        for (id, _) in ROWS {
            assert!(
                crate::chrome::INLINE_CHORD_IDS.contains(id),
                "`{id}` missing from INLINE_CHORD_IDS"
            );
        }
    }

    #[test]
    fn fits_and_drops_lowest_priority_rows_first() {
        let m = model_with_chords();
        let all = rows(&m, 60, 20);
        assert_eq!(all.len(), ROWS.len());
        let few = rows(&m, 60, 4);
        assert_eq!(few.len(), 3);
        assert_eq!(few[0].1, "split");
        assert!(rows(&m, 60, 1).is_empty());
    }

    #[test]
    fn reflects_a_rebind_and_skips_unbound_actions() {
        let mut m = model_with_chords();
        m.chord_hints.insert("zoom".into(), "Ctrl-z".into());
        m.chord_hints.remove("split-right");
        let r = rows(&m, 60, 20);
        assert!(r.iter().any(|(c, l)| c == "Ctrl-z" && l == "zoom pane"));
        assert!(!r.iter().any(|(_, l)| l == "split"));
    }

    #[test]
    fn truncates_on_narrow_panels_and_hides_when_off_or_tiny() {
        let m = model_with_chords();
        for (c, l) in rows(&m, 24, 20) {
            assert!(
                1 + UnicodeWidthStr::width(c.as_str())
                    + 1
                    + UnicodeWidthStr::width(l.as_str())
                    <= 24,
                "{c} {l}"
            );
        }
        assert!(rows(&m, 10, 20).is_empty());
        let mut off = model_with_chords();
        off.layout_hints_off = true;
        assert!(rows(&off, 60, 20).is_empty());
    }

    #[test]
    fn clip_keeps_wide_glyphs_and_ellipsis_within_display_columns() {
        assert_eq!(clip("界界x", 4), "界…");
        assert_eq!(UnicodeWidthStr::width(clip("界界x", 4).as_str()), 3);
        assert_eq!(clip("界x", 1), "…");
        assert_eq!(clip("界x", 0), "");
    }
}
