use std::ops::Range;

use crate::line_diff::{
    DEFAULT_CONTEXT_LINES, DiffAlgorithm, DiffHunk, LineDiff, diff_lines_with_algorithm,
    split_lines_str,
};
use crate::word_diff::word_diff;

/// Configuration for building diff row layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLayoutConfig {
    /// Number of unchanged context lines visible around each hunk (default: 3).
    pub context_lines: usize,
    /// Whether to compute intra-line word-level ranges for paired modified lines.
    pub word_diff: bool,
    /// Line diff algorithm to use.
    pub algorithm: DiffAlgorithm,
}

impl Default for DiffLayoutConfig {
    fn default() -> Self {
        Self {
            context_lines: DEFAULT_CONTEXT_LINES,
            word_diff: true,
            algorithm: DiffAlgorithm::Histogram,
        }
    }
}

/// Identifier for a collapsible unchanged region in a [`DiffLayout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CollapsedId(pub usize);

/// An unchanged block of lines currently collapsed in the diff view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollapsedRegion {
    /// Stable identifier within the current layout state; pass to [`DiffLayout::expand_collapsed`].
    pub id: CollapsedId,
    /// 0-based half-open line range in `old`.
    pub old_range: Range<usize>,
    /// 0-based half-open line range in `new`.
    pub new_range: Range<usize>,
}

impl CollapsedRegion {
    /// Number of hidden unchanged lines in this collapsed region.
    pub fn line_count(&self) -> usize {
        self.old_range.len()
    }
}

/// Visual classification of a rendered diff line or side-by-side row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    /// Unchanged context line.
    Context,
    /// Line added in `new`.
    Added,
    /// Line removed from `old`.
    Removed,
    /// Paired modified line (old line replaced by new line).
    Modified,
}

/// Content and metadata for a single side of a diff row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    /// 1-based line number in its file (`old` for left, `new` for right).
    pub line_no: usize,
    /// Display text with trailing `\r\n` or `\n` stripped.
    pub text: String,
    /// Line change kind.
    pub kind: DiffLineKind,
    /// Intra-line changed byte ranges indexing into [`Self::text`].
    pub word_ranges: Vec<Range<usize>>,
    /// True if this line had no trailing newline in the source buffer (EOF without newline).
    pub missing_newline: bool,
}

/// Header row marking the start of a diff hunk (can host stage/unstage/discard buttons).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkHeader {
    /// 0-based hunk index matching [`LineDiff::hunks`] and patch staging indices.
    pub hunk_index: usize,
    /// 0-based line range in `old` covered by this hunk (including context).
    pub old_range: Range<usize>,
    /// 0-based line range in `new` covered by this hunk (including context).
    pub new_range: Range<usize>,
    /// Standard `@@ -a,b +c,d @@` header string.
    pub header_text: String,
}

/// A single virtualized row in Unified diff mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnifiedRow {
    HunkHeader(HunkHeader),
    Line(UnifiedLineRow),
    Collapsed(CollapsedRegion),
}

/// A line entry in Unified diff mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnifiedLineRow {
    /// Hunk index if this row belongs to a hunk, or `None` if expanded from a collapsed region.
    pub hunk_index: Option<usize>,
    /// 1-based line number in `old` (`Some` for context/removed, `None` for added).
    pub old_line_no: Option<usize>,
    /// 1-based line number in `new` (`Some` for context/added, `None` for removed).
    pub new_line_no: Option<usize>,
    /// Line change kind (`Context`, `Added`, or `Removed`).
    pub kind: DiffLineKind,
    /// Display text with trailing `\r\n` or `\n` stripped.
    pub text: String,
    /// Intra-line changed byte ranges indexing into [`Self::text`] (populated for paired changes).
    pub word_ranges: Vec<Range<usize>>,
    /// True if this line had no trailing newline in the source buffer.
    pub missing_newline: bool,
}

/// A single virtualized row in Side-by-Side diff mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideBySideRow {
    HunkHeader(HunkHeader),
    Line(SideBySideLineRow),
    Collapsed(CollapsedRegion),
}

/// A paired left/right row in Side-by-Side diff mode.
///
/// When one side of a change block has fewer lines than the other, the shorter side is
/// `None` (a filler cell) so left and right panes remain vertically aligned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideBySideLineRow {
    /// Hunk index if this row belongs to a hunk, or `None` if expanded from a collapsed region.
    pub hunk_index: Option<usize>,
    /// Overall row classification (`Context`, `Added`, `Removed`, or `Modified`).
    pub kind: DiffLineKind,
    /// Left (`old`) line, or `None` for a filler cell on pure/excess additions.
    pub left: Option<DiffLine>,
    /// Right (`new`) line, or `None` for a filler cell on pure/excess deletions.
    pub right: Option<DiffLine>,
}

#[derive(Debug, Clone)]
struct ParsedLine {
    text: String,
    missing_newline: bool,
}

fn parse_lines(input: &str) -> Vec<ParsedLine> {
    split_lines_str(input)
        .into_iter()
        .map(|raw| {
            let (text, missing_newline) = if let Some(s) = raw.strip_suffix("\r\n") {
                (s, false)
            } else if let Some(s) = raw.strip_suffix('\n') {
                (s, false)
            } else {
                (raw, true)
            };
            ParsedLine {
                text: text.to_string(),
                missing_newline,
            }
        })
        .collect()
}

/// Stateful diff document that builds Unified and Side-by-Side row models and tracks
/// expansion of collapsed unchanged regions.
#[derive(Debug, Clone)]
pub struct DiffLayout {
    old_lines: Vec<ParsedLine>,
    new_lines: Vec<ParsedLine>,
    line_diff: LineDiff,
    config: DiffLayoutConfig,
    collapsed: Vec<CollapsedRegion>,
    next_collapsed_id: usize,
}

impl DiffLayout {
    /// Creates a new diff layout from `old` and `new` text.
    pub fn new(old: &str, new: &str, config: DiffLayoutConfig) -> Self {
        let line_diff = diff_lines_with_algorithm(old, new, config.context_lines, config.algorithm);
        let old_lines = parse_lines(old);
        let new_lines = parse_lines(new);

        let mut layout = Self {
            old_lines,
            new_lines,
            line_diff,
            config,
            collapsed: Vec::new(),
            next_collapsed_id: 0,
        };
        layout.reset_collapsed();
        layout
    }

    /// Returns the underlying [`LineDiff`].
    pub fn line_diff(&self) -> &LineDiff {
        &self.line_diff
    }

    /// Returns the context-grouped hunks (matching [`HunkHeader::hunk_index`]).
    pub fn hunks(&self) -> &[DiffHunk] {
        &self.line_diff.hunks
    }

    /// Returns the currently collapsed unchanged regions.
    pub fn collapsed_regions(&self) -> &[CollapsedRegion] {
        &self.collapsed
    }

    /// Returns the layout configuration.
    pub fn config(&self) -> DiffLayoutConfig {
        self.config
    }

    /// Expands an entire collapsed region identified by `id`.
    /// Returns `true` if the region existed and was expanded.
    pub fn expand_collapsed(&mut self, id: CollapsedId) -> bool {
        if let Some(pos) = self.collapsed.iter().position(|r| r.id == id) {
            self.collapsed.remove(pos);
            true
        } else {
            false
        }
    }

    /// Expands up to `line_count` lines from the top of the collapsed region `id`.
    /// Returns `true` if any lines were expanded.
    pub fn expand_collapsed_top(&mut self, id: CollapsedId, line_count: usize) -> bool {
        if line_count == 0 {
            return false;
        }
        let Some(region) = self.collapsed.iter().find(|r| r.id == id) else {
            return false;
        };
        let end = region
            .old_range
            .start
            .saturating_add(line_count)
            .min(region.old_range.end);
        let range = region.old_range.start..end;
        self.expand_range(range)
    }

    /// Expands up to `line_count` lines from the bottom of the collapsed region `id`.
    /// Returns `true` if any lines were expanded.
    pub fn expand_collapsed_bottom(&mut self, id: CollapsedId, line_count: usize) -> bool {
        if line_count == 0 {
            return false;
        }
        let Some(region) = self.collapsed.iter().find(|r| r.id == id) else {
            return false;
        };
        let start = region
            .old_range
            .end
            .saturating_sub(line_count)
            .max(region.old_range.start);
        let range = start..region.old_range.end;
        self.expand_range(range)
    }

    /// Expands any collapsed lines overlapping `old_range` (0-based line indices in `old`).
    ///
    /// Partially overlapping collapsed regions are shrunk or split into remaining
    /// collapsed sub-regions. Returns `true` if any collapsed region changed.
    pub fn expand_range(&mut self, old_range: Range<usize>) -> bool {
        if old_range.is_empty() {
            return false;
        }

        let mut changed = false;
        let mut updated = Vec::with_capacity(self.collapsed.len());

        for region in std::mem::take(&mut self.collapsed) {
            if region.old_range.end <= old_range.start || region.old_range.start >= old_range.end {
                updated.push(region);
                continue;
            }

            changed = true;
            // Left remainder before `old_range.start`.
            if region.old_range.start < old_range.start {
                let len = old_range.start - region.old_range.start;
                let id = self.alloc_collapsed_id();
                updated.push(CollapsedRegion {
                    id,
                    old_range: region.old_range.start..old_range.start,
                    new_range: region.new_range.start..(region.new_range.start + len),
                });
            }
            // Right remainder after `old_range.end`.
            if old_range.end < region.old_range.end {
                let offset = old_range.end - region.old_range.start;
                let id = self.alloc_collapsed_id();
                updated.push(CollapsedRegion {
                    id,
                    old_range: old_range.end..region.old_range.end,
                    new_range: (region.new_range.start + offset)..region.new_range.end,
                });
            }
        }

        self.collapsed = updated;
        changed
    }

    /// Expands all collapsed unchanged regions.
    pub fn expand_all(&mut self) {
        self.collapsed.clear();
    }

    /// Re-collapses all unchanged regions outside the hunks' configured context lines.
    pub fn collapse_all(&mut self) {
        self.reset_collapsed();
    }

    fn alloc_collapsed_id(&mut self) -> CollapsedId {
        let id = CollapsedId(self.next_collapsed_id);
        self.next_collapsed_id += 1;
        id
    }

    fn reset_collapsed(&mut self) {
        self.collapsed.clear();
        let old_len = self.old_lines.len();
        let new_len = self.new_lines.len();

        if self.line_diff.hunks.is_empty() {
            if old_len > 0 {
                let id = self.alloc_collapsed_id();
                self.collapsed.push(CollapsedRegion {
                    id,
                    old_range: 0..old_len,
                    new_range: 0..new_len,
                });
            }
            return;
        }

        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;

        for hunk in &self.line_diff.hunks {
            if old_cursor < hunk.old_range.start {
                let id = CollapsedId(self.next_collapsed_id);
                self.next_collapsed_id += 1;
                self.collapsed.push(CollapsedRegion {
                    id,
                    old_range: old_cursor..hunk.old_range.start,
                    new_range: new_cursor..hunk.new_range.start,
                });
            }
            old_cursor = hunk.old_range.end;
            new_cursor = hunk.new_range.end;
        }

        if old_cursor < old_len {
            let id = CollapsedId(self.next_collapsed_id);
            self.next_collapsed_id += 1;
            self.collapsed.push(CollapsedRegion {
                id,
                old_range: old_cursor..old_len,
                new_range: new_cursor..new_len,
            });
        }
    }

    /// Generates the flat row list for Unified diff rendering.
    pub fn unified_rows(&self) -> Vec<UnifiedRow> {
        let mut rows = Vec::new();
        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;

        for hunk in &self.line_diff.hunks {
            if old_cursor < hunk.old_range.start {
                self.emit_unified_gap(
                    &mut rows,
                    old_cursor..hunk.old_range.start,
                    new_cursor..hunk.new_range.start,
                );
            }

            rows.push(UnifiedRow::HunkHeader(HunkHeader {
                hunk_index: hunk.index,
                old_range: hunk.old_range.clone(),
                new_range: hunk.new_range.clone(),
                header_text: hunk.header(),
            }));

            let mut h_old = hunk.old_range.start;
            let mut h_new = hunk.new_range.start;

            for change in &hunk.changes {
                while h_old < change.old_range.start {
                    let line = &self.old_lines[h_old];
                    rows.push(UnifiedRow::Line(UnifiedLineRow {
                        hunk_index: Some(hunk.index),
                        old_line_no: Some(h_old + 1),
                        new_line_no: Some(h_new + 1),
                        kind: DiffLineKind::Context,
                        text: line.text.clone(),
                        word_ranges: Vec::new(),
                        missing_newline: line.missing_newline,
                    }));
                    h_old += 1;
                    h_new += 1;
                }

                let old_count = change.old_range.len();
                let new_count = change.new_range.len();
                let paired = old_count.min(new_count);

                let word_diffs: Vec<_> = if self.config.word_diff && paired > 0 {
                    (0..paired)
                        .map(|i| {
                            word_diff(
                                &self.old_lines[change.old_range.start + i].text,
                                &self.new_lines[change.new_range.start + i].text,
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                };

                for i in 0..old_count {
                    let idx = change.old_range.start + i;
                    let line = &self.old_lines[idx];
                    let word_ranges = word_diffs
                        .get(i)
                        .map(|w| w.old_ranges.clone())
                        .unwrap_or_default();
                    rows.push(UnifiedRow::Line(UnifiedLineRow {
                        hunk_index: Some(hunk.index),
                        old_line_no: Some(idx + 1),
                        new_line_no: None,
                        kind: DiffLineKind::Removed,
                        text: line.text.clone(),
                        word_ranges,
                        missing_newline: line.missing_newline,
                    }));
                }

                for i in 0..new_count {
                    let idx = change.new_range.start + i;
                    let line = &self.new_lines[idx];
                    let word_ranges = word_diffs
                        .get(i)
                        .map(|w| w.new_ranges.clone())
                        .unwrap_or_default();
                    rows.push(UnifiedRow::Line(UnifiedLineRow {
                        hunk_index: Some(hunk.index),
                        old_line_no: None,
                        new_line_no: Some(idx + 1),
                        kind: DiffLineKind::Added,
                        text: line.text.clone(),
                        word_ranges,
                        missing_newline: line.missing_newline,
                    }));
                }

                h_old = change.old_range.end;
                h_new = change.new_range.end;
            }

            while h_old < hunk.old_range.end {
                let line = &self.old_lines[h_old];
                rows.push(UnifiedRow::Line(UnifiedLineRow {
                    hunk_index: Some(hunk.index),
                    old_line_no: Some(h_old + 1),
                    new_line_no: Some(h_new + 1),
                    kind: DiffLineKind::Context,
                    text: line.text.clone(),
                    word_ranges: Vec::new(),
                    missing_newline: line.missing_newline,
                }));
                h_old += 1;
                h_new += 1;
            }

            old_cursor = hunk.old_range.end;
            new_cursor = hunk.new_range.end;
        }

        if old_cursor < self.old_lines.len() {
            self.emit_unified_gap(
                &mut rows,
                old_cursor..self.old_lines.len(),
                new_cursor..self.new_lines.len(),
            );
        }

        rows
    }

    fn emit_unified_gap(
        &self,
        rows: &mut Vec<UnifiedRow>,
        old_gap: Range<usize>,
        new_gap: Range<usize>,
    ) {
        let mut cur_old = old_gap.start;
        let mut cur_new = new_gap.start;

        for region in &self.collapsed {
            if region.old_range.end <= old_gap.start {
                continue;
            }
            if region.old_range.start >= old_gap.end {
                break;
            }

            while cur_old < region.old_range.start {
                let line = &self.old_lines[cur_old];
                rows.push(UnifiedRow::Line(UnifiedLineRow {
                    hunk_index: None,
                    old_line_no: Some(cur_old + 1),
                    new_line_no: Some(cur_new + 1),
                    kind: DiffLineKind::Context,
                    text: line.text.clone(),
                    word_ranges: Vec::new(),
                    missing_newline: line.missing_newline,
                }));
                cur_old += 1;
                cur_new += 1;
            }

            rows.push(UnifiedRow::Collapsed(region.clone()));
            cur_old = region.old_range.end;
            cur_new = region.new_range.end;
        }

        while cur_old < old_gap.end {
            let line = &self.old_lines[cur_old];
            rows.push(UnifiedRow::Line(UnifiedLineRow {
                hunk_index: None,
                old_line_no: Some(cur_old + 1),
                new_line_no: Some(cur_new + 1),
                kind: DiffLineKind::Context,
                text: line.text.clone(),
                word_ranges: Vec::new(),
                missing_newline: line.missing_newline,
            }));
            cur_old += 1;
            cur_new += 1;
        }
    }

    /// Generates the flat row list for Side-by-Side diff rendering.
    pub fn side_by_side_rows(&self) -> Vec<SideBySideRow> {
        let mut rows = Vec::new();
        let mut old_cursor = 0usize;
        let mut new_cursor = 0usize;

        for hunk in &self.line_diff.hunks {
            if old_cursor < hunk.old_range.start {
                self.emit_sbs_gap(
                    &mut rows,
                    old_cursor..hunk.old_range.start,
                    new_cursor..hunk.new_range.start,
                );
            }

            rows.push(SideBySideRow::HunkHeader(HunkHeader {
                hunk_index: hunk.index,
                old_range: hunk.old_range.clone(),
                new_range: hunk.new_range.clone(),
                header_text: hunk.header(),
            }));

            let mut h_old = hunk.old_range.start;
            let mut h_new = hunk.new_range.start;

            for change in &hunk.changes {
                while h_old < change.old_range.start {
                    rows.push(SideBySideRow::Line(self.make_sbs_context_row(
                        Some(hunk.index),
                        h_old,
                        h_new,
                    )));
                    h_old += 1;
                    h_new += 1;
                }

                let old_count = change.old_range.len();
                let new_count = change.new_range.len();
                let paired = old_count.min(new_count);
                let total = old_count.max(new_count);

                for i in 0..total {
                    if i < paired {
                        let old_idx = change.old_range.start + i;
                        let new_idx = change.new_range.start + i;
                        let old_line = &self.old_lines[old_idx];
                        let new_line = &self.new_lines[new_idx];
                        let wd = if self.config.word_diff {
                            word_diff(&old_line.text, &new_line.text)
                        } else {
                            Default::default()
                        };
                        rows.push(SideBySideRow::Line(SideBySideLineRow {
                            hunk_index: Some(hunk.index),
                            kind: DiffLineKind::Modified,
                            left: Some(DiffLine {
                                line_no: old_idx + 1,
                                text: old_line.text.clone(),
                                kind: DiffLineKind::Modified,
                                word_ranges: wd.old_ranges,
                                missing_newline: old_line.missing_newline,
                            }),
                            right: Some(DiffLine {
                                line_no: new_idx + 1,
                                text: new_line.text.clone(),
                                kind: DiffLineKind::Modified,
                                word_ranges: wd.new_ranges,
                                missing_newline: new_line.missing_newline,
                            }),
                        }));
                    } else if i < old_count {
                        let old_idx = change.old_range.start + i;
                        let old_line = &self.old_lines[old_idx];
                        rows.push(SideBySideRow::Line(SideBySideLineRow {
                            hunk_index: Some(hunk.index),
                            kind: DiffLineKind::Removed,
                            left: Some(DiffLine {
                                line_no: old_idx + 1,
                                text: old_line.text.clone(),
                                kind: DiffLineKind::Removed,
                                word_ranges: Vec::new(),
                                missing_newline: old_line.missing_newline,
                            }),
                            right: None,
                        }));
                    } else {
                        let new_idx = change.new_range.start + i;
                        let new_line = &self.new_lines[new_idx];
                        rows.push(SideBySideRow::Line(SideBySideLineRow {
                            hunk_index: Some(hunk.index),
                            kind: DiffLineKind::Added,
                            left: None,
                            right: Some(DiffLine {
                                line_no: new_idx + 1,
                                text: new_line.text.clone(),
                                kind: DiffLineKind::Added,
                                word_ranges: Vec::new(),
                                missing_newline: new_line.missing_newline,
                            }),
                        }));
                    }
                }

                h_old = change.old_range.end;
                h_new = change.new_range.end;
            }

            while h_old < hunk.old_range.end {
                rows.push(SideBySideRow::Line(self.make_sbs_context_row(
                    Some(hunk.index),
                    h_old,
                    h_new,
                )));
                h_old += 1;
                h_new += 1;
            }

            old_cursor = hunk.old_range.end;
            new_cursor = hunk.new_range.end;
        }

        if old_cursor < self.old_lines.len() {
            self.emit_sbs_gap(
                &mut rows,
                old_cursor..self.old_lines.len(),
                new_cursor..self.new_lines.len(),
            );
        }

        rows
    }

    fn make_sbs_context_row(
        &self,
        hunk_index: Option<usize>,
        old_idx: usize,
        new_idx: usize,
    ) -> SideBySideLineRow {
        let old_line = &self.old_lines[old_idx];
        let new_line = &self.new_lines[new_idx];
        SideBySideLineRow {
            hunk_index,
            kind: DiffLineKind::Context,
            left: Some(DiffLine {
                line_no: old_idx + 1,
                text: old_line.text.clone(),
                kind: DiffLineKind::Context,
                word_ranges: Vec::new(),
                missing_newline: old_line.missing_newline,
            }),
            right: Some(DiffLine {
                line_no: new_idx + 1,
                text: new_line.text.clone(),
                kind: DiffLineKind::Context,
                word_ranges: Vec::new(),
                missing_newline: new_line.missing_newline,
            }),
        }
    }

    fn emit_sbs_gap(
        &self,
        rows: &mut Vec<SideBySideRow>,
        old_gap: Range<usize>,
        new_gap: Range<usize>,
    ) {
        let mut cur_old = old_gap.start;
        let mut cur_new = new_gap.start;

        for region in &self.collapsed {
            if region.old_range.end <= old_gap.start {
                continue;
            }
            if region.old_range.start >= old_gap.end {
                break;
            }

            while cur_old < region.old_range.start {
                rows.push(SideBySideRow::Line(
                    self.make_sbs_context_row(None, cur_old, cur_new),
                ));
                cur_old += 1;
                cur_new += 1;
            }

            rows.push(SideBySideRow::Collapsed(region.clone()));
            cur_old = region.old_range.end;
            cur_new = region.new_range.end;
        }

        while cur_old < old_gap.end {
            rows.push(SideBySideRow::Line(
                self.make_sbs_context_row(None, cur_old, cur_new),
            ));
            cur_old += 1;
            cur_new += 1;
        }
    }
}

/// Convenience helper: builds Unified diff rows without retaining a [`DiffLayout`].
pub fn build_unified_rows(old: &str, new: &str, config: DiffLayoutConfig) -> Vec<UnifiedRow> {
    DiffLayout::new(old, new, config).unified_rows()
}

/// Convenience helper: builds Side-by-Side diff rows without retaining a [`DiffLayout`].
pub fn build_side_by_side_rows(
    old: &str,
    new: &str,
    config: DiffLayoutConfig,
) -> Vec<SideBySideRow> {
    DiffLayout::new(old, new, config).side_by_side_rows()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn side_by_side_pairs_modified_and_inserts_filler_rows() {
        let old = "a\nfoo(bar)\nold_extra\nz\n";
        let new = "a\nfoo(baz)\nz\n";

        let rows = build_side_by_side_rows(old, new, DiffLayoutConfig::default());
        assert!(matches!(rows[0], SideBySideRow::HunkHeader(_)));

        // Line 1: context "a"
        match &rows[1] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Context);
                assert_eq!(r.left.as_ref().unwrap().line_no, 1);
                assert_eq!(r.right.as_ref().unwrap().line_no, 1);
            }
            other => panic!("expected context row, got {other:?}"),
        }

        // Line 2: modified "foo(bar)" -> "foo(baz)" with word ranges
        match &rows[2] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Modified);
                let l = r.left.as_ref().unwrap();
                let rt = r.right.as_ref().unwrap();
                assert_eq!(l.line_no, 2);
                assert_eq!(rt.line_no, 2);
                assert_eq!(l.word_ranges, vec![4..7]);
                assert_eq!(rt.word_ranges, vec![4..7]);
            }
            other => panic!("expected modified row, got {other:?}"),
        }

        // Line 3: excess removed line -> filler (`None`) on right side
        match &rows[3] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Removed);
                assert_eq!(r.left.as_ref().unwrap().text, "old_extra");
                assert_eq!(r.left.as_ref().unwrap().line_no, 3);
                assert!(r.right.is_none());
            }
            other => panic!("expected removed filler row, got {other:?}"),
        }

        // Line 4: context "z"
        match &rows[4] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Context);
                assert_eq!(r.left.as_ref().unwrap().line_no, 4);
                assert_eq!(r.right.as_ref().unwrap().line_no, 3);
            }
            other => panic!("expected trailing context row, got {other:?}"),
        }
    }

    #[test]
    fn side_by_side_filler_on_left_for_excess_additions() {
        let old = "one\n";
        let new = "ONE\ntwo\nthree\n";
        let rows = build_side_by_side_rows(old, new, DiffLayoutConfig::default());
        // Header + 1 modified + 2 added with left=None
        assert_eq!(rows.len(), 4);
        match &rows[1] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Modified);
                assert!(r.left.is_some() && r.right.is_some());
            }
            other => panic!("unexpected {other:?}"),
        }
        for idx in [2, 3] {
            match &rows[idx] {
                SideBySideRow::Line(r) => {
                    assert_eq!(r.kind, DiffLineKind::Added);
                    assert!(r.left.is_none());
                    assert!(r.right.is_some());
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn collapsed_regions_expand_by_id_and_partial_range() {
        // 30 lines, modify line 10 (idx 9) and line 25 (idx 24), context = 3.
        // Hunk 0: 6..13 (lines 7..13). Leading collapsed: 0..6 (6 lines).
        // Middle collapsed: 13..21 (8 lines).
        // Hunk 1: 21..28 (lines 22..28). Trailing collapsed: 28..30 (2 lines).
        let old: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let new: String = (1..=30)
            .map(|i| match i {
                10 => "LINE 10\n".to_string(),
                25 => "LINE 25\n".to_string(),
                _ => format!("line {i}\n"),
            })
            .collect();

        let mut layout = DiffLayout::new(&old, &new, DiffLayoutConfig::default());
        assert_eq!(layout.collapsed_regions().len(), 3);
        assert_eq!(layout.collapsed_regions()[0].old_range, 0..6);
        assert_eq!(layout.collapsed_regions()[1].old_range, 13..21);
        assert_eq!(layout.collapsed_regions()[2].old_range, 28..30);

        let middle_id = layout.collapsed_regions()[1].id;
        // Partially expand 3 lines from the top of the middle collapsed region (13..16).
        assert!(layout.expand_collapsed_top(middle_id, 3));
        assert_eq!(layout.collapsed_regions().len(), 3);
        assert_eq!(layout.collapsed_regions()[1].old_range, 16..21);

        // Expand the middle of the remaining 16..21 (17..19) -> splits into 16..17 and 19..21.
        assert!(layout.expand_range(17..19));
        assert_eq!(layout.collapsed_regions().len(), 4);
        assert_eq!(layout.collapsed_regions()[1].old_range, 16..17);
        assert_eq!(layout.collapsed_regions()[2].old_range, 19..21);

        // Expand leading collapsed region by id.
        let leading_id = layout.collapsed_regions()[0].id;
        assert!(layout.expand_collapsed(leading_id));
        let sbs = layout.side_by_side_rows();
        // First row should now be line 1 context instead of Collapsed.
        match &sbs[0] {
            SideBySideRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Context);
                assert_eq!(r.hunk_index, None);
                assert_eq!(r.left.as_ref().unwrap().line_no, 1);
            }
            other => panic!("expected expanded line 1, got {other:?}"),
        }

        // Expand all -> no Collapsed rows left in either mode.
        layout.expand_all();
        assert!(
            !layout
                .unified_rows()
                .iter()
                .any(|r| matches!(r, UnifiedRow::Collapsed(_)))
        );
        assert!(
            !layout
                .side_by_side_rows()
                .iter()
                .any(|r| matches!(r, SideBySideRow::Collapsed(_)))
        );

        // Re-collapse restores 3 collapsed regions.
        layout.collapse_all();
        assert_eq!(layout.collapsed_regions().len(), 3);
    }

    #[test]
    fn unified_view_preserves_word_ranges_and_line_numbers() {
        let old = "ctx\nlet a = 1;\nctx2\n";
        let new = "ctx\nlet a = 2;\nctx2\n";
        let rows = build_unified_rows(old, new, DiffLayoutConfig::default());
        assert_eq!(rows.len(), 5); // header + ctx + removed + added + ctx2

        match &rows[2] {
            UnifiedRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Removed);
                assert_eq!(r.old_line_no, Some(2));
                assert_eq!(r.new_line_no, None);
                assert_eq!(&r.text[r.word_ranges[0].clone()], "1");
            }
            other => panic!("unexpected {other:?}"),
        }
        match &rows[3] {
            UnifiedRow::Line(r) => {
                assert_eq!(r.kind, DiffLineKind::Added);
                assert_eq!(r.old_line_no, None);
                assert_eq!(r.new_line_no, Some(2));
                assert_eq!(&r.text[r.word_ranges[0].clone()], "2");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn empty_and_identical_files_handled_gracefully() {
        let empty = DiffLayout::new("", "", DiffLayoutConfig::default());
        assert!(empty.unified_rows().is_empty());
        assert!(empty.side_by_side_rows().is_empty());

        let mut same = DiffLayout::new("a\nb\n", "a\nb\n", DiffLayoutConfig::default());
        assert_eq!(same.collapsed_regions().len(), 1);
        assert_eq!(same.side_by_side_rows().len(), 1);
        same.expand_all();
        assert_eq!(same.side_by_side_rows().len(), 2);
    }
}
