//! Debounced recursive workspace file watcher built on `notify 9`.
//!
//! # Event delivery
//!
//! [`WorkspaceWatcher`] runs a dedicated lightweight debounce thread that sleeps with
//! 0% CPU when idle and delivers coalesced [`WatchBatch`] values via a user-supplied
//! callback (`FnMut(WatchBatch) + Send + 'static`).
//!
//! - Async UIs (such as GPUI) can pass a tiny closure forwarding each batch into an
//!   async channel (e.g. `move |batch| { let _ = tx.try_send(batch); }`) without
//!   blocking any executor thread.
//! - Synchronous callers and tests can use [`WorkspaceWatcher::with_channel`] to receive
//!   a standard [`std::sync::mpsc::Receiver<WatchBatch>`].
//!
//! Dropping [`WorkspaceWatcher`] stops the underlying OS watcher, signals the debounce
//! thread to exit, and joins it cleanly.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use notify::event::{ModifyKind, RemoveKind};
use notify::{Config as NotifyConfig, Event, EventKind, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use thiserror::Error;

use crate::ignore_rules::{IgnoreConfig, WorkspaceIgnoreMatcher, canonicalize_or_keep};
use crate::settings::Settings;

/// Default debounce window before flushing a coalesced batch (200 ms).
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(200);

/// Errors returned when starting [`WorkspaceWatcher`].
#[derive(Debug, Error)]
pub enum WatcherError {
    /// Failed to initialize or register the underlying OS file watcher.
    #[error("filesystem watcher error: {0}")]
    Notify(#[from] notify::Error),
    /// Failed to spawn the debounce worker thread.
    #[error("failed to spawn watcher debounce thread: {0}")]
    ThreadSpawn(#[from] std::io::Error),
}

/// Configuration for [`WorkspaceWatcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatcherConfig {
    /// Quiet period to coalesce bursts of events (default: 200 ms).
    pub debounce: Duration,
    /// Maximum delay before flushing continuous streams of events.
    pub max_batch_delay: Duration,
    /// Whether to filter out paths ignored by `.gitignore` / `.ignore` / `extra_ignore_globs`
    /// (default: `true`).
    pub respect_gitignore: bool,
    /// Whether global gitignore is consulted when `respect_gitignore` is `true`.
    pub git_global: bool,
    /// Additional gitignore-style patterns to ignore (e.g. from `settings.toml`).
    pub extra_ignore_globs: Vec<String>,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            max_batch_delay: Duration::from_secs(1),
            respect_gitignore: true,
            git_global: true,
            extra_ignore_globs: Vec::new(),
        }
    }
}

impl WatcherConfig {
    /// Derives [`WatcherConfig`] from user [`Settings`].
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            extra_ignore_globs: settings.extra_ignore_globs.clone(),
            ..Default::default()
        }
    }
}

/// High-level change kind for a worktree path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathChangeKind {
    Created,
    Modified,
    Removed,
    Renamed,
}

/// A single coalesced worktree change inside the watched workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeChange {
    /// Absolute path on disk (under the canonical workspace root).
    pub abs_path: PathBuf,
    /// Path relative to the workspace root.
    pub rel_path: PathBuf,
    /// Coalesced change kind.
    pub kind: PathChangeKind,
}

/// Classification of watched metadata files inside `.git/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GitMetaKind {
    /// `.git/HEAD` changed (branch switch, detached HEAD).
    Head,
    /// `.git/index` changed (staging/unstaging, checkout).
    Index,
    /// `.git/refs/**` or `.git/packed-refs` changed (commit, branch/tag/fetch).
    Refs,
    /// In-progress git operation state changed (`MERGE_HEAD`, `REBASE_HEAD`, etc.).
    OperationState,
    /// `.git/config` or `.git/info/exclude` changed.
    Config,
}

/// A coalesced git metadata change under `.git/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMetaChange {
    /// Path relative to the workspace root (e.g. `.git/HEAD`, `.git/refs/heads/main`).
    pub rel_path: PathBuf,
    /// High-level category of git metadata.
    pub kind: GitMetaKind,
}

/// A debounced batch of classified filesystem changes emitted by [`WorkspaceWatcher`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WatchBatch {
    /// Deduplicated worktree path changes (excluding `.git` and ignored paths).
    pub worktree: Vec<WorktreeChange>,
    /// Deduplicated git metadata changes (`.git/HEAD`, `.git/index`, `.git/refs/**`, etc.).
    pub git_meta: Vec<GitMetaChange>,
    /// Set to `true` if the OS watcher reported dropped events and callers should rescan.
    pub needs_rescan: bool,
}

impl WatchBatch {
    /// Returns `true` if this batch carries no changes and no rescan flag.
    pub fn is_empty(&self) -> bool {
        self.worktree.is_empty() && self.git_meta.is_empty() && !self.needs_rescan
    }
}

enum WorkerMsg {
    Notify(notify::Result<Event>),
    ReloadIgnore,
    Shutdown,
}

/// Recursive workspace watcher with debouncing, `.gitignore` filtering, and clean shutdown on drop.
pub struct WorkspaceWatcher {
    root: PathBuf,
    watcher: Option<RecommendedWatcher>,
    control_tx: Option<Sender<WorkerMsg>>,
    worker: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for WorkspaceWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkspaceWatcher")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl WorkspaceWatcher {
    /// Starts watching `root` recursively and delivers debounced [`WatchBatch`] values
    /// to `on_batch` on the watcher's background thread.
    ///
    /// Keep `on_batch` fast and non-blocking (for example, pushing into a channel).
    pub fn start<F>(
        root: impl AsRef<Path>,
        config: WatcherConfig,
        on_batch: F,
    ) -> Result<Self, WatcherError>
    where
        F: FnMut(WatchBatch) + Send + 'static,
    {
        let raw_root = root.as_ref().to_path_buf();
        let canonical_root = canonicalize_or_keep(&raw_root);

        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let notify_tx = tx.clone();

        let notify_cfg = NotifyConfig::default().with_event_kinds(EventKindMask::CORE);
        let mut watcher = RecommendedWatcher::new(
            move |res: notify::Result<Event>| {
                let _ = notify_tx.send(WorkerMsg::Notify(res));
            },
            notify_cfg,
        )?;
        watcher.watch(&canonical_root, RecursiveMode::Recursive)?;

        let worker_root = canonical_root.clone();
        let worker_raw_root = raw_root;
        let worker = thread::Builder::new()
            .name("vinner-watcher".to_string())
            .spawn(move || {
                run_debounce_loop(worker_root, worker_raw_root, config, rx, on_batch);
            })?;

        Ok(Self {
            root: canonical_root,
            watcher: Some(watcher),
            control_tx: Some(tx),
            worker: Some(worker),
        })
    }

    /// Convenience constructor that delivers debounced [`WatchBatch`] values over a
    /// standard [`std::sync::mpsc::Receiver`].
    pub fn with_channel(
        root: impl AsRef<Path>,
        config: WatcherConfig,
    ) -> Result<(Self, Receiver<WatchBatch>), WatcherError> {
        let (batch_tx, batch_rx) = mpsc::channel();
        let watcher = Self::start(root, config, move |batch| {
            let _ = batch_tx.send(batch);
        })?;
        Ok((watcher, batch_rx))
    }

    /// Returns the canonicalized watched workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Signals the debounce thread to reload `.gitignore` / `.ignore` rules from disk.
    pub fn reload_ignore_rules(&self) {
        if let Some(tx) = &self.control_tx {
            let _ = tx.send(WorkerMsg::ReloadIgnore);
        }
    }
}

impl Drop for WorkspaceWatcher {
    fn drop(&mut self) {
        // 1. Stop the OS watcher first so no new notify events are produced.
        drop(self.watcher.take());
        // 2. Wake the debounce thread immediately and ask it to exit.
        if let Some(tx) = self.control_tx.take() {
            let _ = tx.send(WorkerMsg::Shutdown);
        }
        // 3. Join the thread cleanly.
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Classifies a root-relative path under `.git/` into a [`GitMetaKind`], or returns
/// `None` for ignored git noise (`.git/objects/**`, `.git/logs/**`, `*.lock`, etc.).
pub fn classify_git_meta_path(rel_path: &Path) -> Option<GitMetaKind> {
    let mut comps = rel_path.components();
    match comps.next()? {
        Component::Normal(name) if name == OsStr::new(".git") => {}
        _ => return None,
    }

    // Ignore temporary lock files anywhere inside `.git/` (e.g. `index.lock`, `HEAD.lock`).
    if rel_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(".lock"))
    {
        return None;
    }

    let first = match comps.next()? {
        Component::Normal(name) => name.to_str()?,
        _ => return None,
    };

    match first {
        // Explicit noise subtrees inside `.git/`
        "objects" | "logs" | "hooks" | "rr-cache" | "fsmonitor--daemon" | "COMMIT_EDITMSG"
        | "TAG_EDITMSG" | "MERGE_MSG" | "SQUASH_MSG" => None,

        "HEAD" => Some(GitMetaKind::Head),
        "index" => Some(GitMetaKind::Index),
        "refs" | "packed-refs" => Some(GitMetaKind::Refs),
        "MERGE_HEAD"
        | "REBASE_HEAD"
        | "CHERRY_PICK_HEAD"
        | "REVERT_HEAD"
        | "ORIG_HEAD"
        | "FETCH_HEAD"
        | "BISECT_LOG"
        | "rebase-merge"
        | "rebase-apply" => Some(GitMetaKind::OperationState),
        "config" => Some(GitMetaKind::Config),
        "info" => match comps.next() {
            Some(Component::Normal(name)) if name == OsStr::new("exclude") => {
                Some(GitMetaKind::Config)
            }
            _ => None,
        },
        _ => None,
    }
}

struct BatchAccumulator {
    canonical_root: PathBuf,
    raw_root: PathBuf,
    respect_gitignore: bool,
    matcher: WorkspaceIgnoreMatcher,
    worktree: BTreeMap<PathBuf, PathChangeKind>,
    git_meta: BTreeMap<PathBuf, GitMetaKind>,
    needs_rescan: bool,
}

impl BatchAccumulator {
    fn new(canonical_root: PathBuf, raw_root: PathBuf, config: &WatcherConfig) -> Self {
        let ignore_cfg = IgnoreConfig {
            show_hidden: true,
            respect_gitignore: config.respect_gitignore,
            git_global: config.git_global,
            extra_ignore_globs: config.extra_ignore_globs.clone(),
        };
        let matcher = WorkspaceIgnoreMatcher::new(canonical_root.clone(), ignore_cfg);
        Self {
            canonical_root,
            raw_root,
            respect_gitignore: config.respect_gitignore,
            matcher,
            worktree: BTreeMap::new(),
            git_meta: BTreeMap::new(),
            needs_rescan: false,
        }
    }

    fn reload_ignore(&mut self) {
        self.matcher.reload();
    }

    fn is_empty(&self) -> bool {
        self.worktree.is_empty() && self.git_meta.is_empty() && !self.needs_rescan
    }

    fn take_batch(&mut self) -> WatchBatch {
        let worktree = std::mem::take(&mut self.worktree)
            .into_iter()
            .map(|(rel_path, kind)| WorktreeChange {
                abs_path: self.canonical_root.join(&rel_path),
                rel_path,
                kind,
            })
            .collect();

        let git_meta = std::mem::take(&mut self.git_meta)
            .into_iter()
            .map(|(rel_path, kind)| GitMetaChange { rel_path, kind })
            .collect();

        let needs_rescan = std::mem::take(&mut self.needs_rescan);

        WatchBatch {
            worktree,
            git_meta,
            needs_rescan,
        }
    }

    fn push_event(&mut self, event: Event) {
        if event.need_rescan() {
            self.needs_rescan = true;
        }

        let Some(change_kind) = map_event_kind(&event.kind) else {
            return;
        };

        let event_is_dir = matches!(
            event.kind,
            EventKind::Create(notify::event::CreateKind::Folder)
                | EventKind::Remove(RemoveKind::Folder)
        );

        for raw_path in event.paths {
            let Some(rel_path) = self.to_rel_path(&raw_path) else {
                continue;
            };
            if rel_path.as_os_str().is_empty() {
                continue;
            }

            // Route `.git/**` events separately from worktree events.
            if is_under_git(&rel_path) {
                if rel_path == Path::new(".git/info/exclude") {
                    self.matcher.reload();
                }
                if let Some(meta_kind) = classify_git_meta_path(&rel_path) {
                    self.git_meta.insert(rel_path, meta_kind);
                }
                continue;
            }

            // Ignore our own atomic-save temporary files.
            if rel_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(".vinner-tmp-"))
            {
                continue;
            }

            // Refresh ignore matcher immediately if an ignore file changed.
            if is_ignore_file(&rel_path) {
                self.matcher.reload();
            }

            if self.respect_gitignore {
                let abs_path = self.canonical_root.join(&rel_path);
                let is_dir = event_is_dir
                    || std::fs::symlink_metadata(&abs_path)
                        .map(|m| m.is_dir())
                        .unwrap_or(false);
                if self.matcher.is_ignored(&rel_path, is_dir) {
                    continue;
                }
            }

            self.worktree
                .entry(rel_path)
                .and_modify(|prev| *prev = merge_change_kind(*prev, change_kind))
                .or_insert(change_kind);
        }
    }

    fn to_rel_path(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(rel) = path.strip_prefix(&self.canonical_root) {
            return Some(rel.to_path_buf());
        }
        if let Ok(rel) = path.strip_prefix(&self.raw_root) {
            return Some(rel.to_path_buf());
        }
        if !path.is_absolute() {
            return Some(path.to_path_buf());
        }
        None
    }
}

fn is_under_git(rel_path: &Path) -> bool {
    matches!(
        rel_path.components().next(),
        Some(Component::Normal(name)) if name == OsStr::new(".git")
    )
}

fn is_ignore_file(rel_path: &Path) -> bool {
    matches!(
        rel_path.file_name().and_then(|n| n.to_str()),
        Some(".gitignore" | ".ignore")
    )
}

fn map_event_kind(kind: &EventKind) -> Option<PathChangeKind> {
    match kind {
        EventKind::Create(_) => Some(PathChangeKind::Created),
        EventKind::Remove(_) => Some(PathChangeKind::Removed),
        EventKind::Modify(ModifyKind::Name(_)) => Some(PathChangeKind::Renamed),
        EventKind::Modify(_) => Some(PathChangeKind::Modified),
        EventKind::Access(_) | EventKind::Other => None,
        EventKind::Any => Some(PathChangeKind::Modified),
    }
}

fn merge_change_kind(prev: PathChangeKind, next: PathChangeKind) -> PathChangeKind {
    use PathChangeKind::*;
    match (prev, next) {
        (Created, Created | Modified) => Created,
        (Created, Removed) => Removed,
        (Created, Renamed) => Renamed,
        (Modified, Created | Modified) => Modified,
        (Modified, Removed) => Removed,
        (Modified, Renamed) => Renamed,
        (Removed, Created | Modified) => Modified,
        (Removed, Removed) => Removed,
        (Removed, Renamed) => Renamed,
        (Renamed, Removed) => Removed,
        (Renamed, Created | Modified | Renamed) => Renamed,
    }
}

fn run_debounce_loop<F>(
    canonical_root: PathBuf,
    raw_root: PathBuf,
    config: WatcherConfig,
    rx: Receiver<WorkerMsg>,
    mut on_batch: F,
) where
    F: FnMut(WatchBatch) + Send + 'static,
{
    let debounce = config.debounce;
    let max_delay = config.max_batch_delay.max(debounce);
    let mut acc = BatchAccumulator::new(canonical_root, raw_root, &config);

    let mut first_pending: Option<Instant> = None;
    let mut flush_deadline: Option<Instant> = None;

    loop {
        let msg = if let Some(deadline) = flush_deadline {
            let wait = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    let batch = acc.take_batch();
                    first_pending = None;
                    flush_deadline = None;
                    if !batch.is_empty() {
                        on_batch(batch);
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            // Idle: block with 0% CPU until the next filesystem event or shutdown.
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        };

        match msg {
            WorkerMsg::Shutdown => break,
            WorkerMsg::ReloadIgnore => acc.reload_ignore(),
            WorkerMsg::Notify(Ok(event)) => {
                acc.push_event(event);
                if !acc.is_empty() {
                    let now = Instant::now();
                    let first = *first_pending.get_or_insert(now);
                    let target = (now + debounce).min(first + max_delay);
                    flush_deadline = Some(target);
                }
            }
            WorkerMsg::Notify(Err(err)) => {
                tracing::warn!(error = %err, "notify watcher reported error");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, DataChange, RenameMode};
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn classifies_git_metadata_and_filters_noise() {
        assert_eq!(
            classify_git_meta_path(Path::new(".git/HEAD")),
            Some(GitMetaKind::Head)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/index")),
            Some(GitMetaKind::Index)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/refs/heads/main")),
            Some(GitMetaKind::Refs)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/packed-refs")),
            Some(GitMetaKind::Refs)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/MERGE_HEAD")),
            Some(GitMetaKind::OperationState)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/rebase-merge/head-name")),
            Some(GitMetaKind::OperationState)
        );
        assert_eq!(
            classify_git_meta_path(Path::new(".git/info/exclude")),
            Some(GitMetaKind::Config)
        );

        // Noise must be filtered out.
        assert_eq!(
            classify_git_meta_path(Path::new(".git/objects/ab/cdef1234")),
            None
        );
        assert_eq!(classify_git_meta_path(Path::new(".git/logs/HEAD")), None);
        assert_eq!(
            classify_git_meta_path(Path::new(".git/logs/refs/heads/main")),
            None
        );
        assert_eq!(classify_git_meta_path(Path::new(".git/index.lock")), None);
        assert_eq!(classify_git_meta_path(Path::new(".git/HEAD.lock")), None);
        assert_eq!(
            classify_git_meta_path(Path::new(".git/COMMIT_EDITMSG")),
            None
        );
    }

    #[test]
    fn accumulator_filters_gitignored_and_coalesces_events() {
        let dir = tempdir().unwrap();
        let root = canonicalize_or_keep(dir.path());
        fs::create_dir_all(root.join(".git/objects/aa")).unwrap();
        fs::create_dir_all(root.join(".git/logs")).unwrap();
        fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "target/\nnode_modules/\n").unwrap();
        fs::write(root.join("src/lib.rs"), "pub fn a() {}").unwrap();
        fs::write(root.join("target/debug/out"), "bin").unwrap();

        let cfg = WatcherConfig {
            git_global: false,
            ..Default::default()
        };
        let mut acc = BatchAccumulator::new(root.clone(), dir.path().to_path_buf(), &cfg);

        // Ignored worktree path
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join("target/debug/out")),
        );
        // Ignored git noise
        acc.push_event(
            Event::new(EventKind::Create(CreateKind::File))
                .add_path(root.join(".git/objects/aa/bb")),
        );
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join(".git/logs/HEAD")),
        );
        // Atomic save temp file noise
        acc.push_event(
            Event::new(EventKind::Create(CreateKind::File))
                .add_path(root.join("src/.vinner-tmp-abc123")),
        );
        assert!(acc.is_empty());

        // Real worktree events coalesced
        acc.push_event(
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("src/lib.rs")),
        );
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join("src/lib.rs")),
        );
        // Rename event
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                .add_path(root.join("src/renamed.rs")),
        );
        // Real git metadata events
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join(".git/HEAD")),
        );
        acc.push_event(
            Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(root.join(".git/refs/heads/main")),
        );

        let batch = acc.take_batch();
        assert_eq!(batch.worktree.len(), 2);
        assert_eq!(batch.worktree[0].rel_path, PathBuf::from("src/lib.rs"));
        assert_eq!(batch.worktree[0].kind, PathChangeKind::Created);
        assert_eq!(batch.worktree[1].rel_path, PathBuf::from("src/renamed.rs"));
        assert_eq!(batch.worktree[1].kind, PathChangeKind::Renamed);

        assert_eq!(batch.git_meta.len(), 2);
        assert!(batch
            .git_meta
            .iter()
            .any(|g| g.rel_path == Path::new(".git/HEAD") && g.kind == GitMetaKind::Head));
        assert!(batch.git_meta.iter().any(|g| {
            g.rel_path == Path::new(".git/refs/heads/main") && g.kind == GitMetaKind::Refs
        }));
    }

    #[test]
    fn real_watcher_debounces_classifies_and_shuts_down_cleanly() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/objects/00")).unwrap();
        fs::create_dir_all(root.join(".git/logs")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();

        let cfg = WatcherConfig {
            debounce: Duration::from_millis(120),
            max_batch_delay: Duration::from_millis(500),
            respect_gitignore: true,
            git_global: false,
            extra_ignore_globs: Vec::new(),
        };
        let (watcher, rx) = WorkspaceWatcher::with_channel(root, cfg).unwrap();

        // Give macOS FSEvents a brief moment to settle initial stream registration.
        thread::sleep(Duration::from_millis(150));

        // Trigger a burst of worktree + git meta + ignored noise events.
        fs::write(root.join("target/ignored.o"), "noise").unwrap();
        fs::write(root.join(".git/objects/00/deadbeef"), "noise").unwrap();
        fs::write(root.join(".git/logs/HEAD"), "noise").unwrap();

        fs::write(root.join("src/hello.rs"), "v1").unwrap();
        fs::write(root.join("src/hello.rs"), "v2").unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/dev\n").unwrap();

        // Collect batches up to 4 seconds until we see both `src/hello.rs` and `.git/HEAD`.
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_hello = false;
        let mut saw_head = false;
        let mut saw_noise = false;

        while Instant::now() < deadline && !(saw_hello && saw_head) {
            let rem = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(rem.min(Duration::from_millis(500))) {
                Ok(batch) => {
                    for w in &batch.worktree {
                        if w.rel_path == Path::new("src/hello.rs") {
                            saw_hello = true;
                        }
                        if w.rel_path.starts_with("target") {
                            saw_noise = true;
                        }
                    }
                    for g in &batch.git_meta {
                        if g.rel_path == Path::new(".git/HEAD") && g.kind == GitMetaKind::Head {
                            saw_head = true;
                        }
                        if g.rel_path.starts_with(".git/objects")
                            || g.rel_path.starts_with(".git/logs")
                        {
                            saw_noise = true;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        assert!(saw_hello, "expected worktree change for src/hello.rs");
        assert!(saw_head, "expected git meta change for .git/HEAD");
        assert!(!saw_noise, "ignored/git noise leaked into watch batch");

        // Dropping watcher must finish promptly and disconnect the channel.
        let drop_start = Instant::now();
        drop(watcher);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "watcher drop took too long"
        );
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(200)),
            Err(RecvTimeoutError::Disconnected)
        ));
    }
}
