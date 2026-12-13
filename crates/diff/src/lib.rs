//! UI-agnostic diff engine for `vinner-editor`.
//!
//! Provides fast line-level diffing (`imara-diff`), intra-line word-level diffing
//! (`similar`), virtualizable Unified and Side-by-Side row layouts with expandable
//! collapsed regions, and editor gutter diff markers.

pub mod gutter;
pub mod layout;
pub mod line_diff;
pub mod word_diff;

pub use gutter::{GutterMarker, compute_gutter_markers, compute_gutter_markers_bytes};
pub use layout::{
    CollapsedId, CollapsedRegion, DiffLayout, DiffLayoutConfig, DiffLine, DiffLineKind, HunkHeader,
    SideBySideLineRow, SideBySideRow, UnifiedLineRow, UnifiedRow, build_side_by_side_rows,
    build_unified_rows,
};
pub use line_diff::{
    ChangeRange, DEFAULT_CONTEXT_LINES, DiffAlgorithm, DiffHunk, LineDiff, diff_bytes,
    diff_bytes_with_algorithm, diff_lines, diff_lines_with_algorithm, format_hunk_header,
    split_lines_bytes, split_lines_str,
};
pub use word_diff::{
    DEFAULT_MAX_WORD_DIFF_BYTES, WordDiffRanges, word_diff, word_diff_with_max_bytes,
};
