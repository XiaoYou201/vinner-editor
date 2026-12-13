use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

/// Default number of context lines shown around changes (matches `git diff -U3`).
pub const DEFAULT_CONTEXT_LINES: usize = 3;

/// Line diff algorithm selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffAlgorithm {
    /// Histogram diff (patience-based; best readability and performance on source code).
    #[default]
    Histogram,
    /// Linear-space Myers diff with heuristics.
    Myers,
}

impl From<DiffAlgorithm> for Algorithm {
    fn from(value: DiffAlgorithm) -> Self {
        match value {
            DiffAlgorithm::Histogram => Algorithm::Histogram,
            DiffAlgorithm::Myers => Algorithm::Myers,
        }
    }
}

/// A minimal contiguous changed block between `old` and `new` (0-based line indices).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRange {
    /// 0-based half-open line range removed/replaced in `old`.
    pub old_range: Range<usize>,
    /// 0-based half-open line range added/replacing in `new`.
    pub new_range: Range<usize>,
}

impl ChangeRange {
    /// Returns `true` if this change only inserts lines into `new`.
    pub fn is_pure_insertion(&self) -> bool {
        self.old_range.is_empty() && !self.new_range.is_empty()
    }

    /// Returns `true` if this change only deletes lines from `old`.
    pub fn is_pure_deletion(&self) -> bool {
        !self.old_range.is_empty() && self.new_range.is_empty()
    }

    /// Returns `true` if this change replaces one or more lines in `old` with lines in `new`.
    pub fn is_modification(&self) -> bool {
        !self.old_range.is_empty() && !self.new_range.is_empty()
    }
}

/// A context-grouped hunk containing one or more [`ChangeRange`]s.
///
/// Adjacent raw changes separated by at most `2 * context_lines` unchanged lines are
/// merged into a single hunk, matching `git diff -U<context_lines>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    /// 0-based index of this hunk within [`LineDiff::hunks`].
    pub index: usize,
    /// 0-based half-open line range in `old` including surrounding context.
    pub old_range: Range<usize>,
    /// 0-based half-open line range in `new` including surrounding context.
    pub new_range: Range<usize>,
    /// Raw contiguous changes enclosed by this hunk, in ascending order.
    pub changes: Vec<ChangeRange>,
}

impl DiffHunk {
    /// Formats a standard unified diff hunk header (`@@ -a,b +c,d @@`).
    pub fn header(&self) -> String {
        format_hunk_header(
            self.old_range.start,
            self.old_range.len(),
            self.new_range.start,
            self.new_range.len(),
        )
    }
}

/// Result of computing a line-level diff between two texts or byte buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineDiff {
    /// Total number of lines in `old`.
    pub old_line_count: usize,
    /// Total number of lines in `new`.
    pub new_line_count: usize,
    /// Number of context lines used to group [`Self::hunks`].
    pub context_lines: usize,
    /// Minimal contiguous changes without context grouping.
    pub changes: Vec<ChangeRange>,
    /// Context-grouped hunks (merged when unchanged gap `<= 2 * context_lines`).
    pub hunks: Vec<DiffHunk>,
}

impl LineDiff {
    /// Returns `true` if `old` and `new` have no line differences.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// Formats a unified diff hunk header `@@ -old_start,old_len +new_start,new_len @@`
/// from 0-based starting line indices and line counts.
///
/// Follows standard unified diff conventions: when `len == 0`, the start number is the
/// 0-based index (0 for start of file, or the 1-based line number immediately preceding
/// the empty range); when `len > 0`, the start number is 1-based (`start + 1`).
pub fn format_hunk_header(
    old_start_zero: usize,
    old_len: usize,
    new_start_zero: usize,
    new_len: usize,
) -> String {
    let old_display_start = if old_len == 0 {
        old_start_zero
    } else {
        old_start_zero + 1
    };
    let new_display_start = if new_len == 0 {
        new_start_zero
    } else {
        new_start_zero + 1
    };
    format!(
        "@@ -{},{} +{},{} @@",
        old_display_start, old_len, new_display_start, new_len
    )
}

/// Splits raw bytes into lines strictly on `\n`, keeping line terminators (`\n` or `\r\n`)
/// attached to each line. Matches `imara-diff`'s `byte_lines` tokenization exactly.
pub fn split_lines_bytes(data: &[u8]) -> Vec<&[u8]> {
    imara_diff::sources::byte_lines(data).collect()
}

/// Splits a UTF-8 string into lines strictly on `\n`, keeping line terminators (`\n` or `\r\n`)
/// attached to each line. Matches `imara-diff`'s `lines` tokenization exactly.
pub fn split_lines_str(data: &str) -> Vec<&str> {
    imara_diff::sources::lines(data).collect()
}

/// Computes a line diff between two UTF-8 strings using [`DiffAlgorithm::Histogram`].
pub fn diff_lines(old: &str, new: &str, context_lines: usize) -> LineDiff {
    diff_lines_with_algorithm(old, new, context_lines, DiffAlgorithm::Histogram)
}

/// Computes a line diff between two UTF-8 strings with the specified algorithm.
pub fn diff_lines_with_algorithm(
    old: &str,
    new: &str,
    context_lines: usize,
    algorithm: DiffAlgorithm,
) -> LineDiff {
    diff_bytes_with_algorithm(old.as_bytes(), new.as_bytes(), context_lines, algorithm)
}

/// Computes a line diff between two byte slices using [`DiffAlgorithm::Histogram`].
///
/// Line endings (`\r\n` vs `\n`) and missing trailing newlines at EOF are preserved and
/// detected as differences.
pub fn diff_bytes(old: &[u8], new: &[u8], context_lines: usize) -> LineDiff {
    diff_bytes_with_algorithm(old, new, context_lines, DiffAlgorithm::Histogram)
}

/// Computes a line diff between two byte slices with the specified algorithm.
pub fn diff_bytes_with_algorithm(
    old: &[u8],
    new: &[u8],
    context_lines: usize,
    algorithm: DiffAlgorithm,
) -> LineDiff {
    let input = InternedInput::new(old, new);
    let old_line_count = input.before.len();
    let new_line_count = input.after.len();

    if old == new {
        return LineDiff {
            old_line_count,
            new_line_count,
            context_lines,
            changes: Vec::new(),
            hunks: Vec::new(),
        };
    }

    let mut diff = Diff::compute(algorithm.into(), &input);
    diff.postprocess_lines(&input);

    let changes: Vec<ChangeRange> = diff
        .hunks()
        .map(|h| ChangeRange {
            old_range: (h.before.start as usize)..(h.before.end as usize),
            new_range: (h.after.start as usize)..(h.after.end as usize),
        })
        .collect();

    let hunks = group_changes_into_hunks(&changes, old_line_count, new_line_count, context_lines);

    LineDiff {
        old_line_count,
        new_line_count,
        context_lines,
        changes,
        hunks,
    }
}

/// Groups minimal contiguous [`ChangeRange`]s into context-padded [`DiffHunk`]s.
pub(crate) fn group_changes_into_hunks(
    changes: &[ChangeRange],
    old_line_count: usize,
    new_line_count: usize,
    context_lines: usize,
) -> Vec<DiffHunk> {
    if changes.is_empty() {
        return Vec::new();
    }

    let max_gap = context_lines.saturating_mul(2);
    let mut hunks = Vec::new();
    let mut group_start = 0usize;

    while group_start < changes.len() {
        let mut group_end = group_start + 1;
        while group_end < changes.len() {
            let prev = &changes[group_end - 1];
            let next = &changes[group_end];
            let gap = next.old_range.start.saturating_sub(prev.old_range.end);
            if gap <= max_gap {
                group_end += 1;
            } else {
                break;
            }
        }

        let first = &changes[group_start];
        let last = &changes[group_end - 1];

        let old_start = first.old_range.start.saturating_sub(context_lines);
        let new_start = first.new_range.start.saturating_sub(context_lines);
        let old_end = last
            .old_range
            .end
            .saturating_add(context_lines)
            .min(old_line_count);
        let new_end = last
            .new_range
            .end
            .saturating_add(context_lines)
            .min(new_line_count);

        hunks.push(DiffHunk {
            index: hunks.len(),
            old_range: old_start..old_end,
            new_range: new_start..new_end,
            changes: changes[group_start..group_end].to_vec(),
        });

        group_start = group_end;
    }

    hunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_inputs_produce_no_hunks() {
        let d = diff_lines("a\nb\nc\n", "a\nb\nc\n", 3);
        assert!(d.is_empty());
        assert_eq!(d.old_line_count, 3);
        assert_eq!(d.new_line_count, 3);
        assert!(d.hunks.is_empty());
    }

    #[test]
    fn merges_nearby_changes_and_splits_distant_changes() {
        // 20 lines: change line 2 (idx 1), line 6 (idx 5 -> gap 3 <= 6, merges),
        // and line 18 (idx 17 -> gap 11 > 6, separate hunk).
        let old: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let new: String = (1..=20)
            .map(|i| match i {
                2 => "LINE 2\n".to_string(),
                6 => "LINE 6\n".to_string(),
                18 => "LINE 18\n".to_string(),
                _ => format!("line {i}\n"),
            })
            .collect();

        let d = diff_lines(&old, &new, 3);
        assert_eq!(d.changes.len(), 3);
        assert_eq!(d.hunks.len(), 2);

        assert_eq!(d.hunks[0].index, 0);
        assert_eq!(d.hunks[0].old_range, 0..9);
        assert_eq!(d.hunks[0].new_range, 0..9);
        assert_eq!(d.hunks[0].changes.len(), 2);

        assert_eq!(d.hunks[1].index, 1);
        assert_eq!(d.hunks[1].old_range, 14..20);
        assert_eq!(d.hunks[1].new_range, 14..20);
        assert_eq!(d.hunks[1].changes.len(), 1);
    }

    #[test]
    fn gap_equal_to_double_context_merges() {
        // Change idx 0 and idx 7 -> gap is 6 == 2 * 3 -> merges into 1 hunk.
        let old: String = (0..12).map(|i| format!("l{i}\n")).collect();
        let new: String = (0..12)
            .map(|i| {
                if i == 0 || i == 7 {
                    format!("X{i}\n")
                } else {
                    format!("l{i}\n")
                }
            })
            .collect();

        let d = diff_lines(&old, &new, 3);
        assert_eq!(d.hunks.len(), 1);
        assert_eq!(d.hunks[0].old_range, 0..11);

        // Change idx 0 and idx 8 -> gap is 7 > 2 * 3 -> 2 separate hunks with 1 collapsed line between.
        let new2: String = (0..12)
            .map(|i| {
                if i == 0 || i == 8 {
                    format!("X{i}\n")
                } else {
                    format!("l{i}\n")
                }
            })
            .collect();

        let d2 = diff_lines(&old, &new2, 3);
        assert_eq!(d2.hunks.len(), 2);
        assert_eq!(d2.hunks[0].old_range, 0..4);
        assert_eq!(d2.hunks[1].old_range, 5..12);
    }

    #[test]
    fn zero_context_keeps_changes_separate() {
        let old = "a\nb\nc\nd\n";
        let new = "A\nb\nC\nd\n";
        let d = diff_lines(old, new, 0);
        assert_eq!(d.hunks.len(), 2);
        assert_eq!(d.hunks[0].old_range, 0..1);
        assert_eq!(d.hunks[0].header(), "@@ -1,1 +1,1 @@");
        assert_eq!(d.hunks[1].old_range, 2..3);
        assert_eq!(d.hunks[1].header(), "@@ -3,1 +3,1 @@");
    }

    #[test]
    fn header_format_handles_empty_ranges() {
        assert_eq!(format_hunk_header(0, 0, 0, 2), "@@ -0,0 +1,2 @@");
        assert_eq!(format_hunk_header(0, 2, 0, 0), "@@ -1,2 +0,0 @@");
        assert_eq!(format_hunk_header(3, 0, 3, 1), "@@ -3,0 +4,1 @@");
        assert_eq!(format_hunk_header(3, 1, 3, 0), "@@ -4,1 +3,0 @@");
    }

    #[test]
    fn detects_missing_eof_newline_and_crlf() {
        let d_eof = diff_bytes(b"a\nb", b"a\nb\n", 3);
        assert_eq!(d_eof.changes.len(), 1);
        assert_eq!(d_eof.changes[0].old_range, 1..2);
        assert_eq!(d_eof.changes[0].new_range, 1..2);

        let d_crlf = diff_bytes(b"a\r\nb\r\n", b"a\r\nB\r\n", 3);
        assert_eq!(d_crlf.changes.len(), 1);
        assert_eq!(d_crlf.changes[0].old_range, 1..2);
        assert_eq!(d_crlf.changes[0].new_range, 1..2);
    }
}
