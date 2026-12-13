//! Include/exclude glob compilation and path matching for `vinner-search`.

use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::SearchError;

/// Compiled include and exclude glob sets.
///
/// Evaluated *after* `.gitignore` rules so `include_globs` never unintentionally
/// whitelists gitignored files (such as `target/**/*.rs`), while `exclude_globs`
/// can prune entire directories early during traversal.
#[derive(Debug, Clone)]
pub(crate) struct GlobFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl GlobFilter {
    pub(crate) fn compile(
        include_globs: &[String],
        exclude_globs: &[String],
    ) -> Result<Self, SearchError> {
        let include = compile_set(include_globs, false)?;
        let exclude = compile_set(exclude_globs, true)?;
        Ok(Self { include, exclude })
    }

    /// Returns `true` if `rel_path` matches any exclude glob.
    pub(crate) fn is_excluded(&self, rel_path: &Path) -> bool {
        self.exclude
            .as_ref()
            .is_some_and(|set| set.is_match(rel_path))
    }

    /// Returns `true` if `rel_path` passes `include_globs` (or if `include_globs` is empty).
    pub(crate) fn is_included(&self, rel_path: &Path) -> bool {
        self.include
            .as_ref()
            .is_none_or(|set| set.is_match(rel_path))
    }
}

fn compile_set(patterns: &[String], expand_dir_subtrees: bool) -> Result<Option<GlobSet>, SearchError> {
    let mut builder = GlobSetBuilder::new();
    let mut count = 0usize;

    for raw in patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        let dir_only = trimmed.ends_with('/');
        let anchored = trimmed.starts_with('/') || trimmed.starts_with("./");
        let cleaned = trimmed
            .trim_start_matches("./")
            .trim_start_matches('/')
            .trim_end_matches('/');

        if cleaned.is_empty() {
            continue;
        }

        let has_slash = cleaned.contains('/');
        let base_pattern = if !anchored && !has_slash {
            format!("**/{cleaned}")
        } else {
            cleaned.to_owned()
        };

        add_glob(&mut builder, raw, &base_pattern)?;
        count += 1;

        if expand_dir_subtrees && (dir_only || !base_pattern.ends_with("/**")) {
            // Also match descendants when an exclude pattern names a directory
            // (e.g. `vendor`, `vendor/`, or `crates/generated/`).
            let subtree_pattern = format!("{base_pattern}/**");
            add_glob(&mut builder, raw, &subtree_pattern)?;
        }
    }

    if count == 0 {
        return Ok(None);
    }

    builder
        .build()
        .map(Some)
        .map_err(|err| SearchError::InvalidGlob {
            pattern: patterns.join(", "),
            message: err.to_string(),
        })
}

fn add_glob(builder: &mut GlobSetBuilder, original: &str, pattern: &str) -> Result<(), SearchError> {
    let glob = GlobBuilder::new(pattern)
        .literal_separator(true)
        .build()
        .map_err(|err| SearchError::InvalidGlob {
            pattern: original.to_owned(),
            message: err.to_string(),
        })?;
    builder.add(glob);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn include_and_exclude_globs_handle_nested_and_anchored_paths() {
        let filter = GlobFilter::compile(
            &["*.rs".into(), "docs/**/*.md".into()],
            &["target/".into(), "*.gen.rs".into(), "vendor".into()],
        )
        .unwrap();

        assert!(filter.is_included(Path::new("lib.rs")));
        assert!(filter.is_included(Path::new("src/main.rs")));
        assert!(filter.is_included(Path::new("docs/guide/intro.md")));
        assert!(!filter.is_included(Path::new("Cargo.toml")));

        assert!(filter.is_excluded(Path::new("target")));
        assert!(filter.is_excluded(Path::new("target/debug/main.rs")));
        assert!(filter.is_excluded(Path::new("src/schema.gen.rs")));
        assert!(filter.is_excluded(Path::new("vendor/foo.rs")));
        assert!(!filter.is_excluded(Path::new("src/main.rs")));
    }

    #[test]
    fn anchored_pattern_only_matches_workspace_root() {
        let filter = GlobFilter::compile(&["/src/*.rs".into()], &[]).unwrap();
        assert!(filter.is_included(Path::new("src/lib.rs")));
        assert!(!filter.is_included(Path::new("src/nested/lib.rs")));
        assert!(!filter.is_included(Path::new("crates/src/lib.rs")));
    }

    #[test]
    fn invalid_glob_returns_error() {
        let err = GlobFilter::compile(&["[unclosed".into()], &[]).unwrap_err();
        assert!(matches!(err, SearchError::InvalidGlob { .. }));
    }
}
