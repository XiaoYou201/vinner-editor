//! Lazy single-directory file tree listing with `.gitignore` support and natural sorting.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use thiserror::Error;

use crate::ignore_rules::{
    IgnoreConfig, WorkspaceIgnoreMatcher, canonicalize_or_keep, is_git_dir_name,
};
use crate::settings::Settings;

/// Errors returned by [`FsTree`] and [`list_dir`].
#[derive(Debug, Error)]
pub enum FsTreeError {
    /// Target directory is outside the configured workspace root.
    #[error("directory {dir} is outside workspace root {root}")]
    OutsideRoot { root: PathBuf, dir: PathBuf },
    /// Filesystem I/O failure while reading directory entries.
    #[error("failed to read directory {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Options controlling [`FsTree`] filtering behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsTreeOptions {
    /// Show dotfiles and dot-directories (default: `true`). `.git` is ALWAYS hidden.
    pub show_hidden: bool,
    /// Include files ignored by `.gitignore` / `.ignore` / global gitignore / `extra_ignore_globs`
    /// (default: `false`). When `true`, ignored items are returned with [`FsTreeEntry::is_ignored`]
    /// set to `true` so the UI can dim them.
    pub show_ignored: bool,
    /// Whether global gitignore (`core.excludesFile` / `~/.config/git/ignore`) is consulted.
    pub git_global: bool,
    /// Extra gitignore-style glob patterns from settings.
    pub extra_ignore_globs: Vec<String>,
}

impl Default for FsTreeOptions {
    fn default() -> Self {
        Self {
            show_hidden: true,
            show_ignored: false,
            git_global: true,
            extra_ignore_globs: Vec::new(),
        }
    }
}

impl FsTreeOptions {
    /// Derives [`FsTreeOptions`] from user [`Settings`].
    pub fn from_settings(settings: &Settings) -> Self {
        Self {
            show_hidden: settings.show_hidden_files,
            show_ignored: settings.show_ignored_files,
            git_global: true,
            extra_ignore_globs: settings.extra_ignore_globs.clone(),
        }
    }
}

/// A single child entry returned when expanding a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsTreeEntry {
    /// Final file or directory name (lossy UTF-8 if non-UTF-8 on Unix).
    pub name: String,
    /// Absolute path on disk.
    pub abs_path: PathBuf,
    /// Path relative to the workspace root.
    pub rel_path: PathBuf,
    /// `true` for directories (including symlinks targeting a directory).
    pub is_dir: bool,
    /// `true` if the directory entry itself is a symbolic link.
    pub is_symlink: bool,
    /// `true` if the entry matches gitignore / `.ignore` / `extra_ignore_globs`.
    /// Always `false` when `show_ignored` is `false`.
    pub is_ignored: bool,
}

/// Stateful, thread-safe lazy directory lister rooted at a workspace directory.
///
/// Caches compiled ancestor `.gitignore` matchers across expansions so opening
/// multiple nested directories avoids re-reading root ignore files.
#[derive(Debug)]
pub struct FsTree {
    root: PathBuf,
    raw_root: PathBuf,
    options: FsTreeOptions,
    matcher: Mutex<WorkspaceIgnoreMatcher>,
}

impl FsTree {
    /// Creates a new [`FsTree`] rooted at `workspace_root`.
    pub fn new(workspace_root: impl AsRef<Path>, options: FsTreeOptions) -> Self {
        let raw_root = workspace_root.as_ref().to_path_buf();
        let root = canonicalize_or_keep(&raw_root);
        // Always evaluate ignore rules with `show_hidden: true` so `is_ignored` specifically
        // reflects ignore rules, while `options.show_hidden` is applied explicitly below.
        let ignore_cfg = IgnoreConfig {
            show_hidden: true,
            respect_gitignore: true,
            git_global: options.git_global,
            extra_ignore_globs: options.extra_ignore_globs.clone(),
        };
        let matcher = WorkspaceIgnoreMatcher::new(root.clone(), ignore_cfg);
        Self {
            root,
            raw_root,
            options,
            matcher: Mutex::new(matcher),
        }
    }

    /// Returns the canonicalized workspace root path.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the active [`FsTreeOptions`].
    pub fn options(&self) -> &FsTreeOptions {
        &self.options
    }

    /// Reloads cached `.gitignore` / `.ignore` rules from disk.
    ///
    /// Call this when the workspace watcher reports edits to `.gitignore`, `.ignore`,
    /// or `.git/info/exclude`.
    pub fn reload_ignore_rules(&self) {
        let mut guard = self.matcher.lock().unwrap_or_else(|e| e.into_inner());
        guard.reload();
    }

    /// Lists the immediate children of ONE directory `dir` (no recursion).
    ///
    /// `dir` may be either an absolute path inside [`FsTree::root`] or a path
    /// relative to [`FsTree::root`] (pass `Path::new("")` or `self.root()` for the root).
    ///
    /// Results are sorted directories-first, then case-insensitive natural order
    /// (`file2` < `file10`).
    pub fn list_dir(&self, dir: impl AsRef<Path>) -> Result<Vec<FsTreeEntry>, FsTreeError> {
        let (abs_dir, rel_dir) = self.resolve_dir(dir.as_ref())?;
        let read_dir = fs::read_dir(&abs_dir).map_err(|source| FsTreeError::Io {
            path: abs_dir.clone(),
            source,
        })?;

        let mut matcher = self.matcher.lock().unwrap_or_else(|e| e.into_inner());
        let mut entries = Vec::new();

        for item in read_dir {
            let entry = match item {
                Ok(e) => e,
                Err(err) => {
                    tracing::debug!(dir = %abs_dir.display(), error = %err, "skipping unreadable dir entry");
                    continue;
                }
            };

            let file_name_os = entry.file_name();
            // Always hide `.git` regardless of `show_hidden` / `show_ignored`.
            if is_git_dir_name(&file_name_os) {
                continue;
            }

            let name = file_name_os.to_string_lossy().into_owned();
            if !self.options.show_hidden && name.starts_with('.') {
                continue;
            }

            let abs_path = entry.path();
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) => {
                    tracing::debug!(path = %abs_path.display(), error = %err, "skipping entry with unreadable file_type");
                    continue;
                }
            };

            let is_symlink = ft.is_symlink();
            // Avoid extra `stat()` syscalls for regular files/dirs; only follow symlinks.
            let is_dir = if is_symlink {
                fs::metadata(&abs_path).map(|m| m.is_dir()).unwrap_or(false)
            } else {
                ft.is_dir()
            };

            let rel_path = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&file_name_os)
            } else {
                rel_dir.join(&file_name_os)
            };

            let is_ignored = matcher.is_ignored(&rel_path, is_dir);
            if is_ignored && !self.options.show_ignored {
                continue;
            }

            entries.push(FsTreeEntry {
                name,
                abs_path,
                rel_path,
                is_dir,
                is_symlink,
                is_ignored,
            });
        }

        drop(matcher);

        entries.sort_unstable_by(cmp_entries);
        Ok(entries)
    }

    fn resolve_dir(&self, dir: &Path) -> Result<(PathBuf, PathBuf), FsTreeError> {
        if !dir.is_absolute() {
            let rel = normalize_relative_within_root(dir).ok_or_else(|| FsTreeError::OutsideRoot {
                root: self.root.clone(),
                dir: dir.to_path_buf(),
            })?;
            let abs = if rel.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.root.join(&rel)
            };
            return Ok((abs, rel));
        }

        // Prefer lexical prefix match against `root` or `raw_root` first so expanding a
        // symlinked directory inside the workspace keeps its workspace-relative path.
        if let Ok(rel) = dir.strip_prefix(&self.root)
            && let Some(clean_rel) = normalize_relative_within_root(rel)
        {
            let abs = if clean_rel.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.root.join(&clean_rel)
            };
            return Ok((abs, clean_rel));
        }
        if let Ok(rel) = dir.strip_prefix(&self.raw_root)
            && let Some(clean_rel) = normalize_relative_within_root(rel)
        {
            let abs = if clean_rel.as_os_str().is_empty() {
                self.root.clone()
            } else {
                self.root.join(&clean_rel)
            };
            return Ok((abs, clean_rel));
        }

        let canonical = canonicalize_or_keep(dir);
        if let Ok(rel) = canonical.strip_prefix(&self.root) {
            let rel = rel.to_path_buf();
            return Ok((canonical, rel));
        }
        Err(FsTreeError::OutsideRoot {
            root: self.root.clone(),
            dir: dir.to_path_buf(),
        })
    }
}

fn normalize_relative_within_root(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut rel = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => rel.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(rel)
}

/// One-shot convenience wrapper to list a single directory inside `workspace_root`.
///
/// For repeated lazy expansions of the same workspace, prefer constructing an [`FsTree`]
/// once and reusing it.
pub fn list_dir(
    workspace_root: impl AsRef<Path>,
    dir: impl AsRef<Path>,
    options: &FsTreeOptions,
) -> Result<Vec<FsTreeEntry>, FsTreeError> {
    let tree = FsTree::new(workspace_root, options.clone());
    tree.list_dir(dir)
}

fn cmp_entries(a: &FsTreeEntry, b: &FsTreeEntry) -> Ordering {
    // Directories first (`true` before `false`).
    b.is_dir
        .cmp(&a.is_dir)
        .then_with(|| natural_cmp_ignore_case(&a.name, &b.name))
}

/// Case-insensitive natural sort comparator (`file2` < `file10`).
///
/// Compares ASCII digit runs numerically without integer overflow (handles arbitrary length),
/// compares non-digit characters case-insensitively, and breaks exact ties with standard
/// byte-order comparison to guarantee a strict total order.
pub fn natural_cmp_ignore_case(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ca), Some(cb)) if ca.is_ascii_digit() && cb.is_ascii_digit() => {
                let ord = cmp_digit_runs(&mut ia, &mut ib);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), Some(_)) => {
                let ca = ia.next().unwrap();
                let cb = ib.next().unwrap();
                let ord = cmp_char_ignore_case(ca, cb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn cmp_char_ignore_case(a: char, b: char) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        return a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
    }
    a.to_lowercase().cmp(b.to_lowercase())
}

fn cmp_digit_runs(
    ia: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ib: &mut std::iter::Peekable<std::str::Chars<'_>>,
) -> Ordering {
    // Skip leading zeros so "02" and "2" compare numerically equal in the primary pass.
    while ia.peek() == Some(&'0') {
        ia.next();
    }
    while ib.peek() == Some(&'0') {
        ib.next();
    }

    let mut first_diff = Ordering::Equal;
    loop {
        let da = ia.peek().copied().filter(char::is_ascii_digit);
        let db = ib.peek().copied().filter(char::is_ascii_digit);
        match (da, db) {
            (Some(ca), Some(cb)) => {
                ia.next();
                ib.next();
                if first_diff == Ordering::Equal && ca != cb {
                    first_diff = ca.cmp(&cb);
                }
            }
            (Some(_), None) => {
                // `a` has more significant digits => strictly larger number.
                while ia.peek().is_some_and(char::is_ascii_digit) {
                    ia.next();
                }
                return Ordering::Greater;
            }
            (None, Some(_)) => {
                while ib.peek().is_some_and(char::is_ascii_digit) {
                    ib.next();
                }
                return Ordering::Less;
            }
            (None, None) => return first_diff,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn natural_sort_order_and_dirs_first() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::create_dir(root.join("zeta_dir")).unwrap();
        fs::create_dir(root.join("Alpha_dir")).unwrap();
        fs::create_dir(root.join("dir2")).unwrap();
        fs::create_dir(root.join("dir10")).unwrap();

        for name in [
            "file10.rs",
            "file2.rs",
            "file1.rs",
            "File20.rs",
            "alpha.rs",
            "Beta.rs",
            ".env",
        ] {
            fs::write(root.join(name), "").unwrap();
        }

        let opts = FsTreeOptions {
            git_global: false,
            ..Default::default()
        };
        let entries = list_dir(root, "", &opts).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();

        assert_eq!(
            names,
            vec![
                "Alpha_dir",
                "dir2",
                "dir10",
                "zeta_dir",
                ".env",
                "alpha.rs",
                "Beta.rs",
                "file1.rs",
                "file2.rs",
                "file10.rs",
                "File20.rs",
            ]
        );
        assert!(entries[..4].iter().all(|e| e.is_dir));
        assert!(entries[4..].iter().all(|e| !e.is_dir));
    }

    #[test]
    fn natural_sort_handles_huge_numbers_and_leading_zeros() {
        let mut items = vec![
            "item1000000000000000000000000000000",
            "item999999999999999999999999999999",
            "item2",
            "item02",
            "item10",
        ];
        items.sort_by(|a, b| natural_cmp_ignore_case(a, b));
        assert_eq!(
            items,
            vec![
                "item02",
                "item2",
                "item10",
                "item999999999999999999999999999999",
                "item1000000000000000000000000000000",
            ]
        );
    }

    #[test]
    fn respects_gitignore_always_hides_dot_git_and_supports_show_ignored() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::write(root.join(".ignore"), "scratch.tmp\n").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/main.rs"), "").unwrap();
        fs::write(root.join("src/debug.log"), "").unwrap();
        fs::write(root.join("scratch.tmp"), "").unwrap();
        fs::write(root.join(".env"), "").unwrap();

        let opts = FsTreeOptions {
            show_hidden: true,
            show_ignored: false,
            git_global: false,
            extra_ignore_globs: vec!["*.bak".to_string()],
        };
        fs::write(root.join("old.bak"), "").unwrap();

        let tree = FsTree::new(root, opts);

        // Root listing hides `.git`, `target`, `scratch.tmp`, `old.bak`; shows `.gitignore`, `.ignore`, `.env`, `src`.
        let root_entries = tree.list_dir("").unwrap();
        let root_names: Vec<_> = root_entries.iter().map(|e| e.name.as_str()).collect();
        assert!(!root_names.contains(&".git"));
        assert!(!root_names.contains(&"target"));
        assert!(!root_names.contains(&"scratch.tmp"));
        assert!(!root_names.contains(&"old.bak"));
        assert!(root_names.contains(&".env"));
        assert!(root_names.contains(&".gitignore"));
        assert!(root_names.contains(&"src"));

        // Subdirectory lazy expand inherits parent `.gitignore` (`*.log` hidden inside `src/`).
        let src_entries = tree.list_dir("src").unwrap();
        let src_names: Vec<_> = src_entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(src_names, vec!["main.rs"]);
        assert_eq!(src_entries[0].rel_path, PathBuf::from("src/main.rs"));

        // With `show_ignored = true`: `target` and `old.bak` appear marked `is_ignored = true`,
        // while `.git` STILL stays hidden.
        let show_ign_tree = FsTree::new(
            root,
            FsTreeOptions {
                show_hidden: true,
                show_ignored: true,
                git_global: false,
                extra_ignore_globs: vec!["*.bak".to_string()],
            },
        );
        let all_entries = show_ign_tree.list_dir(root).unwrap();
        assert!(!all_entries.iter().any(|e| e.name == ".git"));
        let target = all_entries.iter().find(|e| e.name == "target").unwrap();
        assert!(target.is_ignored);
        assert!(target.is_dir);
        let bak = all_entries.iter().find(|e| e.name == "old.bak").unwrap();
        assert!(bak.is_ignored);
        let src = all_entries.iter().find(|e| e.name == "src").unwrap();
        assert!(!src.is_ignored);
    }

    #[cfg(unix)]
    #[test]
    fn detects_symlinks_to_files_and_dirs() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("real_dir")).unwrap();
        fs::write(root.join("real_file.txt"), "hi").unwrap();
        symlink(root.join("real_dir"), root.join("link_dir")).unwrap();
        symlink(root.join("real_file.txt"), root.join("link_file")).unwrap();

        let opts = FsTreeOptions {
            git_global: false,
            ..Default::default()
        };
        let entries = list_dir(root, "", &opts).unwrap();

        let link_dir = entries.iter().find(|e| e.name == "link_dir").unwrap();
        assert!(link_dir.is_symlink);
        assert!(link_dir.is_dir);

        let link_file = entries.iter().find(|e| e.name == "link_file").unwrap();
        assert!(link_file.is_symlink);
        assert!(!link_file.is_dir);
    }

    #[test]
    fn hides_dotfiles_when_show_hidden_is_false() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".secret"), "").unwrap();
        fs::write(root.join("visible.rs"), "").unwrap();

        let opts = FsTreeOptions {
            show_hidden: false,
            show_ignored: false,
            git_global: false,
            extra_ignore_globs: Vec::new(),
        };
        let entries = list_dir(root, "", &opts).unwrap();
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["visible.rs"]);
    }
}
