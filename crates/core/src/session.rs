//! Editor session persistence stored in `~/.config/vinner-editor/session.json`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::atomic_write::write_atomic;
use crate::settings::default_config_dir;

/// Session file name inside the config directory.
pub const SESSION_FILE_NAME: &str = "session.json";

/// Default cap on remembered recent workspace roots.
pub const DEFAULT_MAX_RECENT_ROOTS: usize = 20;

/// Returns `<config_dir>/session.json`.
pub fn session_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SESSION_FILE_NAME)
}

/// Errors that can occur when loading or saving a [`Session`].
#[derive(Debug, Error)]
pub enum SessionError {
    /// Home directory could not be resolved.
    #[error("could not determine home directory for session storage")]
    NoHomeDir,
    /// Underlying filesystem error.
    #[error("I/O error on session file {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// JSON serialization or deserialization error.
    #[error("JSON error on session file {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
}

/// Persisted state for a single open editor tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TabSession {
    /// File path open in this tab.
    pub path: PathBuf,
    /// 0-based cursor line.
    #[serde(default)]
    pub cursor_line: usize,
    /// 0-based cursor column.
    #[serde(default)]
    pub cursor_col: usize,
    /// Vertical scroll offset.
    #[serde(default)]
    pub scroll_y: f32,
    /// Horizontal scroll offset.
    #[serde(default)]
    pub scroll_x: f32,
}

/// Persisted state of one workspace window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct WindowSession {
    /// Workspace root directory shown in the window.
    pub root: PathBuf,
    /// Open editor tabs with cursor and scroll positions.
    #[serde(default)]
    pub open_tabs: Vec<TabSession>,
    /// Path of the active tab, if any.
    #[serde(default)]
    pub active_tab: Option<PathBuf>,
    /// Opaque serialized dock layout (e.g. gpui-kit `DockAreaState`).
    #[serde(default)]
    pub dock_layout: Option<serde_json::Value>,
    /// Window frame as `[x, y, width, height]` in screen points.
    #[serde(default)]
    pub bounds: Option<[f32; 4]>,
}

/// Persisted workspace session state (`~/.config/vinner-editor/session.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Session {
    /// Root of the most recently active workspace window.
    #[serde(default)]
    pub last_root: Option<PathBuf>,
    /// Recently opened workspace roots, ordered most-recent first.
    #[serde(default)]
    pub recent_roots: Vec<PathBuf>,
    /// Workspace windows open when the session was saved, in window order.
    #[serde(default)]
    pub windows: Vec<WindowSession>,
    // Single-window session files written before `windows` existed; read for migration only.
    #[serde(default, rename = "open_tabs", skip_serializing)]
    legacy_open_tabs: Vec<TabSession>,
    #[serde(default, rename = "active_tab", skip_serializing)]
    legacy_active_tab: Option<PathBuf>,
    #[serde(default, rename = "dock_layout", skip_serializing)]
    legacy_dock_layout: Option<serde_json::Value>,
}

impl Session {
    /// Windows to reopen: [`Session::windows`], or for a session file from before
    /// multi-window support, the single window it described.
    pub fn restorable_windows(&self) -> Vec<WindowSession> {
        if !self.windows.is_empty() {
            return self.windows.clone();
        }
        self.last_root
            .clone()
            .map(|root| WindowSession {
                root,
                open_tabs: self.legacy_open_tabs.clone(),
                active_tab: self.legacy_active_tab.clone(),
                dock_layout: self.legacy_dock_layout.clone(),
                bounds: None,
            })
            .into_iter()
            .collect()
    }

    /// The saved state of the window showing `root`, if any.
    pub fn window_for_root(&self, root: &Path) -> Option<WindowSession> {
        self.restorable_windows().into_iter().find(|w| w.root == root)
    }

    /// Loads the session from the default config directory (`~/.config/vinner-editor/session.json`).
    ///
    /// Returns [`Session::default`] if the session file does not exist yet.
    pub fn load() -> Result<Self, SessionError> {
        let dir = default_config_dir().ok_or(SessionError::NoHomeDir)?;
        Self::load_from_dir(&dir)
    }

    /// Loads the session from `<config_dir>/session.json` (injectable for tests).
    ///
    /// Returns [`Session::default`] if the file does not exist.
    pub fn load_from_dir(config_dir: &Path) -> Result<Self, SessionError> {
        let path = session_path(config_dir);
        let raw = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => return Err(SessionError::Io { path, source }),
        };

        serde_json::from_str(&raw).map_err(|source| SessionError::Json { path, source })
    }

    /// Loads from `<config_dir>/session.json`, logging a warning and returning
    /// [`Session::default`] if the file is unreadable or corrupt.
    pub fn load_or_default_from_dir(config_dir: &Path) -> Self {
        match Self::load_from_dir(config_dir) {
            Ok(session) => session,
            Err(err) => {
                tracing::warn!(error = %err, "failed to load session; starting fresh");
                Self::default()
            }
        }
    }

    /// Atomically saves the session to the default config directory.
    pub fn save(&self) -> Result<(), SessionError> {
        let dir = default_config_dir().ok_or(SessionError::NoHomeDir)?;
        self.save_to_dir(&dir)
    }

    /// Atomically saves the session to `<config_dir>/session.json` (injectable for tests).
    pub fn save_to_dir(&self, config_dir: &Path) -> Result<(), SessionError> {
        let path = session_path(config_dir);
        fs::create_dir_all(config_dir).map_err(|source| SessionError::Io {
            path: config_dir.to_path_buf(),
            source,
        })?;

        let bytes =
            serde_json::to_vec_pretty(self).map_err(|source| SessionError::Json {
                path: path.clone(),
                source,
            })?;

        write_atomic(&path, &bytes, false).map_err(|source| SessionError::Io { path, source })?;
        Ok(())
    }

    /// Records `root` as [`Session::last_root`] and moves it to the front of
    /// [`Session::recent_roots`], deduplicating and capping at `max_recent`.
    pub fn record_opened_root(&mut self, root: PathBuf, max_recent: usize) {
        self.last_root = Some(root.clone());
        self.recent_roots.retain(|p| p != &root);
        self.recent_roots.insert(0, root);
        self.recent_roots.truncate(max_recent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn missing_session_returns_default() {
        let dir = tempdir().unwrap();
        let session = Session::load_from_dir(dir.path()).unwrap();
        assert_eq!(session, Session::default());
    }

    #[test]
    fn atomic_save_and_round_trip_with_opaque_dock_layout() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("cfg");

        let mut session = Session::default();
        session.record_opened_root(PathBuf::from("/repo/one"), 5);
        session.record_opened_root(PathBuf::from("/repo/two"), 5);
        session.record_opened_root(PathBuf::from("/repo/one"), 5);
        session.windows = vec![
            WindowSession {
                root: PathBuf::from("/repo/one"),
                open_tabs: vec![
                    TabSession {
                        path: PathBuf::from("/repo/one/src/main.rs"),
                        cursor_line: 42,
                        cursor_col: 7,
                        scroll_y: 312.5,
                        scroll_x: 0.0,
                    },
                    TabSession {
                        path: PathBuf::from("/repo/one/Cargo.toml"),
                        cursor_line: 3,
                        cursor_col: 0,
                        scroll_y: 0.0,
                        scroll_x: 12.0,
                    },
                ],
                active_tab: Some(PathBuf::from("/repo/one/src/main.rs")),
                dock_layout: Some(json!({
                    "version": 1,
                    "left_dock": { "open": true, "width": 260 },
                    "center": { "tabs": ["a", "b"] }
                })),
                bounds: Some([100.0, 80.0, 1280.0, 800.0]),
            },
            WindowSession {
                root: PathBuf::from("/repo/two"),
                ..Default::default()
            },
        ];

        session.save_to_dir(&config_dir).unwrap();

        let loaded = Session::load_from_dir(&config_dir).unwrap();
        assert_eq!(loaded, session);
        assert_eq!(
            loaded.recent_roots,
            vec![PathBuf::from("/repo/one"), PathBuf::from("/repo/two")]
        );

        // No leftover temp files in config_dir.
        let names: Vec<_> = fs::read_dir(&config_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![SESSION_FILE_NAME]);
    }

    #[test]
    fn single_window_session_migrates_to_one_window() {
        let dir = tempdir().unwrap();
        let legacy = json!({
            "last_root": "/repo/one",
            "recent_roots": ["/repo/one", "/repo/two"],
            "open_tabs": [{ "path": "/repo/one/a.rs", "cursor_line": 4 }],
            "active_tab": "/repo/one/a.rs",
            "dock_layout": { "version": 2 }
        });
        fs::write(session_path(dir.path()), legacy.to_string()).unwrap();

        let session = Session::load_from_dir(dir.path()).unwrap();
        let windows = session.restorable_windows();
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].root, PathBuf::from("/repo/one"));
        assert_eq!(windows[0].open_tabs[0].cursor_line, 4);
        assert_eq!(windows[0].active_tab, Some(PathBuf::from("/repo/one/a.rs")));
        assert_eq!(windows[0].dock_layout, Some(json!({ "version": 2 })));
        assert!(session.window_for_root(Path::new("/repo/two")).is_none());

        // Saving writes the new format only.
        let mut upgraded = session.clone();
        upgraded.windows = windows;
        upgraded.save_to_dir(dir.path()).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(session_path(dir.path())).unwrap()).unwrap();
        assert!(raw.get("open_tabs").is_none());
        assert_eq!(raw["windows"][0]["root"], json!("/repo/one"));
    }

    #[test]
    fn corrupt_session_reports_error_and_or_default_recovers() {
        let dir = tempdir().unwrap();
        fs::write(session_path(dir.path()), "{ not valid json").unwrap();

        assert!(matches!(
            Session::load_from_dir(dir.path()),
            Err(SessionError::Json { .. })
        ));
        assert_eq!(Session::load_or_default_from_dir(dir.path()), Session::default());
    }
}
