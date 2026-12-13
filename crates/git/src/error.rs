use std::path::PathBuf;

use thiserror::Error;

/// Errors returned by `vinner-git` operations.
#[derive(Debug, Error)]
pub enum GitError {
    /// The `git` executable could not be found.
    #[error("git binary not found")]
    GitNotFound,

    /// The given path is not inside a git worktree / repository.
    #[error("not a git repository: {path}")]
    NotARepository { path: PathBuf },

    /// A `git` subprocess exited with a non-zero status.
    ///
    /// `stdout` and `stderr` are preserved verbatim so callers can display git and
    /// hook output directly to the user.
    #[error("git command `{command}` failed (exit code {exit_code:?}): {stderr}")]
    CommandFailed {
        command: String,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
    },

    /// A streaming `git` command was cancelled via [`crate::CancelHandle`].
    #[error("git command `{command}` was cancelled")]
    Cancelled { command: String },

    /// Failed to parse structured output from `git`.
    #[error("failed to parse git output ({context}): {message}")]
    ParseError { context: String, message: String },

    /// Caller passed an invalid argument (e.g. out-of-range hunk index or unsafe ref name).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Underlying filesystem or process I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A file version is too large to load into memory for diffing, blame, or hunk staging.
    #[error("`{path}` is too large to load ({}; limit {})", human_bytes(*size), human_bytes(*limit))]
    FileTooLarge { path: String, size: u64, limit: u64 },
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

impl GitError {
    /// Returns the verbatim stderr output if this error is [`GitError::CommandFailed`].
    pub fn stderr(&self) -> Option<&str> {
        match self {
            GitError::CommandFailed { stderr, .. } => Some(stderr.as_str()),
            _ => None,
        }
    }

    /// Returns the verbatim stdout output if this error is [`GitError::CommandFailed`].
    pub fn stdout(&self) -> Option<&str> {
        match self {
            GitError::CommandFailed { stdout, .. } => Some(stdout.as_str()),
            _ => None,
        }
    }
}
