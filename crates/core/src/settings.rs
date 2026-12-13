//! User settings stored in `~/.config/vinner-editor/settings.toml`.
//!
//! Uses tolerant per-field parsing: unknown keys are ignored, invalid values fall back
//! to defaults with warnings, and a commented default file is written on first run.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::atomic_write::write_atomic;

/// Relative path under the user's home directory (`~/.config/vinner-editor`).
pub const CONFIG_DIR_RELATIVE: &str = ".config/vinner-editor";

/// Settings file name inside the config directory.
pub const SETTINGS_FILE_NAME: &str = "settings.toml";

/// User themes subdirectory name inside the config directory.
pub const THEMES_DIR_NAME: &str = "themes";

/// Default large-file threshold in megabytes (20 MiB).
pub const DEFAULT_LARGE_FILE_THRESHOLD_MB: u64 = 20;

/// Returns `~/.config/vinner-editor` using `dirs::home_dir()`.
///
/// Explicitly avoids macOS `~/Library/Application Support` so config paths are
/// predictable and easy to edit across platforms.
pub fn default_config_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(CONFIG_DIR_RELATIVE))
}

/// Returns `<config_dir>/settings.toml`.
pub fn settings_path(config_dir: &Path) -> PathBuf {
    config_dir.join(SETTINGS_FILE_NAME)
}

/// Returns `<config_dir>/themes`.
pub fn themes_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(THEMES_DIR_NAME)
}

/// Editor configuration loaded from `settings.toml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Active theme name (built-in gpui-kit theme or user theme in `themes/*.json`).
    pub theme: String,
    /// UI font family name.
    pub ui_font_family: String,
    /// UI font size in points.
    pub ui_font_size: f32,
    /// Monospace editor font family name.
    pub mono_font_family: String,
    /// Monospace editor font size in points.
    pub mono_font_size: f32,
    /// Spaces per tab stop (`1..=32`).
    pub tab_size: usize,
    /// Insert literal tab characters instead of spaces.
    pub hard_tabs: bool,
    /// Show dotfiles in the file tree and Quick Open (`.git` is always hidden).
    pub show_hidden_files: bool,
    /// Show gitignored files in the file tree.
    pub show_ignored_files: bool,
    /// Additional gitignore-style glob patterns to hide from tree/watcher/Quick Open.
    pub extra_ignore_globs: Vec<String>,
    /// Threshold in MiB above which files open in the read-only large-file viewer.
    pub large_file_threshold_mb: u64,
    /// Save edited files automatically (after typing pauses, on tab switch, when the window
    /// loses focus, and before quitting).
    pub auto_save: bool,
    /// Idle time after the last edit before an automatic save, in milliseconds.
    pub auto_save_delay_ms: u64,
}

/// Allowed range for [`Settings::auto_save_delay_ms`].
pub const AUTO_SAVE_DELAY_RANGE_MS: std::ops::RangeInclusive<u64> = 100..=600_000;

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: "Default Dark".to_string(),
            ui_font_family: ".SystemUIFont".to_string(),
            ui_font_size: 16.0,
            mono_font_family: "Menlo".to_string(),
            mono_font_size: 15.0,
            tab_size: 4,
            hard_tabs: false,
            show_hidden_files: true,
            show_ignored_files: false,
            extra_ignore_globs: Vec::new(),
            large_file_threshold_mb: DEFAULT_LARGE_FILE_THRESHOLD_MB,
            auto_save: true,
            auto_save_delay_ms: 1000,
        }
    }
}

impl Settings {
    /// Returns [`Settings::large_file_threshold_mb`] converted to bytes (`MiB * 1024 * 1024`).
    pub fn large_file_threshold_bytes(&self) -> u64 {
        self.large_file_threshold_mb.saturating_mul(1024 * 1024)
    }

    /// Loads settings from the default config directory (`~/.config/vinner-editor`).
    ///
    /// Writes the commented default `settings.toml` on first run. If `home_dir()` is
    /// unavailable, returns defaults with a warning.
    pub fn load() -> LoadSettingsResult {
        match default_config_dir() {
            Some(dir) => Self::load_from_dir(&dir),
            None => LoadSettingsResult {
                settings: Settings::default(),
                warnings: vec![
                    "could not determine home directory; using default settings".to_string(),
                ],
                created_default_file: false,
            },
        }
    }

    /// Loads settings from `<config_dir>/settings.toml` (injectable for tests).
    ///
    /// - If the file does not exist, creates `<config_dir>` and writes a commented
    ///   default `settings.toml`, returning `Settings::default()`.
    /// - If the file exists, parses tolerantly: unknown keys are ignored, and invalid
    ///   field values fall back to defaults with warnings recorded in
    ///   [`LoadSettingsResult::warnings`].
    pub fn load_from_dir(config_dir: &Path) -> LoadSettingsResult {
        let path = settings_path(config_dir);
        if !path.exists() {
            let mut warnings = Vec::new();
            let created = match write_default_file(config_dir, &path) {
                Ok(()) => true,
                Err(err) => {
                    let msg = format!(
                        "failed to write default settings file {}: {err}",
                        path.display()
                    );
                    tracing::warn!("{msg}");
                    warnings.push(msg);
                    false
                }
            };
            return LoadSettingsResult {
                settings: Settings::default(),
                warnings,
                created_default_file: created,
            };
        }

        let raw = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) => {
                let msg = format!(
                    "failed to read settings file {}: {err}; using defaults",
                    path.display()
                );
                tracing::warn!("{msg}");
                return LoadSettingsResult {
                    settings: Settings::default(),
                    warnings: vec![msg],
                    created_default_file: false,
                };
            }
        };

        let (settings, warnings) = parse_tolerant(&raw);
        for w in &warnings {
            tracing::warn!(path = %path.display(), "{w}");
        }

        LoadSettingsResult {
            settings,
            warnings,
            created_default_file: false,
        }
    }

    /// Returns the commented default `settings.toml` template written on first run.
    pub fn default_toml_template() -> &'static str {
        DEFAULT_SETTINGS_TOML
    }
}

/// Outcome of loading [`Settings`].
#[derive(Debug, Clone, PartialEq)]
pub struct LoadSettingsResult {
    /// Resolved settings (always valid; bad fields fall back to defaults).
    pub settings: Settings,
    /// Non-fatal warnings collected while reading or parsing `settings.toml`.
    pub warnings: Vec<String>,
    /// `true` if `settings.toml` was missing and the commented default file was created.
    pub created_default_file: bool,
}

/// Parses TOML settings tolerantly: unknown keys are ignored, and invalid types or
/// out-of-range values fall back to [`Settings::default`] with warnings.
pub fn parse_tolerant(raw: &str) -> (Settings, Vec<String>) {
    let mut settings = Settings::default();
    let mut warnings = Vec::new();

    let table = match raw.parse::<toml::Table>() {
        Ok(t) => t,
        Err(err) => {
            warnings.push(format!(
                "invalid TOML syntax in settings.toml ({err}); using defaults"
            ));
            return (settings, warnings);
        }
    };

    if let Some(val) = table.get("theme") {
        match val.as_str() {
            Some(s) if !s.trim().is_empty() => settings.theme = s.to_string(),
            _ => warnings.push(format!(
                "invalid value for `theme` ({val}); expected non-empty string, using default `{}`",
                settings.theme
            )),
        }
    }

    if let Some(val) = table.get("ui_font_family") {
        match val.as_str() {
            Some(s) if !s.trim().is_empty() => settings.ui_font_family = s.to_string(),
            _ => warnings.push(format!(
                "invalid value for `ui_font_family` ({val}); expected non-empty string, using default `{}`",
                settings.ui_font_family
            )),
        }
    }

    if let Some(val) = table.get("ui_font_size") {
        match value_as_f32(val) {
            Some(sz) if sz.is_finite() && (6.0..=72.0).contains(&sz) => {
                settings.ui_font_size = sz;
            }
            _ => warnings.push(format!(
                "invalid value for `ui_font_size` ({val}); expected number in 6..=72, using default {}",
                settings.ui_font_size
            )),
        }
    }

    if let Some(val) = table.get("mono_font_family") {
        match val.as_str() {
            Some(s) if !s.trim().is_empty() => settings.mono_font_family = s.to_string(),
            _ => warnings.push(format!(
                "invalid value for `mono_font_family` ({val}); expected non-empty string, using default `{}`",
                settings.mono_font_family
            )),
        }
    }

    if let Some(val) = table.get("mono_font_size") {
        match value_as_f32(val) {
            Some(sz) if sz.is_finite() && (6.0..=72.0).contains(&sz) => {
                settings.mono_font_size = sz;
            }
            _ => warnings.push(format!(
                "invalid value for `mono_font_size` ({val}); expected number in 6..=72, using default {}",
                settings.mono_font_size
            )),
        }
    }

    if let Some(val) = table.get("tab_size") {
        match val.as_integer() {
            Some(n) if (1..=32).contains(&n) => settings.tab_size = n as usize,
            _ => warnings.push(format!(
                "invalid value for `tab_size` ({val}); expected integer in 1..=32, using default {}",
                settings.tab_size
            )),
        }
    }

    if let Some(val) = table.get("hard_tabs") {
        match val.as_bool() {
            Some(b) => settings.hard_tabs = b,
            None => warnings.push(format!(
                "invalid value for `hard_tabs` ({val}); expected boolean, using default {}",
                settings.hard_tabs
            )),
        }
    }

    if let Some(val) = table.get("show_hidden_files") {
        match val.as_bool() {
            Some(b) => settings.show_hidden_files = b,
            None => warnings.push(format!(
                "invalid value for `show_hidden_files` ({val}); expected boolean, using default {}",
                settings.show_hidden_files
            )),
        }
    }

    if let Some(val) = table.get("show_ignored_files") {
        match val.as_bool() {
            Some(b) => settings.show_ignored_files = b,
            None => warnings.push(format!(
                "invalid value for `show_ignored_files` ({val}); expected boolean, using default {}",
                settings.show_ignored_files
            )),
        }
    }

    if let Some(val) = table.get("extra_ignore_globs") {
        match val.as_array() {
            Some(arr) => {
                let mut globs = Vec::with_capacity(arr.len());
                let mut had_bad_item = false;
                for item in arr {
                    if let Some(s) = item.as_str() {
                        globs.push(s.to_string());
                    } else {
                        had_bad_item = true;
                    }
                }
                if had_bad_item {
                    warnings.push(
                        "non-string entry in `extra_ignore_globs` was ignored".to_string(),
                    );
                }
                settings.extra_ignore_globs = globs;
            }
            None => warnings.push(format!(
                "invalid value for `extra_ignore_globs` ({val}); expected array of strings, using default []"
            )),
        }
    }

    if let Some(val) = table.get("large_file_threshold_mb") {
        match val.as_integer() {
            Some(n) if n >= 1 => settings.large_file_threshold_mb = n as u64,
            _ => warnings.push(format!(
                "invalid value for `large_file_threshold_mb` ({val}); expected positive integer, using default {}",
                settings.large_file_threshold_mb
            )),
        }
    }

    if let Some(val) = table.get("auto_save") {
        match val.as_bool() {
            Some(b) => settings.auto_save = b,
            None => warnings.push(format!(
                "invalid value for `auto_save` ({val}); expected boolean, using default {}",
                settings.auto_save
            )),
        }
    }

    if let Some(val) = table.get("auto_save_delay_ms") {
        match val.as_integer().and_then(|n| u64::try_from(n).ok()) {
            Some(ms) if AUTO_SAVE_DELAY_RANGE_MS.contains(&ms) => settings.auto_save_delay_ms = ms,
            _ => warnings.push(format!(
                "invalid value for `auto_save_delay_ms` ({val}); expected integer in {}..={}, using default {}",
                AUTO_SAVE_DELAY_RANGE_MS.start(),
                AUTO_SAVE_DELAY_RANGE_MS.end(),
                settings.auto_save_delay_ms
            )),
        }
    }

    (settings, warnings)
}

fn value_as_f32(val: &toml::Value) -> Option<f32> {
    if let Some(f) = val.as_float() {
        Some(f as f32)
    } else {
        val.as_integer().map(|i| i as f32)
    }
}

fn write_default_file(config_dir: &Path, path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(config_dir)?;
    write_atomic(path, DEFAULT_SETTINGS_TOML.as_bytes(), false)?;
    Ok(())
}

const DEFAULT_SETTINGS_TOML: &str = r#"# vinner-editor configuration
# Custom JSON themes can be placed in ~/.config/vinner-editor/themes/*.json

# Theme name (built-in gpui-kit theme or user theme name)
theme = "Default Dark"

# Interface scale base (points). 16 is gpui-kit's design size: body text renders at 14,
# secondary labels at 12, toolbar icons at 14-16. Raise or lower it to scale the whole UI.
ui_font_family = ".SystemUIFont"
ui_font_size = 16.0

# Editor monospace font family and size (points)
mono_font_family = "Menlo"
mono_font_size = 15.0

# Indentation
tab_size = 4
hard_tabs = false

# File explorer & Quick Open visibility (`.git` is always hidden)
show_hidden_files = true
show_ignored_files = false

# Extra gitignore-style glob patterns to hide (e.g. ["*.log", "dist/"])
extra_ignore_globs = []

# Files larger than this size (in MiB) open in the read-only large-file viewer, which
# reads only the visible part, so files of any size open instantly
large_file_threshold_mb = 20

# Auto save: after typing pauses for `auto_save_delay_ms`, when switching tabs, when the
# window loses focus, and before quitting. settings.toml itself is only applied on ⌘S.
auto_save = true
auto_save_delay_ms = 1000
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn first_run_creates_commented_default_file_that_round_trips_cleanly() {
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join(".config").join("vinner-editor");

        let res1 = Settings::load_from_dir(&config_dir);
        assert!(res1.created_default_file);
        assert!(res1.warnings.is_empty());
        assert_eq!(res1.settings, Settings::default());

        let file_path = settings_path(&config_dir);
        assert!(file_path.exists());
        let contents = fs::read_to_string(&file_path).unwrap();
        assert!(contents.contains("# vinner-editor configuration"));

        // Second load reads the created file without warnings or recreating it.
        let res2 = Settings::load_from_dir(&config_dir);
        assert!(!res2.created_default_file);
        assert!(res2.warnings.is_empty());
        assert_eq!(res2.settings, Settings::default());
    }

    #[test]
    fn parses_auto_save_settings_and_rejects_out_of_range_delay() {
        let (settings, warnings) = parse_tolerant("auto_save = false\nauto_save_delay_ms = 2500\n");
        assert!(warnings.is_empty());
        assert!(!settings.auto_save);
        assert_eq!(settings.auto_save_delay_ms, 2500);

        let (settings, warnings) = parse_tolerant("auto_save = \"yes\"\nauto_save_delay_ms = 5\n");
        assert_eq!(warnings.len(), 2);
        assert!(settings.auto_save);
        assert_eq!(settings.auto_save_delay_ms, Settings::default().auto_save_delay_ms);
    }

    #[test]
    fn tolerant_parsing_ignores_unknown_keys_and_defaults_bad_values() {
        let dir = tempdir().unwrap();
        let path = settings_path(dir.path());
        fs::write(
            &path,
            r#"
theme = "Gruvbox Dark"
ui_font_size = 14
mono_font_family = "JetBrains Mono"
mono_font_size = -10.0
tab_size = "four"
hard_tabs = true
show_hidden_files = "yes"
show_ignored_files = true
extra_ignore_globs = ["*.log", 123, "dist/"]
large_file_threshold_mb = 0
future_unknown_key = "ignored"
[unknown_section]
foo = "bar"
"#,
        )
        .unwrap();

        let res = Settings::load_from_dir(dir.path());
        assert!(!res.created_default_file);
        // Valid values preserved:
        assert_eq!(res.settings.theme, "Gruvbox Dark");
        assert_eq!(res.settings.ui_font_size, 14.0);
        assert_eq!(res.settings.mono_font_family, "JetBrains Mono");
        assert!(res.settings.hard_tabs);
        assert!(res.settings.show_ignored_files);
        assert_eq!(res.settings.extra_ignore_globs, vec!["*.log", "dist/"]);

        // Invalid values fell back to defaults:
        let def = Settings::default();
        assert_eq!(res.settings.mono_font_size, def.mono_font_size);
        assert_eq!(res.settings.tab_size, def.tab_size);
        assert_eq!(res.settings.show_hidden_files, def.show_hidden_files);
        assert_eq!(
            res.settings.large_file_threshold_mb,
            def.large_file_threshold_mb
        );

        // 5 warnings: mono_font_size, tab_size, show_hidden_files, bad glob item, large_file_threshold_mb.
        assert_eq!(res.warnings.len(), 5, "warnings: {:?}", res.warnings);
    }

    #[test]
    fn broken_toml_syntax_falls_back_to_defaults_with_warning() {
        let (settings, warnings) = parse_tolerant("theme = [unterminated");
        assert_eq!(settings, Settings::default());
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn default_config_dir_uses_dot_config_not_application_support() {
        if let Some(dir) = default_config_dir() {
            assert!(dir.ends_with(Path::new(".config").join("vinner-editor")));
            assert!(!dir.to_string_lossy().contains("Application Support"));
        }
    }
}
