use crate::error::GitError;
use crate::status::FileChangeKind;

/// Default page size for commit log queries (aligned with plan memory targets).
pub const DEFAULT_LOG_PAGE_SIZE: usize = 200;

/// Format passed to `git log -z --format=...` (8 NUL-separated fields per commit).
pub(crate) const LOG_FORMAT: &str = "%H%x00%h%x00%P%x00%an%x00%ae%x00%at%x00%s%x00%b";

/// Query options for [`crate::GitRepo::log`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogOptions {
    /// Number of commits to skip (`--skip`).
    pub skip: usize,
    /// Maximum number of commits to return in this page (default: 200).
    pub limit: usize,
    /// Starting revision/ref (defaults to `HEAD` when `None`).
    pub rev: Option<String>,
    /// Optional repo-relative file path to filter history.
    pub path: Option<String>,
    /// Follow file renames (`--follow`) when [`Self::path`] is set (default: `true`).
    pub follow: bool,
}

impl Default for LogOptions {
    fn default() -> Self {
        Self {
            skip: 0,
            limit: DEFAULT_LOG_PAGE_SIZE,
            rev: None,
            path: None,
            follow: true,
        }
    }
}

impl LogOptions {
    /// Creates options for a paged repository log starting at `skip` with page size `limit`.
    pub fn paged(skip: usize, limit: usize) -> Self {
        Self {
            skip,
            limit,
            ..Self::default()
        }
    }

    /// Creates options for file history with `--follow` enabled.
    pub fn for_file(path: impl Into<String>, skip: usize, limit: usize) -> Self {
        Self {
            skip,
            limit,
            rev: None,
            path: Some(path.into()),
            follow: true,
        }
    }
}

/// Summary metadata for a single commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitSummary {
    /// Full commit OID.
    pub oid: String,
    /// Abbreviated commit OID.
    pub short_oid: String,
    /// Parent commit OIDs (empty for root commits, >=2 for merges).
    pub parents: Vec<String>,
    /// Author name (`%an`).
    pub author_name: String,
    /// Author email (`%ae`).
    pub author_email: String,
    /// Author timestamp in Unix epoch seconds (`%at`).
    pub timestamp: i64,
    /// First line of commit message (`%s`).
    pub subject: String,
    /// Remaining commit message body (`%b`).
    pub body: String,
}

impl CommitSummary {
    /// Returns `true` if this commit has no parents (root commit).
    pub fn is_root(&self) -> bool {
        self.parents.is_empty()
    }

    /// Returns `true` if this commit has two or more parents (merge commit).
    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

/// A single page of commit log entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPage {
    pub commits: Vec<CommitSummary>,
    pub skip: usize,
    pub limit: usize,
    /// `true` if additional commits exist beyond `skip + commits.len()`.
    pub has_more: bool,
}

/// A file modified by a commit (relative to its first parent, or empty tree for root commits).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFileChange {
    pub status: FileChangeKind,
    /// Repo-relative path in the commit.
    pub path: String,
    /// Original path prior to rename/copy, if applicable.
    pub orig_path: Option<String>,
    /// Similarity score (0..=100) for renames and copies, if reported.
    pub score: Option<u8>,
}

/// Detailed commit view combining metadata and changed files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDetail {
    pub summary: CommitSummary,
    pub files: Vec<CommitFileChange>,
}

/// Parses raw bytes produced by `git log -z --format=<LOG_FORMAT>`.
pub fn parse_log_z(bytes: &[u8]) -> Result<Vec<CommitSummary>, GitError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let fields: Vec<&[u8]> = trimmed.split(|&b| b == 0).collect();
    if !fields.len().is_multiple_of(8) {
        return Err(GitError::ParseError {
            context: "git log -z".into(),
            message: format!("expected multiple of 8 NUL fields, got {}", fields.len()),
        });
    }

    let mut commits = Vec::with_capacity(fields.len() / 8);
    for chunk in fields.as_chunks::<8>().0 {
        let oid = String::from_utf8_lossy(chunk[0]).into_owned();
        let short_oid = String::from_utf8_lossy(chunk[1]).into_owned();
        let parents_raw = String::from_utf8_lossy(chunk[2]);
        let parents = parents_raw
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        let author_name = String::from_utf8_lossy(chunk[3]).into_owned();
        let author_email = String::from_utf8_lossy(chunk[4]).into_owned();
        let ts_str = String::from_utf8_lossy(chunk[5]);
        let timestamp = ts_str.parse::<i64>().map_err(|e| GitError::ParseError {
            context: "git log timestamp".into(),
            message: format!("invalid timestamp `{ts_str}`: {e}"),
        })?;
        let subject = String::from_utf8_lossy(chunk[6]).into_owned();
        let body = String::from_utf8_lossy(chunk[7])
            .trim_end_matches(['\r', '\n'])
            .to_string();

        commits.push(CommitSummary {
            oid,
            short_oid,
            parents,
            author_name,
            author_email,
            timestamp,
            subject,
            body,
        });
    }

    Ok(commits)
}

/// Parses raw bytes produced by `git diff-tree --no-commit-id -r -z --name-status -M ...`.
pub fn parse_diff_tree_name_status_z(bytes: &[u8]) -> Result<Vec<CommitFileChange>, GitError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }

    let trimmed = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let mut tokens = trimmed.split(|&b| b == 0);
    let mut changes = Vec::new();

    while let Some(status_bytes) = tokens.next() {
        if status_bytes.is_empty() {
            continue;
        }
        let status_str = String::from_utf8_lossy(status_bytes);
        let first = status_str.as_bytes()[0];
        match first {
            b'R' | b'C' => {
                let kind = if first == b'R' {
                    FileChangeKind::Renamed
                } else {
                    FileChangeKind::Copied
                };
                let score = status_str[1..].parse::<u8>().ok();
                let orig = tokens.next().ok_or_else(|| GitError::ParseError {
                    context: "diff-tree --name-status -z".into(),
                    message: format!("missing original path after `{status_str}`"),
                })?;
                let new_path = tokens.next().ok_or_else(|| GitError::ParseError {
                    context: "diff-tree --name-status -z".into(),
                    message: format!("missing destination path after `{status_str}`"),
                })?;
                changes.push(CommitFileChange {
                    status: kind,
                    path: String::from_utf8_lossy(new_path).into_owned(),
                    orig_path: Some(String::from_utf8_lossy(orig).into_owned()),
                    score,
                });
            }
            b'A' | b'M' | b'D' | b'T' | b'U' | b'X' | b'B' => {
                let kind = match first {
                    b'A' => FileChangeKind::Added,
                    b'D' => FileChangeKind::Deleted,
                    b'T' => FileChangeKind::TypeChanged,
                    _ => FileChangeKind::Modified,
                };
                let path_bytes = tokens.next().ok_or_else(|| GitError::ParseError {
                    context: "diff-tree --name-status -z".into(),
                    message: format!("missing path after `{status_str}`"),
                })?;
                changes.push(CommitFileChange {
                    status: kind,
                    path: String::from_utf8_lossy(path_bytes).into_owned(),
                    orig_path: None,
                    score: None,
                });
            }
            _ => {
                return Err(GitError::ParseError {
                    context: "diff-tree --name-status -z".into(),
                    message: format!("unexpected status token `{status_str}`"),
                });
            }
        }
    }

    Ok(changes)
}
