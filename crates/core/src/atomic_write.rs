//! Shared atomic file write helper (temp file in same directory + fsync + rename).

use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tempfile::Builder;

/// Resolves the actual target path to replace when saving `path`.
///
/// If `path` is an existing symlink whose target can be canonicalized, we write
/// atomically to the resolved target so the symlink itself is preserved.
pub(crate) fn resolve_save_target(path: &Path) -> PathBuf {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
        && let Ok(target) = fs::canonicalize(path)
    {
        return target;
    }
    path.to_path_buf()
}

/// Atomically writes `bytes` to `path` via a temporary file in the same
/// directory, `sync_all`, permission preservation, and atomic rename.
///
/// Returns the resolved path that was written.
pub(crate) fn write_atomic(
    path: &Path,
    bytes: &[u8],
    preserve_permissions: bool,
) -> io::Result<PathBuf> {
    let target = resolve_save_target(path);
    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };

    let existing_perms: Option<Permissions> = if preserve_permissions {
        fs::metadata(&target).ok().map(|m| m.permissions())
    } else {
        None
    };

    let mut tmp = Builder::new().prefix(".vinner-tmp-").tempfile_in(parent)?;

    tmp.as_file_mut().write_all(bytes)?;
    tmp.as_file_mut().flush()?;

    if let Some(perms) = existing_perms {
        tmp.as_file().set_permissions(perms)?;
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `NamedTempFile` defaults to 0o600; for brand-new user files, use standard 0o644
            // unless the caller opted out of permission handling (e.g. config files still fine at 0o644).
            let _ = tmp.as_file().set_permissions(Permissions::from_mode(0o644));
        }
    }

    tmp.as_file().sync_all()?;

    tmp.persist(&target).map_err(|err| err.error)?;

    // Best-effort directory fsync for durability of the directory entry rename.
    #[cfg(unix)]
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }

    Ok(target)
}
