//! Parallel workspace file index and path-aware `nucleo` fuzzy matcher for Cmd+P Quick Open.

use std::cmp::Reverse;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkState};
use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Config as NucleoConfig, Matcher, Utf32Str};

use crate::ignore_rules::{
    IgnoreConfig, WorkspaceIgnoreMatcher, build_extra_gitignore, canonicalize_or_keep,
    configure_walk_builder, is_git_dir_name,
};
use crate::settings::Settings;
use crate::watcher::{PathChangeKind, WatchBatch};

/// Options controlling which workspace files are included in [`FileIndex`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileIndexOptions {
    /// Include dotfiles (default: `true`). `.git` is ALWAYS excluded.
    pub show_hidden: bool,
    /// Respect `.gitignore` / `.ignore` / `.git/info/exclude` / global gitignore (default: `true`).
    pub respect_gitignore: bool,
    /// Whether global gitignore is consulted when `respect_gitignore` is `true`.
    pub git_global: bool,
    /// Extra gitignore-style patterns from settings.
    pub extra_ignore_globs: Vec<String>,
}

impl Default for FileIndexOptions {
    fn default() -> Self {
        Self {
            show_hidden: true,
            respect_gitignore: true,
            git_global: true,
            extra_ignore_globs: Vec::new(),
        }
    }
}

impl FileIndexOptions {
    /// Derives [`FileIndexOptions`] from user [`Settings`].
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            show_hidden: settings.show_hidden_files,
            respect_gitignore: !settings.show_ignored_files,
            git_global: true,
            extra_ignore_globs: settings.extra_ignore_globs.clone(),
        }
    }

    fn to_ignore_config(&self) -> IgnoreConfig {
        IgnoreConfig {
            show_hidden: self.show_hidden,
            respect_gitignore: self.respect_gitignore,
            git_global: self.git_global,
            extra_ignore_globs: self.extra_ignore_globs.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexedEntry {
    /// Forward-slash relative path (e.g. `crates/core/src/file_index.rs`).
    rel_path: Box<str>,
    /// Byte offset in `rel_path` where the filename starts (after last `'/'`, or `0`).
    file_name_byte_start: u32,
    /// Char (Unicode scalar) offset in `rel_path` where the filename starts.
    file_name_char_start: u32,
}

impl IndexedEntry {
    fn new(rel_path: String) -> Self {
        let file_name_byte_start = rel_path.rfind('/').map_or(0, |idx| idx + 1);
        let file_name_char_start = rel_path[..file_name_byte_start].chars().count() as u32;
        Self {
            rel_path: rel_path.into_boxed_str(),
            file_name_byte_start: file_name_byte_start as u32,
            file_name_char_start,
        }
    }

    #[inline]
    fn file_name(&self) -> &str {
        &self.rel_path[self.file_name_byte_start as usize..]
    }
}

/// Summary returned by [`FileIndex::apply_watch_batch`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IndexUpdateStats {
    /// `true` if a full rebuild was performed (e.g. `needs_rescan` or `.gitignore` edit).
    pub rebuilt: bool,
    /// Number of files added during an incremental update.
    pub added: usize,
    /// Number of files removed during an incremental update.
    pub removed: usize,
}

/// A single ranked fuzzy-search hit returned by [`FileIndex::search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    /// Workspace-relative path (forward-slash separated).
    pub rel_path: String,
    /// Absolute path on disk.
    pub abs_path: PathBuf,
    /// Combined path-aware relevance score (higher is better).
    pub score: u32,
    /// Sorted, deduplicated 0-based Unicode scalar (`char`) indices into `rel_path`
    /// for highlighting matched characters in the UI.
    pub matched_indices: Vec<u32>,
}

/// Reusable fuzzy matcher wrapping `nucleo::Matcher` (avoids reallocating ~135 KiB scratch
/// memory on every keystroke).
#[derive(Debug, Clone)]
pub struct FuzzyMatcher {
    matcher: Matcher,
    utf32_buf: Vec<char>,
}

impl Default for FuzzyMatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl FuzzyMatcher {
    /// Creates a path-aware `nucleo` matcher with reusable scratch buffers.
    pub fn new() -> Self {
        Self {
            matcher: Matcher::new(NucleoConfig::DEFAULT.match_paths()),
            utf32_buf: Vec::new(),
        }
    }
}

/// Workspace file list for Cmd+P Quick Open with incremental updates and fuzzy search.
#[derive(Debug, Clone)]
pub struct FileIndex {
    root: PathBuf,
    options: FileIndexOptions,
    /// Sorted by `rel_path` for deterministic order and `O(log N)` incremental updates.
    entries: Vec<IndexedEntry>,
}

impl FileIndex {
    /// Builds a [`FileIndex`] for `workspace_root` using `ignore`'s parallel directory walker.
    pub fn build(workspace_root: impl AsRef<Path>, options: FileIndexOptions) -> Self {
        let root = canonicalize_or_keep(workspace_root.as_ref());
        let entries = collect_files_parallel(&root, &options);
        Self {
            root,
            options,
            entries,
        }
    }

    /// Creates an empty index for `workspace_root` without walking disk (useful for tests or
    /// staged initialization).
    pub fn empty(workspace_root: impl AsRef<Path>, options: FileIndexOptions) -> Self {
        let root = canonicalize_or_keep(workspace_root.as_ref());
        Self {
            root,
            options,
            entries: Vec::new(),
        }
    }

    /// Rebuilds the entire file list in parallel from disk.
    pub fn rebuild(&mut self) {
        self.entries = collect_files_parallel(&self.root, &self.options);
    }

    /// Returns the canonicalized workspace root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the total number of indexed files.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no files are indexed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterates over all indexed workspace-relative paths in sorted order.
    pub fn iter_rel_paths(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| &*e.rel_path)
    }

    /// Inserts a single relative file path if not already present. Returns `true` if inserted.
    pub fn insert_file(&mut self, rel_path: impl AsRef<Path>) -> bool {
        let norm = normalize_rel_path(rel_path.as_ref());
        if norm.is_empty() {
            return false;
        }
        match self
            .entries
            .binary_search_by(|e| (*e.rel_path).cmp(norm.as_str()))
        {
            Ok(_) => false,
            Err(pos) => {
                self.entries.insert(pos, IndexedEntry::new(norm));
                true
            }
        }
    }

    /// Removes a file path OR every indexed file underneath a directory prefix.
    ///
    /// Returns the number of entries removed.
    pub fn remove_path(&mut self, rel_path: impl AsRef<Path>) -> usize {
        let norm = normalize_rel_path(rel_path.as_ref());
        if norm.is_empty() {
            return 0;
        }
        let dir_prefix = format!("{norm}/");
        let before = self.entries.len();
        self.entries
            .retain(|e| *e.rel_path != *norm && !e.rel_path.starts_with(&dir_prefix));
        before - self.entries.len()
    }

    /// Incrementally updates the index from a [`WatchBatch`] emitted by
    /// [`crate::watcher::WorkspaceWatcher`].
    ///
    /// Triggers a full parallel rebuild if `batch.needs_rescan` is set or if a
    /// `.gitignore` / `.ignore` file changed.
    pub fn apply_watch_batch(&mut self, batch: &WatchBatch) -> IndexUpdateStats {
        let ignore_file_changed = batch.worktree.iter().any(|c| {
            matches!(
                c.rel_path.file_name().and_then(|n| n.to_str()),
                Some(".gitignore" | ".ignore")
            )
        });

        if batch.needs_rescan || ignore_file_changed {
            self.rebuild();
            return IndexUpdateStats {
                rebuilt: true,
                added: 0,
                removed: 0,
            };
        }

        let mut stats = IndexUpdateStats::default();
        let mut ignore_matcher: Option<WorkspaceIgnoreMatcher> = None;

        for change in &batch.worktree {
            match change.kind {
                PathChangeKind::Removed => {
                    stats.removed += self.remove_path(&change.rel_path);
                }
                PathChangeKind::Created => {
                    stats.added += self.sync_existing_path(
                        &change.abs_path,
                        &change.rel_path,
                        &mut ignore_matcher,
                    );
                }
                PathChangeKind::Modified => {
                    if change.abs_path.is_file() {
                        let norm = normalize_rel_path(&change.rel_path);
                        if self
                            .entries
                            .binary_search_by(|e| (*e.rel_path).cmp(norm.as_str()))
                            .is_err()
                        {
                            stats.added += self.sync_existing_path(
                                &change.abs_path,
                                &change.rel_path,
                                &mut ignore_matcher,
                            );
                        }
                    }
                }
                PathChangeKind::Renamed => {
                    if change.abs_path.exists() {
                        stats.added += self.sync_existing_path(
                            &change.abs_path,
                            &change.rel_path,
                            &mut ignore_matcher,
                        );
                    } else {
                        stats.removed += self.remove_path(&change.rel_path);
                    }
                }
            }
        }

        stats
    }

    fn sync_existing_path(
        &mut self,
        abs_path: &Path,
        rel_path: &Path,
        ignore_matcher: &mut Option<WorkspaceIgnoreMatcher>,
    ) -> usize {
        if abs_path.is_dir() {
            let matcher = ignore_matcher.get_or_insert_with(|| {
                WorkspaceIgnoreMatcher::new(self.root.clone(), self.options.to_ignore_config())
            });
            let sub_entries = collect_subdir_files(&self.root, abs_path, matcher);
            let mut added = 0;
            for entry in sub_entries {
                if let Err(pos) = self
                    .entries
                    .binary_search_by(|e| (*e.rel_path).cmp(&entry.rel_path))
                {
                    self.entries.insert(pos, entry);
                    added += 1;
                }
            }
            added
        } else if abs_path.is_file() {
            let matcher = ignore_matcher.get_or_insert_with(|| {
                WorkspaceIgnoreMatcher::new(self.root.clone(), self.options.to_ignore_config())
            });
            if matcher.is_ignored(rel_path, false) {
                return 0;
            }
            usize::from(self.insert_file(rel_path))
        } else {
            0
        }
    }

    /// Searches for up to `limit` top-ranked matching files using a temporary [`FuzzyMatcher`].
    ///
    /// For interactive keystroke-by-keystroke Cmd+P queries, prefer reusing a [`FuzzyMatcher`]
    /// via [`FileIndex::search_with`].
    pub fn search(&self, query: &str, limit: usize) -> Vec<FileMatch> {
        let mut matcher = FuzzyMatcher::new();
        self.search_with(query, limit, &mut matcher)
    }

    /// Path-aware fuzzy search returning up to `limit` top-ranked matches with char highlight
    /// indices.
    ///
    /// Scoring strongly prefers filename matches over directory-only matches, rewards
    /// filename prefixes and exact stems, and breaks ties toward shorter filenames/paths.
    pub fn search_with(
        &self,
        query: &str,
        limit: usize,
        fuzzy: &mut FuzzyMatcher,
    ) -> Vec<FileMatch> {
        if limit == 0 || self.entries.is_empty() {
            return Vec::new();
        }

        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self
                .entries
                .iter()
                .take(limit)
                .map(|e| FileMatch {
                    abs_path: self.root.join(&*e.rel_path),
                    rel_path: e.rel_path.to_string(),
                    score: 0,
                    matched_indices: Vec::new(),
                })
                .collect();
        }

        let pattern = Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart);
        if pattern.atoms.is_empty() {
            return Vec::new();
        }

        // Single-word lowercase query for filename prefix / exact-stem tie-boost.
        let single_atom_lower = if pattern.atoms.len() == 1 && !trimmed.contains('/') {
            Some(trimmed.to_ascii_lowercase())
        } else {
            None
        };

        struct Candidate {
            idx: usize,
            score: u32,
            matched_in_filename: bool,
            file_name_len: usize,
            path_len: usize,
        }

        // Strong bonus separating filename matches from directory-only matches.
        const FILENAME_FULL_MATCH_BONUS: u32 = 10_000;
        const FILENAME_LAST_ATOM_BONUS: u32 = 2_000;
        const FILENAME_PREFIX_BONUS: u32 = 1_500;
        const FILENAME_EXACT_STEM_BONUS: u32 = 3_000;

        let last_atom = pattern.atoms.last();
        let mut candidates = Vec::new();

        for (idx, entry) in self.entries.iter().enumerate() {
            let full_u32 = Utf32Str::new(&entry.rel_path, &mut fuzzy.utf32_buf);
            let Some(full_score) = pattern.score(full_u32, &mut fuzzy.matcher) else {
                continue;
            };

            let file_name = entry.file_name();
            let fn_u32 = Utf32Str::new(file_name, &mut fuzzy.utf32_buf);
            let fn_score = pattern.score(fn_u32, &mut fuzzy.matcher);

            let (combined_score, matched_in_filename) = if let Some(fs) = fn_score {
                let mut bonus = FILENAME_FULL_MATCH_BONUS.saturating_add(fs);
                if let Some(q_lower) = &single_atom_lower {
                    let fn_lower = file_name.to_ascii_lowercase();
                    let stem = Path::new(&fn_lower)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(fn_lower.as_str());
                    if fn_lower == *q_lower || stem == *q_lower {
                        bonus = bonus.saturating_add(FILENAME_EXACT_STEM_BONUS);
                    } else if fn_lower.starts_with(q_lower.as_str()) {
                        bonus = bonus.saturating_add(FILENAME_PREFIX_BONUS);
                    }
                }
                (full_score.saturating_add(bonus), true)
            } else {
                // Multi-segment query (e.g. `core doc` or `core/doc`): reward when the last
                // atom lands inside the filename.
                let mut score = full_score;
                if let Some(atom) = last_atom
                    && atom.score(fn_u32, &mut fuzzy.matcher).is_some()
                {
                    score = score.saturating_add(FILENAME_LAST_ATOM_BONUS);
                }
                (score, false)
            };

            candidates.push(Candidate {
                idx,
                score: combined_score,
                matched_in_filename,
                file_name_len: file_name.len(),
                path_len: entry.rel_path.len(),
            });
        }

        let cmp_cand = |a: &Candidate, b: &Candidate| {
            Reverse(a.score)
                .cmp(&Reverse(b.score))
                .then_with(|| a.file_name_len.cmp(&b.file_name_len))
                .then_with(|| a.path_len.cmp(&b.path_len))
                .then_with(|| {
                    self.entries[a.idx]
                        .rel_path
                        .cmp(&self.entries[b.idx].rel_path)
                })
        };

        if candidates.len() > limit {
            candidates.select_nth_unstable_by(limit, cmp_cand);
            candidates.truncate(limit);
        }
        candidates.sort_unstable_by(cmp_cand);

        // Compute highlight indices ONLY for the winning top-N candidates.
        let mut results = Vec::with_capacity(candidates.len());
        let mut indices_scratch = Vec::new();

        for cand in candidates {
            let entry = &self.entries[cand.idx];
            indices_scratch.clear();

            if cand.matched_in_filename {
                let fn_u32 = Utf32Str::new(entry.file_name(), &mut fuzzy.utf32_buf);
                let _ = pattern.indices(fn_u32, &mut fuzzy.matcher, &mut indices_scratch);
                let offset = entry.file_name_char_start;
                for i in &mut indices_scratch {
                    *i += offset;
                }
            } else {
                let full_u32 = Utf32Str::new(&entry.rel_path, &mut fuzzy.utf32_buf);
                let _ = pattern.indices(full_u32, &mut fuzzy.matcher, &mut indices_scratch);
            }

            indices_scratch.sort_unstable();
            indices_scratch.dedup();

            results.push(FileMatch {
                abs_path: self.root.join(&*entry.rel_path),
                rel_path: entry.rel_path.to_string(),
                score: cand.score,
                matched_indices: indices_scratch.clone(),
            });
        }

        results
    }
}

struct IndexVisitorBuilder<'a> {
    root: &'a Path,
    collected: &'a Mutex<Vec<IndexedEntry>>,
}

struct IndexVisitor<'a> {
    root: &'a Path,
    collected: &'a Mutex<Vec<IndexedEntry>>,
    local: Vec<IndexedEntry>,
}

impl<'s> ParallelVisitorBuilder<'s> for IndexVisitorBuilder<'s> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(IndexVisitor {
            root: self.root,
            collected: self.collected,
            local: Vec::new(),
        })
    }
}

impl ParallelVisitor for IndexVisitor<'_> {
    fn visit(&mut self, result: Result<DirEntry, ignore::Error>) -> WalkState {
        let Ok(entry) = result else {
            return WalkState::Continue;
        };
        if entry.depth() == 0 {
            return WalkState::Continue;
        }

        let is_file = entry
            .file_type()
            .is_some_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()));
        if !is_file {
            return WalkState::Continue;
        }

        if let Ok(rel) = entry.path().strip_prefix(self.root) {
            let norm = normalize_rel_path(rel);
            if !norm.is_empty() {
                self.local.push(IndexedEntry::new(norm));
            }
        }
        WalkState::Continue
    }
}

impl Drop for IndexVisitor<'_> {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            let mut guard = self.collected.lock().unwrap_or_else(|e| e.into_inner());
            guard.append(&mut self.local);
        }
    }
}

fn collect_files_parallel(
    workspace_root: &Path,
    options: &FileIndexOptions,
) -> Vec<IndexedEntry> {
    let ignore_cfg = options.to_ignore_config();
    let mut wb = configure_walk_builder(workspace_root, &ignore_cfg);

    let extra_gi = if options.respect_gitignore {
        build_extra_gitignore(workspace_root, &options.extra_ignore_globs).map(Arc::new)
    } else {
        None
    };

    wb.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if is_git_dir_name(entry.file_name()) {
            return false;
        }
        if let Some(extra) = &extra_gi {
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            if extra.matched(entry.path(), is_dir).is_ignore() {
                return false;
            }
        }
        true
    });

    let collected = Mutex::new(Vec::new());
    let mut builder = IndexVisitorBuilder {
        root: workspace_root,
        collected: &collected,
    };
    wb.build_parallel().visit(&mut builder);

    let mut entries = collected.into_inner().unwrap_or_else(|e| e.into_inner());
    entries.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
    entries.dedup_by(|a, b| a.rel_path == b.rel_path);
    entries.shrink_to_fit();
    entries
}

/// Walks a newly appeared subdirectory incrementally while respecting workspace-level ignore rules.
fn collect_subdir_files(
    workspace_root: &Path,
    subdir: &Path,
    matcher: &mut WorkspaceIgnoreMatcher,
) -> Vec<IndexedEntry> {
    let mut out = Vec::new();
    let mut stack = vec![subdir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let Ok(rel_dir) = dir.strip_prefix(workspace_root) else {
            continue;
        };
        if !rel_dir.as_os_str().is_empty() && matcher.is_ignored(rel_dir, true) {
            continue;
        }

        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };

        for item in rd.flatten() {
            let file_name = item.file_name();
            if is_git_dir_name(&file_name) {
                continue;
            }
            let path = item.path();
            let Ok(rel) = path.strip_prefix(workspace_root) else {
                continue;
            };
            let Ok(ft) = item.file_type() else {
                continue;
            };
            let is_symlink = ft.is_symlink();
            let is_dir = if is_symlink {
                std::fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false)
            } else {
                ft.is_dir()
            };

            if is_dir {
                if !is_symlink && !matcher.is_ignored(rel, true) {
                    stack.push(path);
                }
            } else {
                let is_file = ft.is_file() || (is_symlink && path.is_file());
                if is_file && !matcher.is_ignored(rel, false) {
                    let norm = normalize_rel_path(rel);
                    if !norm.is_empty() {
                        out.push(IndexedEntry::new(norm));
                    }
                }
            }
        }
    }

    out
}

/// Converts a relative path into forward-slash normalized UTF-8 text.
fn normalize_rel_path(rel: &Path) -> String {
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let std::path::Component::Normal(seg) = comp {
            parts.push(seg.to_string_lossy());
        }
    }
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher::WorktreeChange;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn builds_index_respecting_gitignore_and_hiding_dot_git() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::create_dir_all(root.join(".git/objects")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join("target/debug/bin"), "").unwrap();
        fs::create_dir_all(root.join("crates/core/src")).unwrap();
        fs::write(root.join("crates/core/src/document.rs"), "").unwrap();
        fs::write(root.join("crates/core/src/debug.log"), "").unwrap();
        fs::write(root.join("Cargo.toml"), "").unwrap();
        fs::write(root.join(".env"), "").unwrap();
        fs::write(root.join("scratch.bak"), "").unwrap();

        let opts = FileIndexOptions {
            show_hidden: true,
            respect_gitignore: true,
            git_global: false,
            extra_ignore_globs: vec!["*.bak".to_string()],
        };
        let index = FileIndex::build(root, opts);
        let paths: Vec<_> = index.iter_rel_paths().collect();

        assert!(paths.contains(&"Cargo.toml"));
        assert!(paths.contains(&"crates/core/src/document.rs"));
        assert!(paths.contains(&".env"));
        assert!(paths.contains(&".gitignore"));
        assert!(!paths.iter().any(|p| p.starts_with(".git/")));
        assert!(!paths.iter().any(|p| p.starts_with("target/")));
        assert!(!paths.contains(&"crates/core/src/debug.log"));
        assert!(!paths.contains(&"scratch.bak"));
    }

    #[test]
    fn incremental_watch_batch_updates_index() {
        let dir = tempdir().unwrap();
        let root = canonicalize_or_keep(dir.path());
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.rs"), "").unwrap();
        fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();

        let opts = FileIndexOptions {
            git_global: false,
            ..Default::default()
        };
        let mut index = FileIndex::build(&root, opts);
        assert!(index.iter_rel_paths().any(|p| p == "src/a.rs"));

        // Create a file and a nested directory
        fs::write(root.join("src/b.rs"), "").unwrap();
        fs::write(root.join("src/skip.tmp"), "").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("sub/c.rs"), "").unwrap();
        fs::write(root.join("sub/ignored.tmp"), "").unwrap();

        let batch = WatchBatch {
            worktree: vec![
                WorktreeChange {
                    abs_path: root.join("src/b.rs"),
                    rel_path: PathBuf::from("src/b.rs"),
                    kind: PathChangeKind::Created,
                },
                WorktreeChange {
                    abs_path: root.join("src/skip.tmp"),
                    rel_path: PathBuf::from("src/skip.tmp"),
                    kind: PathChangeKind::Created,
                },
                WorktreeChange {
                    abs_path: root.join("sub"),
                    rel_path: PathBuf::from("sub"),
                    kind: PathChangeKind::Created,
                },
            ],
            git_meta: Vec::new(),
            needs_rescan: false,
        };
        let stats = index.apply_watch_batch(&batch);
        assert!(!stats.rebuilt);
        assert_eq!(stats.added, 2); // src/b.rs and sub/c.rs; *.tmp skipped
        assert!(index.iter_rel_paths().any(|p| p == "src/b.rs"));
        assert!(index.iter_rel_paths().any(|p| p == "sub/c.rs"));
        assert!(!index.iter_rel_paths().any(|p| p.ends_with(".tmp")));

        // Rename src/a.rs -> src/a_renamed.rs and remove `sub/`
        fs::rename(root.join("src/a.rs"), root.join("src/a_renamed.rs")).unwrap();
        fs::remove_dir_all(root.join("sub")).unwrap();

        let batch2 = WatchBatch {
            worktree: vec![
                WorktreeChange {
                    abs_path: root.join("src/a.rs"),
                    rel_path: PathBuf::from("src/a.rs"),
                    kind: PathChangeKind::Renamed,
                },
                WorktreeChange {
                    abs_path: root.join("src/a_renamed.rs"),
                    rel_path: PathBuf::from("src/a_renamed.rs"),
                    kind: PathChangeKind::Renamed,
                },
                WorktreeChange {
                    abs_path: root.join("sub"),
                    rel_path: PathBuf::from("sub"),
                    kind: PathChangeKind::Removed,
                },
            ],
            git_meta: Vec::new(),
            needs_rescan: false,
        };
        let stats2 = index.apply_watch_batch(&batch2);
        assert_eq!(stats2.added, 1);
        assert_eq!(stats2.removed, 2);
        assert!(!index.iter_rel_paths().any(|p| p == "src/a.rs"));
        assert!(index.iter_rel_paths().any(|p| p == "src/a_renamed.rs"));
        assert!(!index.iter_rel_paths().any(|p| p.starts_with("sub/")));
    }

    #[test]
    fn fuzzy_ranking_prefers_filename_matches_and_returns_valid_char_indices() {
        let dir = tempdir().unwrap();
        let mut index = FileIndex::empty(dir.path(), FileIndexOptions::default());
        for p in [
            "docs/readme.md",
            "docs/guide/intro.md",
            "crates/core/src/document.rs",
            "crates/core/src/my_document_helper.rs",
            "crates/app/src/panels/file_tree.rs",
            "src/modules/utils.rs",
            "crates/core/src/mod.rs",
            "中文目录/文档.rs",
        ] {
            index.insert_file(p);
        }

        let mut fuzzy = FuzzyMatcher::new();

        // 1. Filename match beats directory-only match
        let hits = index.search_with("mod", 10, &mut fuzzy);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].rel_path, "crates/core/src/mod.rs");

        // 2. Prefix/exact-stem filename match beats directory match & longer filename
        let doc_hits = index.search_with("doc", 10, &mut fuzzy);
        assert!(doc_hits.len() >= 3);
        assert_eq!(doc_hits[0].rel_path, "crates/core/src/document.rs");
        // Matched indices should highlight `doc` inside `document.rs` (char offset 16..19).
        assert_eq!(doc_hits[0].matched_indices, vec![16, 17, 18]);

        // 3. Multi-word path query matches across directory + filename
        let path_hits = index.search_with("core doc", 5, &mut fuzzy);
        assert!(!path_hits.is_empty());
        assert_eq!(path_hits[0].rel_path, "crates/core/src/document.rs");
        assert_highlighted_chars_match(&path_hits[0], "coredoc");

        // 4. Unicode / Chinese path char indices are valid char offsets
        let zh_hits = index.search_with("文档", 5, &mut fuzzy);
        assert_eq!(zh_hits.len(), 1);
        assert_eq!(zh_hits[0].rel_path, "中文目录/文档.rs");
        assert_eq!(zh_hits[0].matched_indices, vec![5, 6]);

        // 5. Empty query respects limit and returns empty highlight indices
        let empty_hits = index.search_with("", 3, &mut fuzzy);
        assert_eq!(empty_hits.len(), 3);
        assert!(empty_hits.iter().all(|m| m.matched_indices.is_empty()));
    }

    fn assert_highlighted_chars_match(hit: &FileMatch, expected_lower_chars: &str) {
        let chars: Vec<char> = hit.rel_path.chars().collect();
        let highlighted: String = hit
            .matched_indices
            .iter()
            .map(|&idx| chars[idx as usize].to_ascii_lowercase())
            .collect();
        assert_eq!(
            highlighted, expected_lower_chars,
            "path={} indices={:?}",
            hit.rel_path, hit.matched_indices
        );
    }
}

