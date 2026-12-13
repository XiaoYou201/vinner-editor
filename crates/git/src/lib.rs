//! UI-agnostic git CLI backend for `vinner-editor`.
//!
//! Uses the system `git` binary with a synchronous, thread-safe API (`GitRepo` is
//! `Clone + Send + Sync`) designed to be invoked from background tasks.

pub mod blame;
pub mod blob;
pub mod error;
pub mod log;
pub mod ops;
pub mod patch;
pub mod runner;
pub mod status;

use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use vinner_diff::{DiffLayout, DiffLayoutConfig, GutterMarker, compute_gutter_markers_bytes, diff_bytes};

pub use blame::{BlameCommit, BlameGroup, BlameLine, BlameResult, parse_blame_porcelain};
pub use blob::{BlobObject, is_binary};
pub use error::GitError;
pub use log::{
    CommitDetail, CommitFileChange, CommitSummary, DEFAULT_LOG_PAGE_SIZE, LogOptions, LogPage,
    parse_diff_tree_name_status_z, parse_log_z,
};
pub use ops::{
    BranchEntry, BranchKind, CommitOptions, CommitResult, FetchOptions, PushOptions, SyncOutput,
    parse_branches_for_each_ref,
};
pub use patch::{
    FilePatchKind, PatchDirection, PatchOptions, build_hunk_patch, build_patch_from_diff,
};
pub use runner::{
    CancelHandle, CommandOutput, GitConfig, check_git_available, check_git_available_with_config,
};
pub use status::{
    BranchInfo, ConflictKind, EntryKind, FileChangeKind, RepoStatus, StatusEntry,
    parse_status_porcelain_v2_z,
};

/// Largest file version (in bytes) loaded into memory for diffs, blame, and hunk staging.
/// Bigger files return [`GitError::FileTooLarge`] instead of being read.
pub const MAX_DIFF_FILE_BYTES: u64 = 20 * 1024 * 1024;

use crate::blob::BlobReader;
use crate::log::LOG_FORMAT;
use crate::ops::{FOR_EACH_REF_FORMAT, validate_ref_arg};
use crate::runner::{GitRunner, StreamLock};

/// Pair of raw byte contents representing the "before" (`old`) and "after" (`new`) sides
/// of a file diff (e.g. index vs worktree, HEAD vs index, or parent vs commit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDiffBlobs {
    pub old: Option<Vec<u8>>,
    pub new: Option<Vec<u8>>,
}

impl FileDiffBlobs {
    /// Returns `true` if either side appears to be binary.
    pub fn is_binary(&self) -> bool {
        self.old.as_deref().is_some_and(is_binary) || self.new.as_deref().is_some_and(is_binary)
    }

    /// Decodes both sides as lossy UTF-8 strings (missing side becomes `""`).
    pub fn to_lossy_utf8(&self) -> (String, String) {
        let old = self
            .old
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let new = self
            .new
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        (old, new)
    }

    /// Builds a [`DiffLayout`] from the two sides (decoding UTF-8 lossily).
    pub fn into_layout(&self, config: DiffLayoutConfig) -> DiffLayout {
        let (old, new) = self.to_lossy_utf8();
        DiffLayout::new(&old, &new, config)
    }
}

struct GitRepoInner {
    runner: GitRunner,
    blobs: BlobReader,
}

/// Thread-safe handle to a discovered Git repository worktree.
///
/// Cheaply `Clone`able (backed by an `Arc`). Read operations run concurrently with
/// `GIT_OPTIONAL_LOCKS=0`; local write operations are serialized per repository to avoid
/// `index.lock` races; blob reads reuse a lazy-started persistent `git cat-file --batch`
/// process.
#[derive(Clone)]
pub struct GitRepo {
    inner: Arc<GitRepoInner>,
}

impl std::fmt::Debug for GitRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRepo")
            .field("worktree_root", &self.worktree_root())
            .field("git_dir", &self.git_dir())
            .finish()
    }
}

impl GitRepo {
    /// Discovers and opens the Git repository containing `path` using the default `git` binary.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, GitError> {
        Self::open_with_config(path, GitConfig::default())
    }

    /// Discovers and opens the Git repository containing `path` with custom [`GitConfig`].
    pub fn open_with_config(path: impl AsRef<Path>, config: GitConfig) -> Result<Self, GitError> {
        let runner = GitRunner::discover(path.as_ref(), config)?;
        let blobs = BlobReader::new(runner.clone());
        Ok(Self {
            inner: Arc::new(GitRepoInner { runner, blobs }),
        })
    }

    /// Absolute path to the repository worktree root (`--show-toplevel`).
    pub fn worktree_root(&self) -> &Path {
        self.inner.runner.worktree_root()
    }

    /// Absolute path to the repository `.git` directory (`--git-dir`).
    pub fn git_dir(&self) -> &Path {
        self.inner.runner.git_dir()
    }

    /// Returns the configuration used by this repository handle.
    pub fn config(&self) -> &GitConfig {
        self.inner.runner.config()
    }

    // -------------------------------------------------------------------------
    // Status
    // -------------------------------------------------------------------------

    /// Queries full repository status (`git status --porcelain=v2 -z --branch --untracked-files=all`).
    pub fn status(&self) -> Result<RepoStatus, GitError> {
        let output = self.inner.runner.run_read([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
        ])?;
        parse_status_porcelain_v2_z(&output.stdout)
    }

    // -------------------------------------------------------------------------
    // Log & Commit Detail
    // -------------------------------------------------------------------------

    /// Reads a page of commit history. Returns an empty [`LogPage`] on unborn branches
    /// (repositories with no commits yet).
    pub fn log(&self, options: &LogOptions) -> Result<LogPage, GitError> {
        let limit = options.limit;
        if limit == 0 {
            return Ok(LogPage {
                commits: Vec::new(),
                skip: options.skip,
                limit: 0,
                has_more: false,
            });
        }

        let mut args: Vec<String> = vec![
            "log".into(),
            "-z".into(),
            "--no-color".into(),
            format!("--format={LOG_FORMAT}"),
            format!("--skip={}", options.skip),
            format!("-n{}", limit.saturating_add(1)),
        ];

        if options.path.is_some() && options.follow {
            args.push("--follow".into());
        }
        if let Some(rev) = &options.rev {
            validate_ref_arg("rev", rev)?;
            args.push(rev.clone());
        }
        if let Some(path) = &options.path {
            args.push("--".into());
            args.push(path.clone());
        }

        let (code, output) = self.inner.runner.run_read_status(&args)?;
        if code != Some(0) {
            let stderr = output.stderr_string();
            if is_unborn_head_error(&stderr) && options.rev.is_none() {
                return Ok(LogPage {
                    commits: Vec::new(),
                    skip: options.skip,
                    limit,
                    has_more: false,
                });
            }
            return Err(GitError::CommandFailed {
                command: format!("git {}", args.join(" ")),
                exit_code: code,
                stdout: output.stdout_string(),
                stderr,
            });
        }

        let mut commits = parse_log_z(&output.stdout)?;
        let has_more = commits.len() > limit;
        if has_more {
            commits.truncate(limit);
        }

        Ok(LogPage {
            commits,
            skip: options.skip,
            limit,
            has_more,
        })
    }

    /// Convenience helper for paged file history with rename following (`--follow`).
    pub fn file_history(
        &self,
        path: &str,
        skip: usize,
        limit: usize,
    ) -> Result<LogPage, GitError> {
        self.log(&LogOptions::for_file(path, skip, limit))
    }

    /// Reads full metadata and changed files for `rev`.
    ///
    /// Root commits are diffed against the empty tree; merge commits are diffed against
    /// their first parent (`-m --first-parent`).
    pub fn commit_detail(&self, rev: &str) -> Result<CommitDetail, GitError> {
        validate_ref_arg("rev", rev)?;

        let log_out = self.inner.runner.run_read([
            "log",
            "-1",
            "-z",
            "--no-color",
            &format!("--format={LOG_FORMAT}"),
            rev,
        ])?;
        let mut summaries = parse_log_z(&log_out.stdout)?;
        let summary = summaries.pop().ok_or_else(|| GitError::ParseError {
            context: "commit_detail".into(),
            message: format!("no commit returned for `{rev}`"),
        })?;

        let diff_out = if let Some(first_parent) = summary.parents.first() {
            self.inner.runner.run_read([
                "diff-tree",
                "--no-commit-id",
                "-r",
                "-z",
                "--name-status",
                "-M",
                first_parent,
                &summary.oid,
            ])?
        } else {
            self.inner.runner.run_read([
                "diff-tree",
                "--no-commit-id",
                "-r",
                "-z",
                "--name-status",
                "-M",
                "--root",
                &summary.oid,
            ])?
        };
        let files = parse_diff_tree_name_status_z(&diff_out.stdout)?;

        Ok(CommitDetail { summary, files })
    }

    /// Reads the before/after blobs for a file changed in `detail` (handling root commits,
    /// first-parent merge diffs, renames, additions, and deletions).
    pub fn commit_file_blobs(
        &self,
        detail: &CommitDetail,
        file: &CommitFileChange,
    ) -> Result<FileDiffBlobs, GitError> {
        let old_spec = match detail.summary.parents.first() {
            Some(parent_oid) if file.status != FileChangeKind::Added => {
                validate_ref_arg("rev", parent_oid)?;
                let old_path = file.orig_path.as_deref().unwrap_or(&file.path);
                Some(format!("{parent_oid}:{old_path}"))
            }
            _ => None,
        };
        let new_spec = if file.status == FileChangeKind::Deleted {
            None
        } else {
            validate_ref_arg("rev", &detail.summary.oid)?;
            Some(format!("{}:{}", detail.summary.oid, file.path))
        };
        let specs: Vec<String> = old_spec.iter().chain(new_spec.iter()).cloned().collect();
        self.ensure_diffable(&file.path, &specs, false)?;

        let old = match &old_spec {
            Some(spec) => self.read_blob(spec)?,
            None => None,
        };
        let new = match &new_spec {
            Some(spec) => self.read_blob(spec)?,
            None => None,
        };
        Ok(FileDiffBlobs { old, new })
    }

    // -------------------------------------------------------------------------
    // Blobs (persistent `git cat-file --batch`) & Diff helpers
    // -------------------------------------------------------------------------

    /// Reads any git object via the persistent `git cat-file --batch` process.
    /// Returns `Ok(None)` if the object does not exist.
    pub fn read_object(&self, spec: &str) -> Result<Option<BlobObject>, GitError> {
        self.inner.blobs.read_object(spec)
    }

    /// Reads a raw blob via `git cat-file --batch`. Returns `Ok(None)` if missing or non-blob.
    pub fn read_blob(&self, spec: &str) -> Result<Option<Vec<u8>>, GitError> {
        self.inner.blobs.read_blob(spec)
    }

    /// Reads the blob for `path` at `HEAD` (`HEAD:<path>`).
    pub fn read_head_blob(&self, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        self.read_blob(&format!("HEAD:{path}"))
    }

    /// Reads the blob for `path` in the Git index (`:<path>`).
    pub fn read_index_blob(&self, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        self.read_blob(&format!(":{path}"))
    }

    /// Reads the blob for `path` at a specific conflict/index stage (`0..=3`, e.g. `:1:path`).
    pub fn read_index_stage_blob(&self, stage: u8, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        if stage > 3 {
            return Err(GitError::InvalidArgument(format!(
                "index stage must be 0..=3, got {stage}"
            )));
        }
        self.read_blob(&format!(":{stage}:{path}"))
    }

    /// Reads the blob for `path` at arbitrary revision `<rev>:<path>`.
    pub fn read_blob_at_rev(&self, rev: &str, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        validate_ref_arg("rev", rev)?;
        self.read_blob(&format!("{rev}:{path}"))
    }

    /// Size in bytes of the object named by `spec` (e.g. `HEAD:path`, `:path`), without reading it.
    /// Returns `Ok(None)` if the object does not exist.
    pub fn object_size(&self, spec: &str) -> Result<Option<u64>, GitError> {
        match self.inner.runner.run_read(["cat-file", "-s", spec]) {
            Ok(output) => String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .map(Some)
                .map_err(|e| GitError::ParseError {
                    context: format!("cat-file -s {spec}"),
                    message: format!("{e}"),
                }),
            Err(GitError::CommandFailed { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Fails with [`GitError::FileTooLarge`] if any existing version of `path` (Git object specs
    /// and/or the working-tree file) exceeds [`MAX_DIFF_FILE_BYTES`], before anything is read.
    fn ensure_diffable(&self, path: &str, specs: &[String], worktree: bool) -> Result<(), GitError> {
        let too_large = |size: u64| GitError::FileTooLarge {
            path: path.to_string(),
            size,
            limit: MAX_DIFF_FILE_BYTES,
        };
        if worktree
            && let Ok(meta) = fs::metadata(self.worktree_root().join(path))
            && meta.len() > MAX_DIFF_FILE_BYTES
        {
            return Err(too_large(meta.len()));
        }
        for spec in specs {
            if let Some(size) = self.object_size(spec)?
                && size > MAX_DIFF_FILE_BYTES
            {
                return Err(too_large(size));
            }
        }
        Ok(())
    }

    /// Reads raw bytes of a repo-relative `path` from the working tree on disk.
    /// Returns `Ok(None)` if the file does not exist.
    pub fn read_worktree_file(&self, path: &str) -> Result<Option<Vec<u8>>, GitError> {
        let full_path = self.worktree_root().join(path);
        match fs::read(&full_path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(GitError::Io(e)),
        }
    }

    /// Loads `(index, worktree)` blobs for diffing unstaged changes of `path`.
    pub fn worktree_vs_index_blobs(&self, path: &str) -> Result<FileDiffBlobs, GitError> {
        self.ensure_diffable(path, &[format!(":{path}")], true)?;
        let old = self.read_index_blob(path)?;
        let new = self.read_worktree_file(path)?;
        Ok(FileDiffBlobs { old, new })
    }

    /// Loads `(HEAD, index)` blobs for diffing staged changes of `path`.
    pub fn index_vs_head_blobs(&self, path: &str) -> Result<FileDiffBlobs, GitError> {
        self.ensure_diffable(path, &[format!("HEAD:{path}"), format!(":{path}")], false)?;
        let old = self.read_head_blob(path)?;
        let new = self.read_index_blob(path)?;
        Ok(FileDiffBlobs { old, new })
    }

    /// Like [`Self::index_vs_head_blobs`] for a staged rename: `HEAD:orig_path` vs `:path`.
    pub fn index_vs_head_rename_blobs(
        &self,
        orig_path: &str,
        path: &str,
    ) -> Result<FileDiffBlobs, GitError> {
        self.ensure_diffable(path, &[format!("HEAD:{orig_path}"), format!(":{path}")], false)?;
        let old = self.read_head_blob(orig_path)?;
        let new = self.read_index_blob(path)?;
        Ok(FileDiffBlobs { old, new })
    }

    /// Computes editor gutter markers for `current_text` against the index version of `path`.
    ///
    /// For untracked files (missing from index), `base` defaults to empty so all lines
    /// appear as [`GutterMarker::Added`].
    pub fn gutter_markers_against_index(
        &self,
        path: &str,
        current_text: &str,
    ) -> Result<Vec<GutterMarker>, GitError> {
        self.ensure_diffable(path, &[format!(":{path}")], false)?;
        let base = self.read_index_blob(path)?.unwrap_or_default();
        Ok(compute_gutter_markers_bytes(&base, current_text.as_bytes()))
    }

    // -------------------------------------------------------------------------
    // Hunk-level staging / unstaging / discarding (`patch.rs`)
    // -------------------------------------------------------------------------

    /// Stages a single hunk (`hunk_index`, 0-based) of `path` from worktree into the index.
    ///
    /// For untracked or deleted files (which consist of a single whole-file hunk `0`),
    /// falls back to file-level staging (`git add -- <path>`).
    pub fn stage_hunk(
        &self,
        path: &str,
        hunk_index: usize,
        context_lines: usize,
    ) -> Result<(), GitError> {
        self.stage_hunks(path, &[hunk_index], context_lines)
    }

    /// Stages one or more hunks of `path` from worktree into the index (`git apply --cached`).
    ///
    /// For untracked/new or deleted files, selecting hunk `[0]` falls back to file-level
    /// `git add -- <path>` so exact file modes and empty files are preserved.
    pub fn stage_hunks(
        &self,
        path: &str,
        hunk_indices: &[usize],
        context_lines: usize,
    ) -> Result<(), GitError> {
        if hunk_indices.is_empty() {
            return Err(GitError::InvalidArgument(
                "at least one hunk index must be selected".into(),
            ));
        }

        let guard = self.inner.runner.lock_write();
        self.inner.blobs.invalidate();
        self.ensure_diffable(path, &[format!(":{path}")], true)?;

        let index_bytes = self.inner.blobs.read_blob(&format!(":{path}"))?;
        let worktree_bytes = self.read_worktree_file(path)?;

        match (index_bytes, worktree_bytes) {
            (Some(old), Some(new)) => {
                let diff = diff_bytes(&old, &new, context_lines);
                let patch = build_patch_from_diff(
                    path,
                    &old,
                    &new,
                    &diff,
                    hunk_indices,
                    PatchOptions {
                        context_lines,
                        direction: PatchDirection::Forward,
                        kind: FilePatchKind::Modified,
                    },
                )?;
                let mut args = vec!["apply", "--cached", "--whitespace=nowarn"];
                if context_lines == 0 {
                    args.push("--unidiff-zero");
                }
                args.push("-");
                self.inner
                    .runner
                    .run_write_with_stdin_locked(&guard, args, &patch)?;
            }
            (None, Some(_)) | (Some(_), None) => {
                ensure_single_zero_hunk(hunk_indices)?;
                self.inner
                    .runner
                    .run_write_locked(&guard, ["add", "--", path])?;
            }
            (None, None) => {
                return Err(GitError::InvalidArgument(format!(
                    "path `{path}` does not exist in index or worktree"
                )));
            }
        }

        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Unstages a single hunk (`hunk_index`, 0-based) of `path` from the index (`git apply --cached -R`).
    ///
    /// For newly staged or deleted files, selecting hunk `0` falls back to file-level unstaging.
    pub fn unstage_hunk(
        &self,
        path: &str,
        hunk_index: usize,
        context_lines: usize,
    ) -> Result<(), GitError> {
        self.unstage_hunks(path, &[hunk_index], context_lines)
    }

    /// Unstages one or more hunks of `path` from the index (`git apply --cached -R`).
    pub fn unstage_hunks(
        &self,
        path: &str,
        hunk_indices: &[usize],
        context_lines: usize,
    ) -> Result<(), GitError> {
        if hunk_indices.is_empty() {
            return Err(GitError::InvalidArgument(
                "at least one hunk index must be selected".into(),
            ));
        }

        let guard = self.inner.runner.lock_write();
        self.inner.blobs.invalidate();
        self.ensure_diffable(path, &[format!("HEAD:{path}"), format!(":{path}")], false)?;

        let head_bytes = self.inner.blobs.read_blob(&format!("HEAD:{path}"))?;
        let index_bytes = self.inner.blobs.read_blob(&format!(":{path}"))?;

        match (head_bytes, index_bytes) {
            (Some(old), Some(new)) => {
                let diff = diff_bytes(&old, &new, context_lines);
                let patch = build_patch_from_diff(
                    path,
                    &old,
                    &new,
                    &diff,
                    hunk_indices,
                    PatchOptions {
                        context_lines,
                        direction: PatchDirection::Reverse,
                        kind: FilePatchKind::Modified,
                    },
                )?;
                let mut args = vec!["apply", "--cached", "-R", "--whitespace=nowarn"];
                if context_lines == 0 {
                    args.push("--unidiff-zero");
                }
                args.push("-");
                self.inner
                    .runner
                    .run_write_with_stdin_locked(&guard, args, &patch)?;
            }
            (None, Some(_)) => {
                ensure_single_zero_hunk(hunk_indices)?;
                if self.has_head()? {
                    self.inner
                        .runner
                        .run_write_locked(&guard, ["restore", "--staged", "--", path])?;
                } else {
                    self.inner
                        .runner
                        .run_write_locked(&guard, ["rm", "--cached", "--", path])?;
                }
            }
            (Some(_), None) => {
                ensure_single_zero_hunk(hunk_indices)?;
                self.inner
                    .runner
                    .run_write_locked(&guard, ["restore", "--staged", "--", path])?;
            }
            (None, None) => {
                return Err(GitError::InvalidArgument(format!(
                    "path `{path}` does not exist in HEAD or index"
                )));
            }
        }

        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Discards a single hunk (`hunk_index`, 0-based) of `path` from the worktree (`git apply -R`).
    ///
    /// Refuses untracked files (use [`Self::discard_file`] with `remove_if_untracked: true`).
    pub fn discard_hunk(
        &self,
        path: &str,
        hunk_index: usize,
        context_lines: usize,
    ) -> Result<(), GitError> {
        self.discard_hunks(path, &[hunk_index], context_lines)
    }

    /// Discards one or more hunks of `path` from the worktree (`git apply -R`).
    pub fn discard_hunks(
        &self,
        path: &str,
        hunk_indices: &[usize],
        context_lines: usize,
    ) -> Result<(), GitError> {
        if hunk_indices.is_empty() {
            return Err(GitError::InvalidArgument(
                "at least one hunk index must be selected".into(),
            ));
        }

        let guard = self.inner.runner.lock_write();
        self.inner.blobs.invalidate();
        self.ensure_diffable(path, &[format!(":{path}")], true)?;

        let index_bytes = self.inner.blobs.read_blob(&format!(":{path}"))?;
        let worktree_bytes = self.read_worktree_file(path)?;

        match (index_bytes, worktree_bytes) {
            (Some(old), Some(new)) => {
                let diff = diff_bytes(&old, &new, context_lines);
                let patch = build_patch_from_diff(
                    path,
                    &old,
                    &new,
                    &diff,
                    hunk_indices,
                    PatchOptions {
                        context_lines,
                        direction: PatchDirection::Reverse,
                        kind: FilePatchKind::Modified,
                    },
                )?;
                let mut args = vec!["apply", "-R", "--whitespace=nowarn"];
                if context_lines == 0 {
                    args.push("--unidiff-zero");
                }
                args.push("-");
                self.inner
                    .runner
                    .run_write_with_stdin_locked(&guard, args, &patch)?;
            }
            (Some(_), None) => {
                ensure_single_zero_hunk(hunk_indices)?;
                self.inner
                    .runner
                    .run_write_locked(&guard, ["restore", "--worktree", "--", path])?;
            }
            (None, Some(_)) => {
                return Err(GitError::InvalidArgument(format!(
                    "cannot discard hunk of untracked file `{path}`; use discard_file(..., true)"
                )));
            }
            (None, None) => {
                return Err(GitError::InvalidArgument(format!(
                    "path `{path}` does not exist in index or worktree"
                )));
            }
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // File-level ops, commit, branches, sync (`ops.rs`)
    // -------------------------------------------------------------------------

    /// Stages a single file (`git add -- <path>`).
    pub fn stage_file(&self, path: &str) -> Result<(), GitError> {
        self.stage_files(&[path])
    }

    /// Stages one or more files (`git add -- <paths...>`).
    pub fn stage_files<P: AsRef<str>>(&self, paths: &[P]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = Vec::with_capacity(paths.len() + 2);
        args.push("add");
        args.push("--");
        for p in paths {
            args.push(p.as_ref());
        }
        self.inner.runner.run_write(args)?;
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Stages all changes in the worktree (`git add -A`).
    pub fn stage_all(&self) -> Result<(), GitError> {
        self.inner.runner.run_write(["add", "-A"])?;
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Unstages a single file (`git restore --staged`, or `git rm --cached` on unborn HEAD).
    pub fn unstage_file(&self, path: &str) -> Result<(), GitError> {
        self.unstage_files(&[path])
    }

    /// Unstages one or more files. Automatically handles unborn `HEAD` via `git rm --cached`.
    pub fn unstage_files<P: AsRef<str>>(&self, paths: &[P]) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let guard = self.inner.runner.lock_write();
        let mut args: Vec<&str> = Vec::with_capacity(paths.len() + 3);
        if self.has_head()? {
            args.extend(["restore", "--staged", "--"]);
        } else {
            args.extend(["rm", "--cached", "--"]);
        }
        for p in paths {
            args.push(p.as_ref());
        }
        self.inner.runner.run_write_locked(&guard, args)?;
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Unstages all staged changes.
    pub fn unstage_all(&self) -> Result<(), GitError> {
        let guard = self.inner.runner.lock_write();
        if self.has_head()? {
            self.inner
                .runner
                .run_write_locked(&guard, ["restore", "--staged", "--", "."])?;
        } else {
            self.inner
                .runner
                .run_write_locked(&guard, ["rm", "-r", "--cached", "--ignore-unmatch", "--", "."])?;
        }
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Discards worktree changes for `path`.
    ///
    /// - Tracked files are restored from the index via `git restore --worktree -- <path>`.
    /// - Untracked files are only removed when `remove_if_untracked` is explicitly `true`
    ///   (via `git clean -fd -- <path>`); otherwise an error is returned.
    pub fn discard_file(&self, path: &str, remove_if_untracked: bool) -> Result<(), GitError> {
        self.discard_files(&[path], remove_if_untracked)
    }

    /// Discards worktree changes for multiple paths.
    pub fn discard_files<P: AsRef<str>>(
        &self,
        paths: &[P],
        remove_if_untracked: bool,
    ) -> Result<(), GitError> {
        if paths.is_empty() {
            return Ok(());
        }
        let guard = self.inner.runner.lock_write();

        if !remove_if_untracked {
            let mut args: Vec<&str> = Vec::with_capacity(paths.len() + 3);
            args.extend(["restore", "--worktree", "--"]);
            for p in paths {
                args.push(p.as_ref());
            }
            self.inner.runner.run_write_locked(&guard, args)?;
            return Ok(());
        }

        let mut tracked = Vec::new();
        let mut untracked = Vec::new();
        for p in paths {
            let path_str = p.as_ref();
            if self.is_tracked(path_str)? {
                tracked.push(path_str);
            } else {
                untracked.push(path_str);
            }
        }

        if !tracked.is_empty() {
            let mut args = vec!["restore", "--worktree", "--"];
            args.extend(tracked);
            self.inner.runner.run_write_locked(&guard, args)?;
        }
        if !untracked.is_empty() {
            let mut args = vec!["clean", "-fd", "--"];
            args.extend(untracked);
            self.inner.runner.run_write_locked(&guard, args)?;
        }

        Ok(())
    }

    /// Creates a commit with `message` passed via stdin (`git commit -F -`).
    ///
    /// Hook output and git diagnostics are preserved verbatim in [`CommitResult`] on
    /// success and in [`GitError::CommandFailed`] on failure.
    pub fn commit(&self, message: &str, options: CommitOptions) -> Result<CommitResult, GitError> {
        let guard = self.inner.runner.lock_write();
        let mut args = vec!["commit", "-F", "-"];
        if options.amend {
            args.push("--amend");
        }
        if options.allow_empty {
            args.push("--allow-empty");
        }
        let output =
            self.inner
                .runner
                .run_write_with_stdin_locked(&guard, args, message.as_bytes())?;
        self.inner.blobs.invalidate();

        let head_out = self.inner.runner.run_read(["rev-parse", "HEAD"])?;
        let oid = head_out.stdout_string().trim().to_string();

        Ok(CommitResult {
            oid,
            stdout: output.stdout_string(),
            stderr: output.stderr_string(),
        })
    }

    /// Reads the full commit message of `HEAD` (for pre-filling an amend commit box).
    pub fn last_commit_message(&self) -> Result<String, GitError> {
        let output = self
            .inner
            .runner
            .run_read(["log", "-1", "--format=%B", "HEAD"])?;
        Ok(output
            .stdout_string()
            .trim_end_matches(['\r', '\n'])
            .to_string())
    }

    /// Lists all local (`refs/heads/*`) and remote-tracking (`refs/remotes/*`) branches.
    pub fn list_branches(&self) -> Result<Vec<BranchEntry>, GitError> {
        let output = self.inner.runner.run_read([
            "for-each-ref",
            &format!("--format={FOR_EACH_REF_FORMAT}"),
            "refs/heads",
            "refs/remotes",
        ])?;
        parse_branches_for_each_ref(&output.stdout)
    }

    /// Returns the currently checked-out local branch name (including unborn branches),
    /// or `Ok(None)` when `HEAD` is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        let (code, output) = self
            .inner
            .runner
            .run_read_status(["symbolic-ref", "--short", "-q", "HEAD"])?;
        match code {
            Some(0) => Ok(Some(output.stdout_string().trim().to_string())),
            Some(1) => Ok(None),
            _ => Err(GitError::CommandFailed {
                command: "git symbolic-ref --short -q HEAD".into(),
                exit_code: code,
                stdout: output.stdout_string(),
                stderr: output.stderr_string(),
            }),
        }
    }

    /// Switches to an existing branch (`git switch <name>`).
    pub fn switch_branch(&self, name: &str) -> Result<(), GitError> {
        validate_ref_arg("branch name", name)?;
        self.inner.runner.run_write(["switch", name])?;
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Creates and switches to a new branch (`git switch -c <name> [<start_point>]`).
    pub fn create_and_switch_branch(
        &self,
        name: &str,
        start_point: Option<&str>,
    ) -> Result<(), GitError> {
        validate_ref_arg("branch name", name)?;
        let mut args = vec!["switch", "-c", name];
        if let Some(sp) = start_point {
            validate_ref_arg("start point", sp)?;
            args.push(sp);
        }
        self.inner.runner.run_write(args)?;
        self.inner.blobs.invalidate();
        Ok(())
    }

    /// Lists all configured remote names (`git remote`).
    pub fn list_remotes(&self) -> Result<Vec<String>, GitError> {
        let output = self.inner.runner.run_read(["remote"])?;
        Ok(output
            .stdout_string()
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToOwned::to_owned)
            .collect())
    }

    /// Fetches from remote (`git fetch --progress ...`), streaming stderr progress lines
    /// to `on_progress` and supporting cancellation via `cancel`.
    pub fn fetch<F>(
        &self,
        options: FetchOptions,
        cancel: Option<&CancelHandle>,
        on_progress: F,
    ) -> Result<SyncOutput, GitError>
    where
        F: FnMut(&str),
    {
        let mut args: Vec<String> = vec!["fetch".into(), "--progress".into()];
        if options.prune {
            args.push("--prune".into());
        }
        if options.all {
            args.push("--all".into());
        } else if let Some(remote) = &options.remote {
            validate_ref_arg("remote", remote)?;
            args.push(remote.clone());
        }

        let output =
            self.inner
                .runner
                .run_streaming(&args, StreamLock::Remote, cancel, on_progress)?;
        Ok(SyncOutput {
            stdout: output.stdout_string(),
            stderr: output.stderr_string(),
        })
    }

    /// Pulls using the user's configured git pull strategy (`git pull --progress`),
    /// streaming stderr progress lines to `on_progress` and supporting cancellation.
    pub fn pull<F>(
        &self,
        cancel: Option<&CancelHandle>,
        on_progress: F,
    ) -> Result<SyncOutput, GitError>
    where
        F: FnMut(&str),
    {
        let output = self.inner.runner.run_streaming(
            ["pull", "--progress"],
            StreamLock::Write,
            cancel,
            on_progress,
        )?;
        self.inner.blobs.invalidate();
        Ok(SyncOutput {
            stdout: output.stdout_string(),
            stderr: output.stderr_string(),
        })
    }

    /// Pushes to remote (`git push --progress ...`), streaming stderr progress lines
    /// to `on_progress` and supporting cancellation via `cancel`.
    pub fn push<F>(
        &self,
        options: PushOptions,
        cancel: Option<&CancelHandle>,
        on_progress: F,
    ) -> Result<SyncOutput, GitError>
    where
        F: FnMut(&str),
    {
        let mut args: Vec<String> = vec!["push".into(), "--progress".into()];
        if options.set_upstream {
            args.push("-u".into());
        }
        if options.force_with_lease {
            args.push("--force-with-lease".into());
        }
        if let Some(remote) = &options.remote {
            validate_ref_arg("remote", remote)?;
            args.push(remote.clone());
        }
        if let Some(refspec) = &options.refspec {
            validate_ref_arg("refspec", refspec)?;
            args.push(refspec.clone());
        }

        let output =
            self.inner
                .runner
                .run_streaming(&args, StreamLock::Remote, cancel, on_progress)?;
        Ok(SyncOutput {
            stdout: output.stdout_string(),
            stderr: output.stderr_string(),
        })
    }

    // -------------------------------------------------------------------------
    // Blame (`blame.rs`)
    // -------------------------------------------------------------------------

    /// Runs `git blame --porcelain` on `path` (at `rev` if provided, otherwise the worktree)
    /// and returns per-line blame data plus contiguous same-commit groups.
    pub fn blame(&self, path: &str, rev: Option<&str>) -> Result<BlameResult, GitError> {
        match rev {
            Some(r) => {
                validate_ref_arg("rev", r)?;
                self.ensure_diffable(path, &[format!("{r}:{path}")], false)?;
            }
            None => self.ensure_diffable(path, &[], true)?,
        }
        let mut args = vec!["-c", "core.quotePath=false", "blame", "--porcelain"];
        if let Some(r) = rev {
            args.push(r);
        }
        args.push("--");
        args.push(path);

        let output = self.inner.runner.run_read(args)?;
        parse_blame_porcelain(&output.stdout)
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn has_head(&self) -> Result<bool, GitError> {
        let (code, _) = self
            .inner
            .runner
            .run_read_status(["rev-parse", "--verify", "-q", "HEAD"])?;
        Ok(code == Some(0))
    }

    fn is_tracked(&self, path: &str) -> Result<bool, GitError> {
        let (code, _) = self
            .inner
            .runner
            .run_read_status(["ls-files", "--error-unmatch", "--", path])?;
        Ok(code == Some(0))
    }
}

fn ensure_single_zero_hunk(hunk_indices: &[usize]) -> Result<(), GitError> {
    if hunk_indices.iter().all(|&i| i == 0) {
        Ok(())
    } else {
        Err(GitError::InvalidArgument(format!(
            "new or deleted file has only a single whole-file hunk (0), got {hunk_indices:?}"
        )))
    }
}

fn is_unborn_head_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("does not have any commits yet") || lower.contains("unknown revision")
}
