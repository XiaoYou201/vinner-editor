use std::collections::HashMap;
use std::ops::Range;

use crate::error::GitError;

const ZERO_OID_40: &str = "0000000000000000000000000000000000000000";
const ZERO_OID_64: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Commit metadata attached to blamed lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameCommit {
    /// Full commit OID (all zeroes for uncommitted worktree edits).
    pub oid: String,
    /// Author name.
    pub author: String,
    /// Author email (angle brackets stripped).
    pub author_mail: String,
    /// Author timestamp in Unix epoch seconds.
    pub author_time: i64,
    /// Author timezone offset (e.g. `"+0800"`).
    pub author_tz: String,
    /// Commit summary line.
    pub summary: String,
    /// `true` if the line belongs to uncommitted local edits.
    pub is_uncommitted: bool,
    /// `true` if git marked this commit as a blame boundary commit.
    pub is_boundary: bool,
}

/// Blame attribution for a single line in the blamed file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameLine {
    /// 1-based line number in the blamed file.
    pub final_line: usize,
    /// 1-based line number in the originating commit.
    pub orig_line: usize,
    /// Full commit OID.
    pub commit_oid: String,
    /// Author name.
    pub author: String,
    /// Author timestamp in Unix epoch seconds.
    pub author_time: i64,
    /// Commit summary line.
    pub summary: String,
    /// Line text without trailing `\r\n` or `\n`.
    pub content: String,
}

/// Contiguous run of lines attributed to the same commit (useful for gutter blame annotations).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameGroup {
    /// 0-based half-open line index range in the blamed file.
    pub line_range: Range<usize>,
    /// Commit metadata shared by all lines in [`Self::line_range`].
    pub commit: BlameCommit,
}

/// Parsed output of `git blame --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BlameResult {
    /// Per-line blame entries (index `i` is 1-based line `i + 1`).
    pub lines: Vec<BlameLine>,
    /// Contiguous same-commit line groups covering `0..lines.len()`.
    pub groups: Vec<BlameGroup>,
}

/// Parses raw bytes from `git blame --porcelain`.
pub fn parse_blame_porcelain(bytes: &[u8]) -> Result<BlameResult, GitError> {
    if bytes.is_empty() {
        return Ok(BlameResult::default());
    }

    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let raw_lines: Vec<&[u8]> = trimmed.split(|&b| b == b'\n').collect();

    let mut commits: HashMap<String, BlameCommit> = HashMap::new();
    let mut lines: Vec<BlameLine> = Vec::new();
    let mut i = 0usize;

    while i < raw_lines.len() {
        let header_line = String::from_utf8_lossy(raw_lines[i]);
        let mut parts = header_line.split_whitespace();
        let oid = parts
            .next()
            .ok_or_else(|| GitError::ParseError {
                context: "blame --porcelain".into(),
                message: format!("empty header line at index {i}"),
            })?
            .to_string();
        let orig_line: usize = parts
            .next()
            .ok_or_else(|| GitError::ParseError {
                context: "blame --porcelain".into(),
                message: format!("missing orig_line in `{header_line}`"),
            })?
            .parse()
            .map_err(|e| GitError::ParseError {
                context: "blame --porcelain".into(),
                message: format!("invalid orig_line in `{header_line}`: {e}"),
            })?;
        let final_line: usize = parts
            .next()
            .ok_or_else(|| GitError::ParseError {
                context: "blame --porcelain".into(),
                message: format!("missing final_line in `{header_line}`"),
            })?
            .parse()
            .map_err(|e| GitError::ParseError {
                context: "blame --porcelain".into(),
                message: format!("invalid final_line in `{header_line}`: {e}"),
            })?;
        i += 1;

        let entry = commits.entry(oid.clone()).or_insert_with(|| BlameCommit {
            is_uncommitted: oid == ZERO_OID_40 || oid == ZERO_OID_64,
            oid: oid.clone(),
            author: String::new(),
            author_mail: String::new(),
            author_time: 0,
            author_tz: String::new(),
            summary: String::new(),
            is_boundary: false,
        });

        let mut content: Option<String> = None;
        while i < raw_lines.len() {
            let line_bytes = raw_lines[i];
            i += 1;
            if let Some(rest) = line_bytes.strip_prefix(b"\t") {
                let without_cr = rest.strip_suffix(b"\r").unwrap_or(rest);
                content = Some(String::from_utf8_lossy(without_cr).into_owned());
                break;
            }
            let meta = String::from_utf8_lossy(line_bytes);
            if let Some(val) = meta.strip_prefix("author ") {
                entry.author = val.to_string();
            } else if let Some(val) = meta.strip_prefix("author-mail ") {
                entry.author_mail = val
                    .strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                    .unwrap_or(val)
                    .to_string();
            } else if let Some(val) = meta.strip_prefix("author-time ") {
                entry.author_time = val.parse::<i64>().map_err(|e| GitError::ParseError {
                    context: "blame author-time".into(),
                    message: format!("invalid author-time `{val}`: {e}"),
                })?;
            } else if let Some(val) = meta.strip_prefix("author-tz ") {
                entry.author_tz = val.to_string();
            } else if let Some(val) = meta.strip_prefix("summary ") {
                entry.summary = val.to_string();
            } else if meta == "boundary" {
                entry.is_boundary = true;
            }
        }

        let content = content.ok_or_else(|| GitError::ParseError {
            context: "blame --porcelain".into(),
            message: format!("missing content line for commit `{oid}` line {final_line}"),
        })?;

        let commit = &commits[&oid];
        lines.push(BlameLine {
            final_line,
            orig_line,
            commit_oid: commit.oid.clone(),
            author: commit.author.clone(),
            author_time: commit.author_time,
            summary: commit.summary.clone(),
            content,
        });
    }

    let mut groups: Vec<BlameGroup> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if let Some(last) = groups.last_mut()
            && last.commit.oid == line.commit_oid
        {
            last.line_range.end = idx + 1;
            continue;
        }
        let commit = commits[&line.commit_oid].clone();
        groups.push(BlameGroup {
            line_range: idx..(idx + 1),
            commit,
        });
    }

    Ok(BlameResult { lines, groups })
}
