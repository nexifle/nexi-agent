//! Bounded in-app text selection anchored to logical parent UI regions.
use super::shimmer::{self, ColorLevel};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Bounded parent UI element that owns a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionId {
    Composer,
    Message(usize),
    Inspector(usize, usize),
    Footer,
    AgentHeader,
    AgentMessage(usize),
    AgentInspector(usize, usize),
    AgentInput,
    BackgroundHeader,
    BackgroundOutput,
}

/// Cell-inclusive, grapheme-aligned byte range on one logical line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TextPos {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

impl TextPos {
    pub(crate) fn point(line: usize, byte: usize) -> Self {
        Self {
            line,
            start: byte,
            end: byte,
        }
    }
}

/// Active or completed selection bounded to a single [`RegionId`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub region: RegionId,
    pub anchor: TextPos,
    pub head: TextPos,
    pub press_cell: (usize, usize),
    pub dragged: bool,
    pub active: bool,
}

impl Selection {
    pub(crate) fn start(region: RegionId, pos: TextPos, press_cell: (usize, usize)) -> Self {
        Self {
            region,
            anchor: pos,
            head: pos,
            press_cell,
            dragged: false,
            active: true,
        }
    }

    /// Ordered `(lo, hi)` bounds where the selection covers `(lo.line, lo.start)..(hi.line, hi.end)`.
    pub(crate) fn bounds(&self) -> (TextPos, TextPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// Byte range inside `byte_start..byte_end` on `logical_line`, translated to local offsets.
    pub(crate) fn row_slice(
        &self,
        region: RegionId,
        logical_line: usize,
        byte_start: usize,
        byte_end: usize,
    ) -> Option<Range<usize>> {
        if !self.dragged || self.region != region || byte_start >= byte_end {
            return None;
        }
        let (lo, hi) = self.bounds();
        if logical_line < lo.line || logical_line > hi.line {
            return None;
        }
        let sel_start = if logical_line == lo.line {
            lo.start
        } else {
            byte_start
        };
        let sel_end = if logical_line == hi.line {
            hi.end
        } else {
            byte_end
        };
        let a = sel_start.max(byte_start);
        let b = sel_end.min(byte_end);
        (a < b).then(|| (a - byte_start)..(b - byte_start))
    }
}

/// One selectable visual text run on screen in 0-based rows and 1-based columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowSpan {
    pub region: RegionId,
    pub screen_row: usize,
    pub box_left: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub logical_line: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub text: String,
}

impl RowSpan {
    fn pos_at_col(&self, col: usize) -> TextPos {
        if col < self.col_start {
            return TextPos::point(self.logical_line, self.byte_start);
        }
        let local_cell = col - self.col_start;
        let g = grapheme_range_at_cell(&self.text, local_cell);
        TextPos {
            line: self.logical_line,
            start: (self.byte_start + g.start).min(self.byte_end),
            end: (self.byte_start + g.end).min(self.byte_end),
        }
    }
}

/// Hit-test map built from the currently rendered frame.
#[derive(Default)]
pub(crate) struct SelectionMap {
    rows: Vec<RowSpan>,
}

impl SelectionMap {
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
    }

    pub(crate) fn push(&mut self, span: RowSpan) {
        self.rows.push(span);
    }

    pub(crate) fn retain_not(&mut self, predicate: impl Fn(&RowSpan) -> bool) {
        self.rows.retain(|span| !predicate(span));
    }

    pub(crate) fn contains_region(&self, region: RegionId) -> bool {
        self.rows.iter().any(|span| span.region == region)
    }

    pub(crate) fn hit(&self, col: usize, row: usize) -> Option<(RegionId, TextPos)> {
        let span = self
            .rows
            .iter()
            .find(|span| span.screen_row == row && col >= span.box_left && col < span.col_end)?;
        Some((span.region, span.pos_at_col(col)))
    }

    /// Clamp a drag coordinate strictly to spans belonging to `region`.
    pub(crate) fn clamp(&self, region: RegionId, col: usize, row: usize) -> Option<TextPos> {
        let mut region_rows: Vec<&RowSpan> =
            self.rows.iter().filter(|s| s.region == region).collect();
        if region_rows.is_empty() {
            return None;
        }
        let min_row = region_rows.iter().map(|s| s.screen_row).min()?;
        let max_row = region_rows.iter().map(|s| s.screen_row).max()?;
        if row < min_row {
            let first = region_rows
                .iter()
                .filter(|s| s.screen_row == min_row)
                .min_by_key(|s| s.col_start)?;
            return Some(TextPos::point(first.logical_line, first.byte_start));
        }
        if row > max_row {
            let last = region_rows
                .iter()
                .filter(|s| s.screen_row == max_row)
                .max_by_key(|s| s.col_end)?;
            return Some(TextPos::point(last.logical_line, last.byte_end));
        }
        let mut same_row: Vec<&RowSpan> = region_rows
            .iter()
            .copied()
            .filter(|s| s.screen_row == row)
            .collect();
        if same_row.is_empty() {
            // Landed on a non-selectable gap inside the region (e.g. a divider
            // line or blank gap between header rows). Snap to the nearest span
            // above (its end), or otherwise below (its start).
            region_rows.sort_by_key(|s| (s.screen_row, s.col_start));
            if let Some(above) = region_rows.iter().rev().find(|s| s.screen_row < row) {
                return Some(TextPos::point(above.logical_line, above.byte_end));
            }
            let below = region_rows.iter().find(|s| s.screen_row > row)?;
            return Some(TextPos::point(below.logical_line, below.byte_start));
        }
        same_row.sort_by_key(|s| s.col_start);
        let first = same_row[0];
        let last = same_row[same_row.len() - 1];
        if col < first.col_start {
            return Some(TextPos::point(first.logical_line, first.byte_start));
        }
        if col >= last.col_end {
            return Some(TextPos::point(last.logical_line, last.byte_end));
        }
        for pair in same_row.windows(2) {
            let left = pair[0];
            let right = pair[1];
            if col >= left.col_start && col < left.col_end {
                return Some(left.pos_at_col(col));
            }
            if col >= left.col_end && col < right.col_start {
                return if col - left.col_end <= right.col_start - col {
                    Some(TextPos::point(left.logical_line, left.byte_end))
                } else {
                    Some(TextPos::point(right.logical_line, right.byte_start))
                };
            }
        }
        Some(last.pos_at_col(col))
    }
}

/// Map a 0-based terminal cell offset inside `text` to the enclosing UTF-8 grapheme byte range.
pub(crate) fn grapheme_range_at_cell(text: &str, cell: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let mut used = 0;
    let mut last_nonzero: Option<Range<usize>> = None;
    for (idx, cluster) in text.grapheme_indices(true) {
        let width = cluster.width();
        let range = idx..idx + cluster.len();
        if width == 0 {
            if let Some(prev) = &mut last_nonzero {
                prev.end = range.end;
            } else {
                last_nonzero = Some(range);
            }
            continue;
        }
        if cell < used + width {
            return range;
        }
        used += width;
        last_nonzero = Some(range);
    }
    text.len()..text.len()
}

/// Clamp `byte` down to the nearest valid UTF-8 character boundary within `text`.
pub(crate) fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut pos = byte.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Terminal-capability-aware highlight SGR sequence for active selections.
pub(crate) fn selection_style(style: shimmer::ShimmerStyle) -> &'static str {
    match style.level {
        ColorLevel::TrueColor if style.light => "\x1b[0;38;2;17;24;39;48;2;179;215;255m",
        ColorLevel::TrueColor => "\x1b[0;38;2;240;246;252;48;2;46;78;112m",
        ColorLevel::Ansi256 if style.light => "\x1b[0;38;5;16;48;5;153m",
        ColorLevel::Ansi256 => "\x1b[0;38;5;255;48;5;24m",
        ColorLevel::Ansi16 | ColorLevel::NoColor => "\x1b[0;7m",
    }
}

/// Draw `text` with optional selection highlight, preserving surrounding styles.
pub(crate) fn draw_selected_plain(
    frame: &mut String,
    text: &str,
    normal_style: &str,
    restore_base: &str,
    sel: Option<Range<usize>>,
    sel_style: &str,
) {
    if let Some(range) = sel {
        let start = clamp_char_boundary(text, range.start);
        let end = clamp_char_boundary(text, range.end);
        if start < end {
            if start > 0 {
                frame.push_str(normal_style);
                frame.push_str(&text[..start]);
            }
            frame.push_str(sel_style);
            frame.push_str(&text[start..end]);
            frame.push_str(super::RESET);
            frame.push_str(restore_base);
            if end < text.len() {
                frame.push_str(normal_style);
                frame.push_str(&text[end..]);
            }
            return;
        }
    }
    frame.push_str(normal_style);
    frame.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(
        region: RegionId,
        screen_row: usize,
        col_start: usize,
        logical_line: usize,
        byte_start: usize,
        text: &str,
    ) -> RowSpan {
        RowSpan {
            region,
            screen_row,
            box_left: col_start,
            col_start,
            col_end: col_start + text.width(),
            logical_line,
            byte_start,
            byte_end: byte_start + text.len(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn grapheme_mapping_handles_ascii_wide_and_combining() {
        let text = "a界e\u{301}b";
        assert_eq!(grapheme_range_at_cell(text, 0), 0..1); // 'a'
        assert_eq!(grapheme_range_at_cell(text, 1), 1..4); // '界' cell 0
        assert_eq!(grapheme_range_at_cell(text, 2), 1..4); // '界' cell 1
        assert_eq!(grapheme_range_at_cell(text, 3), 4..7); // 'é'
        assert_eq!(grapheme_range_at_cell(text, 4), 7..8); // 'b'
        assert_eq!(grapheme_range_at_cell(text, 5), 8..8); // past end
        assert_eq!(grapheme_range_at_cell("", 0), 0..0);
        assert_eq!(clamp_char_boundary(text, 2), 1);
        assert_eq!(clamp_char_boundary(text, 5), 5);
        assert_eq!(clamp_char_boundary(text, 6), 5);
    }

    #[test]
    fn clamp_stays_strictly_inside_region_in_all_directions() {
        let mut map = SelectionMap::default();
        let region = RegionId::Message(1);
        map.push(span(RegionId::Message(0), 1, 5, 0, 0, "other"));
        map.push(span(region, 3, 5, 0, 0, "hello"));
        map.push(span(region, 4, 5, 0, 6, "world"));
        map.push(span(RegionId::Message(2), 6, 5, 0, 0, "below"));

        // Above region clamps to start of first row.
        assert_eq!(map.clamp(region, 9, 1), Some(TextPos::point(0, 0)));
        // Below region clamps to end of last row.
        assert_eq!(map.clamp(region, 1, 8), Some(TextPos::point(0, 11)));
        // Left of row clamps to row start.
        assert_eq!(map.clamp(region, 1, 4), Some(TextPos::point(0, 6)));
        // Right of row clamps to row end.
        assert_eq!(map.clamp(region, 40, 3), Some(TextPos::point(0, 5)));
        // Inside row selects exact grapheme.
        assert_eq!(
            map.clamp(region, 6, 3),
            Some(TextPos {
                line: 0,
                start: 1,
                end: 2
            })
        );
        // Unknown region returns None.
        assert_eq!(map.clamp(RegionId::Composer, 5, 3), None);
    }

    #[test]
    fn clamp_handles_internal_gaps_and_multi_span_rows() {
        let mut map = SelectionMap::default();
        let header = RegionId::BackgroundHeader;
        map.push(span(header, 2, 10, 0, 0, "title"));
        // Row 3 intentionally absent (blank gap).
        map.push(span(header, 4, 10, 2, 0, "cmd"));
        assert_eq!(map.clamp(header, 12, 3), Some(TextPos::point(0, 5)));

        let footer = RegionId::Footer;
        map.push(span(footer, 10, 3, 0, 0, "left")); // cols 3..7
        map.push(span(footer, 10, 15, 0, 6, "right")); // cols 15..20
        assert_eq!(map.clamp(footer, 10, 10), Some(TextPos::point(0, 4)));
        assert_eq!(map.clamp(footer, 13, 10), Some(TextPos::point(0, 6)));
    }

    #[test]
    fn row_slice_supports_both_drag_directions_and_respects_region() {
        let fwd = Selection {
            region: RegionId::Composer,
            anchor: TextPos {
                line: 0,
                start: 2,
                end: 3,
            },
            head: TextPos {
                line: 1,
                start: 4,
                end: 5,
            },
            press_cell: (5, 5),
            dragged: true,
            active: false,
        };
        assert_eq!(fwd.bounds().0.start, 2);
        assert_eq!(fwd.bounds().1.end, 5);
        assert_eq!(fwd.row_slice(RegionId::Composer, 0, 0, 6), Some(2..6));
        assert_eq!(fwd.row_slice(RegionId::Composer, 1, 0, 8), Some(0..5));
        assert_eq!(fwd.row_slice(RegionId::Message(0), 0, 0, 6), None);

        let rev = Selection {
            anchor: fwd.head,
            head: fwd.anchor,
            ..fwd
        };
        assert_eq!(rev.row_slice(RegionId::Composer, 0, 0, 6), Some(2..6));
        assert_eq!(rev.row_slice(RegionId::Composer, 1, 0, 8), Some(0..5));

        let click = Selection {
            dragged: false,
            ..fwd
        };
        assert_eq!(click.row_slice(RegionId::Composer, 0, 0, 6), None);
        // Non-overlapping later row (byte_start > sel_end) must return None, never underflow.
        assert_eq!(fwd.row_slice(RegionId::Composer, 1, 10, 20), None);
        assert_eq!(fwd.row_slice(RegionId::Composer, 0, 0, 1), None);
    }

    #[test]
    fn selection_styles_cover_all_color_levels() {
        use shimmer::ShimmerStyle;
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::TrueColor,
                light: false,
                accent: None
            }),
            "\x1b[0;38;2;240;246;252;48;2;46;78;112m"
        );
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::TrueColor,
                light: true,
                accent: None
            }),
            "\x1b[0;38;2;17;24;39;48;2;179;215;255m"
        );
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::Ansi256,
                light: false,
                accent: None
            }),
            "\x1b[0;38;5;255;48;5;24m"
        );
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::Ansi256,
                light: true,
                accent: None
            }),
            "\x1b[0;38;5;16;48;5;153m"
        );
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::Ansi16,
                light: false,
                accent: None
            }),
            "\x1b[0;7m"
        );
        assert_eq!(
            selection_style(ShimmerStyle {
                level: ColorLevel::NoColor,
                light: true,
                accent: None
            }),
            "\x1b[0;7m"
        );
    }
}
