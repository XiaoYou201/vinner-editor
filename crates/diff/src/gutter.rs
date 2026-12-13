use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput};

/// A git-gutter decoration marker for an editor buffer compared against a base version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GutterMarker {
    /// 0-based half-open line range in `current` that was purely inserted.
    Added { lines: Range<usize> },
    /// 0-based half-open line range in `current` that replaced lines from `base`.
    Modified { lines: Range<usize> },
    /// Boundary marker for lines purely deleted from `base` with no replacement lines
    /// in `current`.
    ///
    /// - `after_line`: `None` if lines were deleted before line 0 (top of file), or
    ///   `Some(idx)` (0-based) if lines were deleted immediately after line `idx`.
    /// - `boundary_index`: 0-based insertion slot (`0..=current_line_count`), equal to
    ///   `after_line.map_or(0, |i| i + 1)`.
    /// - `deleted_line_count`: number of lines deleted from `base` at this boundary.
    Deleted {
        after_line: Option<usize>,
        boundary_index: usize,
        deleted_line_count: usize,
    },
}

/// Computes editor gutter markers comparing `base` (e.g. index blob) against `current`
/// (live editor buffer).
///
/// Designed to be recomputed frequently on debounced edits: identical inputs short-circuit
/// immediately, and diffs run via `imara-diff`'s Histogram algorithm.
pub fn compute_gutter_markers(base: &str, current: &str) -> Vec<GutterMarker> {
    compute_gutter_markers_bytes(base.as_bytes(), current.as_bytes())
}

/// Byte-slice variant of [`compute_gutter_markers`].
pub fn compute_gutter_markers_bytes(base: &[u8], current: &[u8]) -> Vec<GutterMarker> {
    if base == current {
        return Vec::new();
    }

    let input = InternedInput::new(base, current);
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_lines(&input);

    let mut markers = Vec::new();
    for hunk in diff.hunks() {
        let old_len = (hunk.before.end - hunk.before.start) as usize;
        let new_start = hunk.after.start as usize;
        let new_end = hunk.after.end as usize;

        match (old_len == 0, new_start == new_end) {
            (true, false) => markers.push(GutterMarker::Added {
                lines: new_start..new_end,
            }),
            (false, false) => markers.push(GutterMarker::Modified {
                lines: new_start..new_end,
            }),
            (false, true) => markers.push(GutterMarker::Deleted {
                after_line: new_start.checked_sub(1),
                boundary_index: new_start,
                deleted_line_count: old_len,
            }),
            (true, true) => {}
        }
    }

    markers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_text_has_no_markers() {
        assert!(compute_gutter_markers("a\nb\nc\n", "a\nb\nc\n").is_empty());
    }

    #[test]
    fn added_modified_and_deleted_boundaries() {
        let base = "del_top\nkeep1\nold_mod\nkeep2\ndel_mid1\ndel_mid2\nkeep3\ndel_end\n";
        let current = "keep1\nnew_mod_a\nnew_mod_b\nkeep2\nkeep3\nadded_end\n";

        let markers = compute_gutter_markers(base, current);
        assert_eq!(
            markers,
            vec![
                // Deleted before line 0 ("del_top")
                GutterMarker::Deleted {
                    after_line: None,
                    boundary_index: 0,
                    deleted_line_count: 1,
                },
                // Modified lines 1..3 ("old_mod" -> "new_mod_a", "new_mod_b")
                GutterMarker::Modified { lines: 1..3 },
                // Deleted 2 lines between line 3 ("keep2") and line 4 ("keep3")
                GutterMarker::Deleted {
                    after_line: Some(3),
                    boundary_index: 4,
                    deleted_line_count: 2,
                },
                // "del_end" replaced by "added_end" at line 5..6
                GutterMarker::Modified { lines: 5..6 },
            ]
        );
    }

    #[test]
    fn pure_insertion_and_pure_deletion_at_eof() {
        let base = "a\nb\nc\n";
        let inserted = "a\nx\ny\nb\nc\n";
        assert_eq!(
            compute_gutter_markers(base, inserted),
            vec![GutterMarker::Added { lines: 1..3 }]
        );

        let deleted_eof = "a\nb\n";
        assert_eq!(
            compute_gutter_markers(base, deleted_eof),
            vec![GutterMarker::Deleted {
                after_line: Some(1),
                boundary_index: 2,
                deleted_line_count: 1,
            }]
        );
    }

    #[test]
    fn empty_base_or_empty_current() {
        assert_eq!(
            compute_gutter_markers("", "a\nb\n"),
            vec![GutterMarker::Added { lines: 0..2 }]
        );
        assert_eq!(
            compute_gutter_markers("a\nb\n", ""),
            vec![GutterMarker::Deleted {
                after_line: None,
                boundary_index: 0,
                deleted_line_count: 2,
            }]
        );
    }
}
