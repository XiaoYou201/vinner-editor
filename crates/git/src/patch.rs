use vinner_diff::{DEFAULT_CONTEXT_LINES, LineDiff, diff_bytes, format_hunk_header, split_lines_bytes};

use crate::error::GitError;

/// Target application direction when computing hunk line-number offsets for partial patches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PatchDirection {
    /// Patch will be applied forward to `old` (e.g. `git apply --cached` to stage hunks
    /// from worktree into index). Hunk `old_start` matches `old` verbatim, and `new_start`
    /// tracks the cumulative delta of selected hunks only.
    #[default]
    Forward,
    /// Patch will be applied in reverse to `new` (e.g. `git apply --cached -R` to unstage
    /// hunks from index, or `git apply -R` to discard hunks from worktree). Hunk `new_start`
    /// matches `new` verbatim, and `old_start` tracks the reverse cumulative delta of
    /// selected hunks only.
    Reverse,
}

/// File header type for a generated unified patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilePatchKind {
    /// Existing file modified in place (`--- a/<path>`, `+++ b/<path>`).
    #[default]
    Modified,
    /// Newly created file (`new file mode <mode>`, `--- /dev/null`, `+++ b/<path>`).
    NewFile { mode: u32 },
    /// Deleted file (`deleted file mode <mode>`, `--- a/<path>`, `+++ /dev/null`).
    DeletedFile { mode: u32 },
}

/// Options controlling unified patch construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchOptions {
    /// Number of context lines around changes (default: 3).
    pub context_lines: usize,
    /// Forward (`apply`) vs Reverse (`apply -R`) coordinate calculation.
    pub direction: PatchDirection,
    /// Modified, newly created, or deleted file header mode.
    pub kind: FilePatchKind,
}

impl Default for PatchOptions {
    fn default() -> Self {
        Self {
            context_lines: DEFAULT_CONTEXT_LINES,
            direction: PatchDirection::Forward,
            kind: FilePatchKind::Modified,
        }
    }
}

/// Builds a valid byte-exact unified diff patch containing only the selected hunks
/// (`hunk_indices`, 0-based into [`vinner_diff::LineDiff::hunks`]).
///
/// Operates directly on raw bytes to preserve CRLF (`\r\n`), LF (`\n`), and files without
/// a trailing newline (`\ No newline at end of file`).
pub fn build_hunk_patch(
    path: &str,
    old: &[u8],
    new: &[u8],
    hunk_indices: &[usize],
    options: PatchOptions,
) -> Result<Vec<u8>, GitError> {
    let diff = diff_bytes(old, new, options.context_lines);
    build_patch_from_diff(path, old, new, &diff, hunk_indices, options)
}

/// Builds a valid byte-exact unified diff patch from a precomputed [`LineDiff`].
///
/// Selected `hunk_indices` are validated, sorted, and deduplicated automatically.
pub fn build_patch_from_diff(
    path: &str,
    old: &[u8],
    new: &[u8],
    diff: &LineDiff,
    hunk_indices: &[usize],
    options: PatchOptions,
) -> Result<Vec<u8>, GitError> {
    if path.is_empty() || path.contains('\0') {
        return Err(GitError::InvalidArgument(format!(
            "invalid patch path: {path:?}"
        )));
    }

    // Handle empty new/deleted files (0 hunks, header-only git patch).
    if diff.hunks.is_empty() {
        return match options.kind {
            FilePatchKind::NewFile { mode } if old.is_empty() && new.is_empty() => {
                let mut out = Vec::new();
                write_file_header(&mut out, path, FilePatchKind::NewFile { mode }, false);
                Ok(out)
            }
            FilePatchKind::DeletedFile { mode } if old.is_empty() && new.is_empty() => {
                let mut out = Vec::new();
                write_file_header(&mut out, path, FilePatchKind::DeletedFile { mode }, false);
                Ok(out)
            }
            _ => Err(GitError::InvalidArgument(
                "no hunks available to build patch".into(),
            )),
        };
    }

    if hunk_indices.is_empty() {
        return Err(GitError::InvalidArgument(
            "at least one hunk index must be selected".into(),
        ));
    }

    let mut selected = hunk_indices.to_vec();
    selected.sort_unstable();
    selected.dedup();

    for &idx in &selected {
        if idx >= diff.hunks.len() {
            return Err(GitError::InvalidArgument(format!(
                "hunk index {idx} out of range (diff has {} hunk(s))",
                diff.hunks.len()
            )));
        }
    }

    let old_lines = split_lines_bytes(old);
    let new_lines = split_lines_bytes(new);

    let mut out = Vec::new();
    write_file_header(&mut out, path, options.kind, true);

    let mut running_delta: isize = 0;

    for idx in selected {
        let hunk = &diff.hunks[idx];
        let old_len = hunk.old_range.len();
        let new_len = hunk.new_range.len();

        let (old_start_zero, new_start_zero) = match options.direction {
            PatchDirection::Forward => {
                let old_s = hunk.old_range.start;
                let new_s = (old_s as isize + running_delta).max(0) as usize;
                running_delta += new_len as isize - old_len as isize;
                (old_s, new_s)
            }
            PatchDirection::Reverse => {
                let new_s = hunk.new_range.start;
                let old_s = (new_s as isize + running_delta).max(0) as usize;
                running_delta += old_len as isize - new_len as isize;
                (old_s, new_s)
            }
        };

        let header = format_hunk_header(old_start_zero, old_len, new_start_zero, new_len);
        out.extend_from_slice(header.as_bytes());
        out.push(b'\n');

        let mut old_cursor = hunk.old_range.start;
        for change in &hunk.changes {
            while old_cursor < change.old_range.start {
                write_patch_line(&mut out, b' ', old_lines[old_cursor]);
                old_cursor += 1;
            }
            for i in change.old_range.clone() {
                write_patch_line(&mut out, b'-', old_lines[i]);
            }
            for i in change.new_range.clone() {
                write_patch_line(&mut out, b'+', new_lines[i]);
            }
            old_cursor = change.old_range.end;
        }
        while old_cursor < hunk.old_range.end {
            write_patch_line(&mut out, b' ', old_lines[old_cursor]);
            old_cursor += 1;
        }
    }

    Ok(out)
}

fn write_file_header(out: &mut Vec<u8>, path: &str, kind: FilePatchKind, include_markers: bool) {
    let a_path = format_git_path("a/", path);
    let b_path = format_git_path("b/", path);

    out.extend_from_slice(b"diff --git ");
    out.extend_from_slice(a_path.as_bytes());
    out.push(b' ');
    out.extend_from_slice(b_path.as_bytes());
    out.push(b'\n');

    match kind {
        FilePatchKind::Modified => {
            if include_markers {
                out.extend_from_slice(b"--- ");
                out.extend_from_slice(a_path.as_bytes());
                out.push(b'\n');
                out.extend_from_slice(b"+++ ");
                out.extend_from_slice(b_path.as_bytes());
                out.push(b'\n');
            }
        }
        FilePatchKind::NewFile { mode } => {
            out.extend_from_slice(format!("new file mode {mode:06o}\n").as_bytes());
            if include_markers {
                out.extend_from_slice(b"--- /dev/null\n");
                out.extend_from_slice(b"+++ ");
                out.extend_from_slice(b_path.as_bytes());
                out.push(b'\n');
            }
        }
        FilePatchKind::DeletedFile { mode } => {
            out.extend_from_slice(format!("deleted file mode {mode:06o}\n").as_bytes());
            if include_markers {
                out.extend_from_slice(b"--- ");
                out.extend_from_slice(a_path.as_bytes());
                out.push(b'\n');
                out.extend_from_slice(b"+++ /dev/null\n");
            }
        }
    }
}

fn write_patch_line(out: &mut Vec<u8>, prefix: u8, line: &[u8]) {
    out.push(prefix);
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.extend_from_slice(b"\n\\ No newline at end of file\n");
    }
}

/// Formats a git diff path (`a/<path>` or `b/<path>`), applying git's C-style quoting
/// when the path contains characters that require escaping (`"`, `\`, tabs, control chars,
/// or trailing whitespace).
fn format_git_path(prefix: &str, path: &str) -> String {
    let needs_quoting = path.bytes().any(|b| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\')
        || path.ends_with(' ');
    if !needs_quoting {
        return format!("{prefix}{path}");
    }
    let mut quoted = String::with_capacity(prefix.len() + path.len() + 4);
    quoted.push('"');
    quoted.push_str(prefix);
    for b in path.bytes() {
        match b {
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            0x00..=0x1f | 0x7f => quoted.push_str(&format!("\\{b:03o}")),
            _ => quoted.push(b as char),
        }
    }
    quoted.push('"');
    quoted
}
