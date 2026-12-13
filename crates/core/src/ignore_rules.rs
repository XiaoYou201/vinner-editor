//! Shared ignore-rule helpers used consistently by `fs_tree`, `watcher`, and `file_index`.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{IncrementalIgnore, WalkBuilder};

/// Options controlling how ignore rules are evaluated relative to a workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IgnoreConfig {
    /// Whether dotfiles / dot-directories (other than `.git`) are shown.
    pub show_hidden: bool,
    /// Whether `.gitignore` / `.ignore` / `.git/info/exclude` / global gitignore are respected.
    pub respect_gitignore: bool,
    /// Whether global gitignore (`core.excludesFile` / `~/.config/git/ignore`) is consulted
    /// when `respect_gitignore` is true.
    pub git_global: bool,
    /// Extra gitignore-style patterns from user settings (always applied when `respect_gitignore` is true).
    pub extra_ignore_globs: Vec<String>,
}

impl Default for IgnoreConfig {
    fn default() -> Self {
        Self {
            show_hidden: true,
            respect_gitignore: true,
            git_global: true,
            extra_ignore_globs: Vec::new(),
        }
    }
}

/// Returns `true` if `name` is `.git`.
#[inline]
pub(crate) fn is_git_dir_name(name: &OsStr) -> bool {
    name == OsStr::new(".git")
}

/// Returns `true` if any component of `rel_path` is `.git`.
pub(crate) fn has_git_component(rel_path: &Path) -> bool {
    rel_path
        .components()
        .any(|c| matches!(c, Component::Normal(name) if is_git_dir_name(name)))
}

/// Returns `true` if `root` is inside a git repository (`.git` exists in `root` or any ancestor).
pub(crate) fn is_inside_git_repo(root: &Path) -> bool {
    let mut cur = Some(root);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return true;
        }
        cur = dir.parent();
    }
    false
}

/// Canonicalizes a path if possible, falling back to the original path.
pub(crate) fn canonicalize_or_keep(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Compiles `extra_ignore_globs` with gitignore semantics rooted at `root`.
///
/// Invalid globs are logged as warnings and skipped rather than failing the whole matcher.
pub(crate) fn build_extra_gitignore(root: &Path, globs: &[String]) -> Option<Gitignore> {
    if globs.is_empty() {
        return None;
    }
    let mut builder = GitignoreBuilder::new(root);
    let mut added = 0usize;
    for raw in globs {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Err(err) = builder.add_line(None, trimmed) {
            tracing::warn!(pattern = %trimmed, error = %err, "ignoring invalid extra ignore glob");
        } else {
            added += 1;
        }
    }
    if added == 0 {
        return None;
    }
    match builder.build() {
        Ok(gi) => Some(gi),
        Err(err) => {
            tracing::warn!(error = %err, "failed to compile extra ignore globs");
            None
        }
    }
}

/// Configures a `WalkBuilder` rooted at `root` according to `config`.
pub(crate) fn configure_walk_builder(root: &Path, config: &IgnoreConfig) -> WalkBuilder {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!config.show_hidden);
    wb.follow_links(false);

    if config.respect_gitignore {
        let in_git = is_inside_git_repo(root);
        wb.git_ignore(true)
            .git_exclude(true)
            .git_global(config.git_global)
            .ignore(true)
            // When inside a git repo, `require_git(true)` + `parents(true)` walks up
            // to the git repo root only. Outside a git repo, disabling `parents` prevents
            // stray `.gitignore` files above the workspace (e.g. in `/tmp` or `$HOME`)
            // from leaking into the workspace while still respecting `.gitignore` inside `root`.
            .require_git(in_git)
            .parents(in_git);
    } else {
        wb.standard_filters(false);
        wb.hidden(!config.show_hidden);
    }

    wb
}

/// Combined incremental path matcher for `fs_tree` and `watcher`.
#[derive(Debug)]
pub(crate) struct WorkspaceIgnoreMatcher {
    root: PathBuf,
    incremental: IncrementalIgnore,
    extra: Option<Gitignore>,
    config: IgnoreConfig,
}

impl WorkspaceIgnoreMatcher {
    pub(crate) fn new(root: PathBuf, config: IgnoreConfig) -> Self {
        let wb = configure_walk_builder(&root, &config);
        let incremental = wb
            .build_matchers()
            .into_iter()
            .next()
            .expect("WalkBuilder with one root yields one IncrementalIgnore");
        let extra = if config.respect_gitignore {
            build_extra_gitignore(&root, &config.extra_ignore_globs)
        } else {
            None
        };
        Self {
            root,
            incremental,
            extra,
            config,
        }
    }

    /// Rebuilds the cached ignore matchers from disk (call after `.gitignore` / `.ignore` edits).
    pub(crate) fn reload(&mut self) {
        *self = Self::new(self.root.clone(), self.config.clone());
    }

    /// Checks whether a root-relative path is ignored by gitignore/ignore/extra-glob/hidden rules.
    ///
    /// Note: `.git` is always treated as ignored by this method.
    pub(crate) fn is_ignored(&mut self, rel_path: &Path, is_dir: bool) -> bool {
        if rel_path.as_os_str().is_empty() {
            return false;
        }
        if has_git_component(rel_path) {
            return true;
        }
        if self.incremental.matched(rel_path, is_dir).is_ignore() {
            return true;
        }
        if let Some(extra) = &self.extra {
            let abs = self.root.join(rel_path);
            if extra.matched_path_or_any_parents(&abs, is_dir).is_ignore() {
                return true;
            }
        }
        false
    }
}
