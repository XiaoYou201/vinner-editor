use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::Result;
use gpui_kit::component::{
    Theme, ThemeConfig, ThemeRegistry, input::CursorBlink, scroll::ScrollbarMode,
};
use gpui_kit::*;
use vinner_core::{Settings, default_config_dir, settings_path, themes_dir};

/// Marker theme name used to detect whether the extra built-in themes have been
/// injected into [`ThemeRegistry`] (since `ThemeRegistry::reload` clears its map).
const BUILTIN_SENTINEL_THEME: &str = "Tokyo Night";

/// Global snapshot of active settings used by theme-registry hot-reload observers
/// so user font overrides and desired theme name survive theme reloads.
#[derive(Clone)]
struct ActiveThemeSettings {
    settings: Settings,
}

impl Global for ActiveThemeSettings {}

/// Initializes the theme system:
/// 1. Injects curated built-in themes into [`ThemeRegistry`].
/// 2. Applies `settings.theme` and user UI/mono font settings synchronously so the
///    very first frame renders with the right palette and typography.
/// 3. Watches `~/.config/vinner-editor/themes/*.json` via [`ThemeRegistry::watch_dir`]
///    for hot-reloading custom JSON themes while preserving built-ins and font overrides.
pub fn init_themes(settings: &Settings, cx: &mut App) {
    cx.set_global(ActiveThemeSettings {
        settings: settings.clone(),
    });

    ensure_builtin_themes(cx);
    apply_settings_theme(settings, cx);

    // Keep built-in themes present and user font overrides intact whenever
    // `ThemeRegistry` hot-reloads `~/.config/vinner-editor/themes/*.json`.
    cx.observe_global::<ThemeRegistry>(|cx| {
        if !has_builtin_themes(cx) {
            ensure_builtin_themes(cx);
            return;
        }
        if let Some(active) = cx.try_global::<ActiveThemeSettings>().cloned() {
            sync_theme_if_changed(&active.settings, cx);
        }
    })
    .detach();

    if let Some(config_dir) = default_config_dir() {
        let dir = themes_dir(&config_dir);
        if let Err(err) = ThemeRegistry::watch_dir(dir.clone(), cx, |cx| {
            ensure_builtin_themes(cx);
            if let Some(active) = cx.try_global::<ActiveThemeSettings>().cloned() {
                sync_theme_if_changed(&active.settings, cx);
            }
        }) {
            tracing::warn!(
                path = %dir.display(),
                error = %err,
                "failed to watch custom themes directory"
            );
        }
    }
}

/// Applies updated [`Settings`] (theme name + UI/mono fonts & sizes) live to the app.
pub fn apply_settings_theme(settings: &Settings, cx: &mut App) {
    cx.set_global(ActiveThemeSettings {
        settings: settings.clone(),
    });
    ensure_builtin_themes(cx);

    let config = resolve_theme_config(&settings.theme, cx);
    apply_config_with_fonts(config, settings, cx);
}

/// Temporarily previews a theme (e.g. while arrowing through the Theme Picker)
/// without mutating persisted settings.
pub fn preview_theme(theme_name: &str, settings: &Settings, cx: &mut App) {
    if let Some(config) = ThemeRegistry::global(cx)
        .themes()
        .get(theme_name)
        .cloned()
    {
        apply_config_with_fonts(Some(config), settings, cx);
    }
}

/// Lists all available themes sorted cleanly (built-ins + custom user themes).
pub fn sorted_themes(cx: &App) -> Vec<Rc<ThemeConfig>> {
    ThemeRegistry::global(cx)
        .sorted_themes()
        .into_iter()
        .cloned()
        .collect()
}

/// Persists `theme = "<theme_name>"` into `~/.config/vinner-editor/settings.toml`
/// while preserving existing comments and other keys. Intended to be called from
/// `cx.background_spawn`.
pub fn persist_theme_to_settings_file(theme_name: &str) -> Result<PathBuf> {
    persist_settings_values(&[("theme", toml::Value::String(theme_name.to_string()))])
}

/// Persists top-level `key = value` assignments into `~/.config/vinner-editor/settings.toml`
/// while preserving comments and other keys. Intended to be called from `cx.background_spawn`.
pub fn persist_settings_values(values: &[(&str, toml::Value)]) -> Result<PathBuf> {
    let config_dir = default_config_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine home directory for settings"))?;
    fs::create_dir_all(&config_dir)?;
    let path = settings_path(&config_dir);

    let mut content = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Settings::default_toml_template().to_string()
        }
        Err(err) => return Err(err.into()),
    };
    for (key, value) in values {
        content = update_toml_key_line(&content, key, value);
    }
    write_atomic_simple(&path, content.as_bytes())?;
    Ok(path)
}

#[cfg(test)]
fn update_toml_theme_line(content: &str, theme_name: &str) -> String {
    update_toml_key_line(content, "theme", &toml::Value::String(theme_name.to_string()))
}

/// Replaces the top-level `key = ...` assignment while preserving comments,
/// formatting, and other keys, or appends one if absent.
fn update_toml_key_line(content: &str, key: &str, value: &toml::Value) -> String {
    let replacement = format!("{key} = {value}");
    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut in_table_header = false;
    let mut replaced = false;
    let mut out_lines: Vec<String> = Vec::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with('[') && !trimmed.starts_with("[[") {
            if !replaced {
                out_lines.push(replacement.clone());
                replaced = true;
            }
            in_table_header = true;
            out_lines.push(raw_line.to_string());
            continue;
        }
        if !in_table_header && !replaced && is_key_assignment(trimmed, key) {
            out_lines.push(replacement.clone());
            replaced = true;
            continue;
        }
        out_lines.push(raw_line.to_string());
    }

    if !replaced {
        if !out_lines.is_empty() && !out_lines.last().is_some_and(|l| l.is_empty()) {
            out_lines.push(String::new());
        }
        out_lines.push(replacement);
    }

    let mut result = out_lines.join(line_ending);
    result.push_str(line_ending);
    result
}

fn is_key_assignment(trimmed: &str, key: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    rest.trim_start().starts_with('=')
}

fn write_atomic_simple(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("settings path has no parent directory"))?;
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".vinner-tmp-settings-{pid}-{nanos}"));

    let mut file = fs::File::create(&tmp_path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp_path, path)?;
    Ok(())
}

fn has_builtin_themes(cx: &App) -> bool {
    ThemeRegistry::global(cx)
        .themes()
        .contains_key(BUILTIN_SENTINEL_THEME)
}

fn ensure_builtin_themes(cx: &mut App) {
    if has_builtin_themes(cx) {
        return;
    }
    let registry = ThemeRegistry::global_mut(cx);
    if let Err(err) = registry.load_themes_from_str(BUILTIN_THEMES_JSON) {
        tracing::error!(error = %err, "failed to load built-in theme definitions");
    }
}

fn resolve_theme_config(theme_name: &str, cx: &App) -> Option<Rc<ThemeConfig>> {
    let registry = ThemeRegistry::global(cx);
    if let Some(exact) = registry.themes().get(theme_name) {
        return Some(exact.clone());
    }
    // Case-insensitive fallback match.
    let lower = theme_name.to_ascii_lowercase();
    if let Some(found) = registry
        .themes()
        .values()
        .find(|t| t.name.to_ascii_lowercase() == lower)
    {
        return Some(found.clone());
    }
    Some(registry.default_dark_theme().clone())
}

fn sync_theme_if_changed(settings: &Settings, cx: &mut App) {
    let Some(target) = resolve_theme_config(&settings.theme, cx) else {
        return;
    };
    let current = Theme::global(cx);
    let current_cfg = if current.is_dark() {
        &current.dark_theme
    } else {
        &current.light_theme
    };
    let config_same = current.mode == target.mode && Rc::ptr_eq(current_cfg, &target);
    let fonts_same = current.font_family.as_ref() == settings.ui_font_family
        && current.font_size == px(settings.ui_font_size)
        && current.mono_font_family.as_ref() == settings.mono_font_family
        && current.mono_font_size == px(settings.mono_font_size);

    if !config_same || !fonts_same {
        apply_config_with_fonts(Some(target), settings, cx);
    }
}

fn apply_config_with_fonts(config: Option<Rc<ThemeConfig>>, settings: &Settings, cx: &mut App) {
    Theme::update(cx, |theme| {
        if let Some(cfg) = &config {
            theme.apply_config(cfg);
        }
        theme.font_family = settings.ui_font_family.clone().into();
        theme.font_size = px(settings.ui_font_size);
        theme.mono_font_family = settings.mono_font_family.clone().into();
        theme.mono_font_size = px(settings.mono_font_size);
        // Stop caret blinking after 2s of inactivity so idle CPU drops to 0%
        // and Metal releases transient graphics buffers back to reclaimable.
        theme.cursor_blink = CursorBlink::default().with_idle_timeout(Duration::from_secs(2));
        // Always-visible scrollbars avoid 120fps enter/exit fade animations on
        // programmatic scrolls (e.g. revealing a file in a large tree), preventing
        // CAMetalLayer from allocating extra 16 MiB display drawable IOSurfaces.
        theme.scrollbar_mode = ScrollbarMode::Always;
    });
}

/// Curated built-in themes embedded alongside gpui-kit's Default Light / Default Dark.
/// User themes in `~/.config/vinner-editor/themes/*.json` take precedence on name collisions.
const BUILTIN_THEMES_JSON: &str = r##"{
  "name": "vinner-editor built-ins",
  "themes": [
    {
      "name": "Tokyo Night",
      "mode": "dark",
      "colors": {
        "background": "#1a1b26",
        "foreground": "#c0caf5",
        "border": "#292e42",
        "input.border": "#3b4261",
        "muted.background": "#24283b",
        "muted.foreground": "#565f89",
        "accent.background": "#292e42",
        "accent.foreground": "#c0caf5",
        "popover.background": "#1f2335",
        "popover.foreground": "#c0caf5",
        "primary.background": "#7aa2f7",
        "primary.foreground": "#15161e",
        "secondary.background": "#292e42",
        "secondary.foreground": "#c0caf5",
        "sidebar.background": "#16161e",
        "sidebar.foreground": "#a9b1d6",
        "sidebar.border": "#292e42",
        "tab_bar.background": "#16161e",
        "tab.active.background": "#1a1b26",
        "tab.active.foreground": "#c0caf5",
        "tab.foreground": "#787c99",
        "title_bar.background": "#16161e",
        "title_bar.border": "#292e42",
        "status_bar.background": "#16161e",
        "status_bar.border": "#292e42",
        "list.background": "#16161e",
        "list.active.background": "#7aa2f733",
        "list.active.border": "#7aa2f7",
        "list.hover.background": "#24283b",
        "list.highlight.foreground": "#7aa2f7",
        "selection.background": "#33467c",
        "caret": "#c0caf5",
        "ring": "#7aa2f7",
        "danger.background": "#f7768e",
        "danger.foreground": "#15161e",
        "warning.background": "#e0af68",
        "warning.foreground": "#15161e",
        "success.background": "#9ece6a",
        "success.foreground": "#15161e",
        "info.background": "#7dcfff",
        "info.foreground": "#15161e"
      },
      "highlight": {
        "editor.foreground": "#c0caf5",
        "editor.background": "#1a1b26",
        "editor.active_line.background": "#24283b",
        "editor.line_number": "#3b4261",
        "editor.active_line_number": "#737aa2",
        "created": "#9ece6a",
        "modified": "#e0af68",
        "deleted": "#f7768e",
        "conflict": "#ff9e64",
        "syntax": {
          "attribute": { "color": "#7dcfff" },
          "boolean": { "color": "#ff9e64" },
          "comment": { "color": "#565f89", "font_style": "italic" },
          "comment.doc": { "color": "#6c76a8", "font_style": "italic" },
          "constant": { "color": "#ff9e64" },
          "constructor": { "color": "#2ac3de" },
          "function": { "color": "#7aa2f7" },
          "keyword": { "color": "#bb9af7" },
          "number": { "color": "#ff9e64" },
          "property": { "color": "#73daca" },
          "string": { "color": "#9ece6a" },
          "string.escape": { "color": "#89ddff" },
          "tag": { "color": "#f7768e" },
          "title": { "color": "#7aa2f7", "font_weight": 600 },
          "type": { "color": "#2ac3de" },
          "variable": { "color": "#c0caf5" },
          "variable.special": { "color": "#f7768e" }
        }
      }
    },
    {
      "name": "Tokyo Night Light",
      "mode": "light",
      "colors": {
        "background": "#e1e2e7",
        "foreground": "#3760bf",
        "border": "#c4c8da",
        "input.border": "#b4b8cc",
        "muted.background": "#d5d6db",
        "muted.foreground": "#6172b0",
        "accent.background": "#d0d5e3",
        "accent.foreground": "#343b58",
        "popover.background": "#e9e9ed",
        "popover.foreground": "#343b58",
        "primary.background": "#2e7de9",
        "primary.foreground": "#ffffff",
        "secondary.background": "#d0d5e3",
        "secondary.foreground": "#343b58",
        "sidebar.background": "#d5d6db",
        "sidebar.foreground": "#343b58",
        "sidebar.border": "#c4c8da",
        "tab_bar.background": "#d5d6db",
        "tab.active.background": "#e1e2e7",
        "tab.active.foreground": "#343b58",
        "tab.foreground": "#6172b0",
        "title_bar.background": "#d5d6db",
        "title_bar.border": "#c4c8da",
        "status_bar.background": "#d5d6db",
        "status_bar.border": "#c4c8da",
        "list.background": "#d5d6db",
        "list.active.background": "#2e7de926",
        "list.active.border": "#2e7de9",
        "list.hover.background": "#c8ccd8",
        "list.highlight.foreground": "#2e7de9",
        "selection.background": "#b6bfe2",
        "caret": "#343b58",
        "ring": "#2e7de9",
        "danger.background": "#f52a65",
        "danger.foreground": "#ffffff",
        "warning.background": "#8c6c3e",
        "warning.foreground": "#ffffff",
        "success.background": "#587539",
        "success.foreground": "#ffffff"
      },
      "highlight": {
        "editor.foreground": "#343b58",
        "editor.background": "#e1e2e7",
        "editor.active_line.background": "#d5d6db",
        "editor.line_number": "#9699a3",
        "editor.active_line_number": "#343b58",
        "created": "#587539",
        "modified": "#8c6c3e",
        "deleted": "#f52a65",
        "syntax": {
          "attribute": { "color": "#007197" },
          "boolean": { "color": "#b15c00" },
          "comment": { "color": "#848cb5", "font_style": "italic" },
          "constant": { "color": "#b15c00" },
          "function": { "color": "#2e7de9" },
          "keyword": { "color": "#9854f1" },
          "number": { "color": "#b15c00" },
          "property": { "color": "#387068" },
          "string": { "color": "#587539" },
          "type": { "color": "#007197" },
          "variable": { "color": "#343b58" }
        }
      }
    },
    {
      "name": "Catppuccin Mocha",
      "mode": "dark",
      "colors": {
        "background": "#1e1e2e",
        "foreground": "#cdd6f4",
        "border": "#313244",
        "input.border": "#45475a",
        "muted.background": "#313244",
        "muted.foreground": "#a6adc8",
        "accent.background": "#313244",
        "accent.foreground": "#cdd6f4",
        "popover.background": "#181825",
        "popover.foreground": "#cdd6f4",
        "primary.background": "#89b4fa",
        "primary.foreground": "#11111b",
        "secondary.background": "#313244",
        "secondary.foreground": "#cdd6f4",
        "sidebar.background": "#181825",
        "sidebar.foreground": "#cdd6f4",
        "sidebar.border": "#313244",
        "tab_bar.background": "#181825",
        "tab.active.background": "#1e1e2e",
        "tab.active.foreground": "#cdd6f4",
        "tab.foreground": "#9399b2",
        "title_bar.background": "#181825",
        "title_bar.border": "#313244",
        "status_bar.background": "#181825",
        "status_bar.border": "#313244",
        "list.background": "#181825",
        "list.active.background": "#89b4fa33",
        "list.active.border": "#89b4fa",
        "list.hover.background": "#313244",
        "list.highlight.foreground": "#89b4fa",
        "selection.background": "#45475a",
        "caret": "#f5e0dc",
        "ring": "#b4befe",
        "danger.background": "#f38ba8",
        "danger.foreground": "#11111b",
        "warning.background": "#f9e2af",
        "warning.foreground": "#11111b",
        "success.background": "#a6e3a1",
        "success.foreground": "#11111b"
      },
      "highlight": {
        "editor.foreground": "#cdd6f4",
        "editor.background": "#1e1e2e",
        "editor.active_line.background": "#262637",
        "editor.line_number": "#6c7086",
        "editor.active_line_number": "#b4befe",
        "created": "#a6e3a1",
        "modified": "#f9e2af",
        "deleted": "#f38ba8",
        "syntax": {
          "attribute": { "color": "#f9e2af" },
          "boolean": { "color": "#fab387" },
          "comment": { "color": "#6c7086", "font_style": "italic" },
          "constant": { "color": "#fab387" },
          "constructor": { "color": "#f9e2af" },
          "function": { "color": "#89b4fa" },
          "keyword": { "color": "#cba6f7" },
          "number": { "color": "#fab387" },
          "property": { "color": "#89dceb" },
          "string": { "color": "#a6e3a1" },
          "type": { "color": "#f9e2af" },
          "variable": { "color": "#cdd6f4" },
          "variable.special": { "color": "#f38ba8" }
        }
      }
    },
    {
      "name": "Catppuccin Latte",
      "mode": "light",
      "colors": {
        "background": "#eff1f5",
        "foreground": "#4c4f69",
        "border": "#ccd0da",
        "input.border": "#bcc0cc",
        "muted.background": "#e6e9ef",
        "muted.foreground": "#6c6f85",
        "accent.background": "#dce0e8",
        "accent.foreground": "#4c4f69",
        "popover.background": "#eff1f5",
        "popover.foreground": "#4c4f69",
        "primary.background": "#1e66f5",
        "primary.foreground": "#eff1f5",
        "secondary.background": "#dce0e8",
        "secondary.foreground": "#4c4f69",
        "sidebar.background": "#e6e9ef",
        "sidebar.foreground": "#4c4f69",
        "sidebar.border": "#ccd0da",
        "tab_bar.background": "#e6e9ef",
        "tab.active.background": "#eff1f5",
        "tab.active.foreground": "#4c4f69",
        "tab.foreground": "#6c6f85",
        "title_bar.background": "#e6e9ef",
        "title_bar.border": "#ccd0da",
        "status_bar.background": "#e6e9ef",
        "status_bar.border": "#ccd0da",
        "list.background": "#e6e9ef",
        "list.active.background": "#1e66f526",
        "list.active.border": "#1e66f5",
        "list.hover.background": "#dce0e8",
        "list.highlight.foreground": "#1e66f5",
        "selection.background": "#bcc0cc",
        "caret": "#dc8a78",
        "ring": "#1e66f5",
        "danger.background": "#d20f39",
        "danger.foreground": "#ffffff",
        "warning.background": "#df8e1d",
        "warning.foreground": "#ffffff",
        "success.background": "#40a02b",
        "success.foreground": "#ffffff"
      },
      "highlight": {
        "editor.foreground": "#4c4f69",
        "editor.background": "#eff1f5",
        "editor.active_line.background": "#e6e9ef",
        "editor.line_number": "#9ca0b0",
        "editor.active_line_number": "#7287fd",
        "created": "#40a02b",
        "modified": "#df8e1d",
        "deleted": "#d20f39",
        "syntax": {
          "attribute": { "color": "#df8e1d" },
          "boolean": { "color": "#fe640b" },
          "comment": { "color": "#8c8fa1", "font_style": "italic" },
          "constant": { "color": "#fe640b" },
          "function": { "color": "#1e66f5" },
          "keyword": { "color": "#8839ef" },
          "number": { "color": "#fe640b" },
          "property": { "color": "#04a5e5" },
          "string": { "color": "#40a02b" },
          "type": { "color": "#df8e1d" },
          "variable": { "color": "#4c4f69" }
        }
      }
    },
    {
      "name": "Gruvbox Dark",
      "mode": "dark",
      "colors": {
        "background": "#282828",
        "foreground": "#ebdbb2",
        "border": "#3c3836",
        "input.border": "#504945",
        "muted.background": "#3c3836",
        "muted.foreground": "#a89984",
        "accent.background": "#3c3836",
        "accent.foreground": "#ebdbb2",
        "popover.background": "#1d2021",
        "popover.foreground": "#ebdbb2",
        "primary.background": "#d79921",
        "primary.foreground": "#1d2021",
        "secondary.background": "#3c3836",
        "secondary.foreground": "#ebdbb2",
        "sidebar.background": "#1d2021",
        "sidebar.foreground": "#ebdbb2",
        "sidebar.border": "#3c3836",
        "tab_bar.background": "#1d2021",
        "tab.active.background": "#282828",
        "tab.active.foreground": "#fbf1c7",
        "tab.foreground": "#a89984",
        "title_bar.background": "#1d2021",
        "title_bar.border": "#3c3836",
        "status_bar.background": "#1d2021",
        "status_bar.border": "#3c3836",
        "list.background": "#1d2021",
        "list.active.background": "#d7992133",
        "list.active.border": "#fabd2f",
        "list.hover.background": "#32302f",
        "list.highlight.foreground": "#fabd2f",
        "selection.background": "#504945",
        "caret": "#ebdbb2",
        "ring": "#fabd2f",
        "danger.background": "#fb4934",
        "danger.foreground": "#1d2021",
        "warning.background": "#fabd2f",
        "warning.foreground": "#1d2021",
        "success.background": "#b8bb26",
        "success.foreground": "#1d2021"
      },
      "highlight": {
        "editor.foreground": "#ebdbb2",
        "editor.background": "#282828",
        "editor.active_line.background": "#32302f",
        "editor.line_number": "#7c6f64",
        "editor.active_line_number": "#fabd2f",
        "created": "#b8bb26",
        "modified": "#fabd2f",
        "deleted": "#fb4934",
        "syntax": {
          "attribute": { "color": "#8ec07c" },
          "boolean": { "color": "#d3869b" },
          "comment": { "color": "#928374", "font_style": "italic" },
          "constant": { "color": "#d3869b" },
          "function": { "color": "#b8bb26" },
          "keyword": { "color": "#fb4934" },
          "number": { "color": "#d3869b" },
          "property": { "color": "#83a598" },
          "string": { "color": "#b8bb26" },
          "type": { "color": "#fabd2f" },
          "variable": { "color": "#ebdbb2" }
        }
      }
    },
    {
      "name": "Gruvbox Light",
      "mode": "light",
      "colors": {
        "background": "#fbf1c7",
        "foreground": "#3c3836",
        "border": "#d5c4a1",
        "input.border": "#bdae93",
        "muted.background": "#ebdbb2",
        "muted.foreground": "#665c54",
        "accent.background": "#ebdbb2",
        "accent.foreground": "#3c3836",
        "popover.background": "#f9f5d7",
        "popover.foreground": "#3c3836",
        "primary.background": "#b57614",
        "primary.foreground": "#fbf1c7",
        "secondary.background": "#ebdbb2",
        "secondary.foreground": "#3c3836",
        "sidebar.background": "#f2e5bc",
        "sidebar.foreground": "#3c3836",
        "sidebar.border": "#d5c4a1",
        "tab_bar.background": "#f2e5bc",
        "tab.active.background": "#fbf1c7",
        "tab.active.foreground": "#282828",
        "tab.foreground": "#665c54",
        "title_bar.background": "#f2e5bc",
        "title_bar.border": "#d5c4a1",
        "status_bar.background": "#f2e5bc",
        "status_bar.border": "#d5c4a1",
        "list.background": "#f2e5bc",
        "list.active.background": "#b5761426",
        "list.active.border": "#b57614",
        "list.hover.background": "#ebdbb2",
        "list.highlight.foreground": "#b57614",
        "selection.background": "#d5c4a1",
        "caret": "#3c3836",
        "ring": "#b57614",
        "danger.background": "#9d0006",
        "danger.foreground": "#fbf1c7",
        "warning.background": "#b57614",
        "warning.foreground": "#fbf1c7",
        "success.background": "#79740e",
        "success.foreground": "#fbf1c7"
      },
      "highlight": {
        "editor.foreground": "#3c3836",
        "editor.background": "#fbf1c7",
        "editor.active_line.background": "#f2e5bc",
        "editor.line_number": "#928374",
        "editor.active_line_number": "#3c3836",
        "created": "#79740e",
        "modified": "#b57614",
        "deleted": "#9d0006",
        "syntax": {
          "attribute": { "color": "#427b58" },
          "boolean": { "color": "#8f3f71" },
          "comment": { "color": "#928374", "font_style": "italic" },
          "constant": { "color": "#8f3f71" },
          "function": { "color": "#79740e" },
          "keyword": { "color": "#9d0006" },
          "number": { "color": "#8f3f71" },
          "property": { "color": "#076678" },
          "string": { "color": "#79740e" },
          "type": { "color": "#b57614" },
          "variable": { "color": "#3c3836" }
        }
      }
    },
    {
      "name": "Nord",
      "mode": "dark",
      "colors": {
        "background": "#2e3440",
        "foreground": "#eceff4",
        "border": "#3b4252",
        "input.border": "#4c566a",
        "muted.background": "#3b4252",
        "muted.foreground": "#8f9bb3",
        "accent.background": "#3b4252",
        "accent.foreground": "#eceff4",
        "popover.background": "#272c36",
        "popover.foreground": "#eceff4",
        "primary.background": "#88c0d0",
        "primary.foreground": "#2e3440",
        "secondary.background": "#3b4252",
        "secondary.foreground": "#eceff4",
        "sidebar.background": "#272c36",
        "sidebar.foreground": "#d8dee9",
        "sidebar.border": "#3b4252",
        "tab_bar.background": "#272c36",
        "tab.active.background": "#2e3440",
        "tab.active.foreground": "#eceff4",
        "tab.foreground": "#9aa5b8",
        "title_bar.background": "#272c36",
        "title_bar.border": "#3b4252",
        "status_bar.background": "#272c36",
        "status_bar.border": "#3b4252",
        "list.background": "#272c36",
        "list.active.background": "#88c0d033",
        "list.active.border": "#88c0d0",
        "list.hover.background": "#3b4252",
        "list.highlight.foreground": "#88c0d0",
        "selection.background": "#434c5e",
        "caret": "#eceff4",
        "ring": "#88c0d0",
        "danger.background": "#bf616a",
        "danger.foreground": "#eceff4",
        "warning.background": "#ebcb8b",
        "warning.foreground": "#2e3440",
        "success.background": "#a3be8c",
        "success.foreground": "#2e3440"
      },
      "highlight": {
        "editor.foreground": "#d8dee9",
        "editor.background": "#2e3440",
        "editor.active_line.background": "#3b4252",
        "editor.line_number": "#616e88",
        "editor.active_line_number": "#d8dee9",
        "created": "#a3be8c",
        "modified": "#ebcb8b",
        "deleted": "#bf616a",
        "syntax": {
          "attribute": { "color": "#8fbcbb" },
          "boolean": { "color": "#81a1c1" },
          "comment": { "color": "#616e88", "font_style": "italic" },
          "constant": { "color": "#b48ead" },
          "function": { "color": "#88c0d0" },
          "keyword": { "color": "#81a1c1" },
          "number": { "color": "#b48ead" },
          "property": { "color": "#8fbcbb" },
          "string": { "color": "#a3be8c" },
          "type": { "color": "#8fbcbb" },
          "variable": { "color": "#d8dee9" }
        }
      }
    },
    {
      "name": "One Dark",
      "mode": "dark",
      "colors": {
        "background": "#282c34",
        "foreground": "#abb2bf",
        "border": "#3a3f4b",
        "input.border": "#4b5263",
        "muted.background": "#323640",
        "muted.foreground": "#7f848e",
        "accent.background": "#323842",
        "accent.foreground": "#e5e9f0",
        "popover.background": "#21252b",
        "popover.foreground": "#abb2bf",
        "primary.background": "#61afef",
        "primary.foreground": "#1e2127",
        "secondary.background": "#323842",
        "secondary.foreground": "#abb2bf",
        "sidebar.background": "#21252b",
        "sidebar.foreground": "#abb2bf",
        "sidebar.border": "#333842",
        "tab_bar.background": "#21252b",
        "tab.active.background": "#282c34",
        "tab.active.foreground": "#e5e9f0",
        "tab.foreground": "#7f848e",
        "title_bar.background": "#21252b",
        "title_bar.border": "#333842",
        "status_bar.background": "#21252b",
        "status_bar.border": "#333842",
        "list.background": "#21252b",
        "list.active.background": "#61afef33",
        "list.active.border": "#61afef",
        "list.hover.background": "#2c313c",
        "list.highlight.foreground": "#61afef",
        "selection.background": "#3e4451",
        "caret": "#528bff",
        "ring": "#61afef",
        "danger.background": "#e06c75",
        "danger.foreground": "#1e2127",
        "warning.background": "#e5c07b",
        "warning.foreground": "#1e2127",
        "success.background": "#98c379",
        "success.foreground": "#1e2127"
      },
      "highlight": {
        "editor.foreground": "#abb2bf",
        "editor.background": "#282c34",
        "editor.active_line.background": "#2c313c",
        "editor.line_number": "#5c6370",
        "editor.active_line_number": "#abb2bf",
        "created": "#98c379",
        "modified": "#e5c07b",
        "deleted": "#e06c75",
        "syntax": {
          "attribute": { "color": "#d19a66" },
          "boolean": { "color": "#d19a66" },
          "comment": { "color": "#5c6370", "font_style": "italic" },
          "constant": { "color": "#d19a66" },
          "function": { "color": "#61afef" },
          "keyword": { "color": "#c678dd" },
          "number": { "color": "#d19a66" },
          "property": { "color": "#e06c75" },
          "string": { "color": "#98c379" },
          "type": { "color": "#e5c07b" },
          "variable": { "color": "#abb2bf" },
          "variable.special": { "color": "#e06c75" }
        }
      }
    },
    {
      "name": "Ayu Dark",
      "mode": "dark",
      "colors": {
        "background": "#0b0e14",
        "foreground": "#bfbdb6",
        "border": "#1c212b",
        "input.border": "#2a3140",
        "muted.background": "#131721",
        "muted.foreground": "#6c7380",
        "accent.background": "#1a202c",
        "accent.foreground": "#bfbdb6",
        "popover.background": "#0f131a",
        "popover.foreground": "#bfbdb6",
        "primary.background": "#e6b450",
        "primary.foreground": "#0b0e14",
        "secondary.background": "#1a202c",
        "secondary.foreground": "#bfbdb6",
        "sidebar.background": "#0d1017",
        "sidebar.foreground": "#bfbdb6",
        "sidebar.border": "#1c212b",
        "tab_bar.background": "#0d1017",
        "tab.active.background": "#0b0e14",
        "tab.active.foreground": "#e6e1cf",
        "tab.foreground": "#6c7380",
        "title_bar.background": "#0d1017",
        "title_bar.border": "#1c212b",
        "status_bar.background": "#0d1017",
        "status_bar.border": "#1c212b",
        "list.background": "#0d1017",
        "list.active.background": "#e6b45033",
        "list.active.border": "#e6b450",
        "list.hover.background": "#161b24",
        "list.highlight.foreground": "#e6b450",
        "selection.background": "#273747",
        "caret": "#e6b450",
        "ring": "#e6b450",
        "danger.background": "#f07178",
        "danger.foreground": "#0b0e14",
        "warning.background": "#ffb454",
        "warning.foreground": "#0b0e14",
        "success.background": "#aad94c",
        "success.foreground": "#0b0e14"
      },
      "highlight": {
        "editor.foreground": "#bfbdb6",
        "editor.background": "#0b0e14",
        "editor.active_line.background": "#131721",
        "editor.line_number": "#475266",
        "editor.active_line_number": "#bfbdb6",
        "created": "#aad94c",
        "modified": "#ffb454",
        "deleted": "#f07178",
        "syntax": {
          "attribute": { "color": "#ffb454" },
          "boolean": { "color": "#d2a6ff" },
          "comment": { "color": "#626a73", "font_style": "italic" },
          "constant": { "color": "#d2a6ff" },
          "function": { "color": "#ffb454" },
          "keyword": { "color": "#ff8f40" },
          "number": { "color": "#d2a6ff" },
          "property": { "color": "#39bae6" },
          "string": { "color": "#aad94c" },
          "type": { "color": "#59c2ff" },
          "variable": { "color": "#bfbdb6" }
        }
      }
    },
    {
      "name": "Ayu Light",
      "mode": "light",
      "colors": {
        "background": "#fafafa",
        "foreground": "#5c6166",
        "border": "#e7e8e9",
        "input.border": "#d8d9db",
        "muted.background": "#f0f1f2",
        "muted.foreground": "#8a9199",
        "accent.background": "#eceeef",
        "accent.foreground": "#5c6166",
        "popover.background": "#ffffff",
        "popover.foreground": "#5c6166",
        "primary.background": "#ff9940",
        "primary.foreground": "#ffffff",
        "secondary.background": "#eceeef",
        "secondary.foreground": "#5c6166",
        "sidebar.background": "#f3f4f5",
        "sidebar.foreground": "#5c6166",
        "sidebar.border": "#e7e8e9",
        "tab_bar.background": "#f3f4f5",
        "tab.active.background": "#fafafa",
        "tab.active.foreground": "#363a3f",
        "tab.foreground": "#8a9199",
        "title_bar.background": "#f3f4f5",
        "title_bar.border": "#e7e8e9",
        "status_bar.background": "#f3f4f5",
        "status_bar.border": "#e7e8e9",
        "list.background": "#f3f4f5",
        "list.active.background": "#ff994026",
        "list.active.border": "#ff9940",
        "list.hover.background": "#e9ebed",
        "list.highlight.foreground": "#fa8d3e",
        "selection.background": "#d1e4f4",
        "caret": "#ff9940",
        "ring": "#ff9940",
        "danger.background": "#f07171",
        "danger.foreground": "#ffffff",
        "warning.background": "#f2ae49",
        "warning.foreground": "#ffffff",
        "success.background": "#86b300",
        "success.foreground": "#ffffff"
      },
      "highlight": {
        "editor.foreground": "#5c6166",
        "editor.background": "#fafafa",
        "editor.active_line.background": "#f0f1f2",
        "editor.line_number": "#b3b8bd",
        "editor.active_line_number": "#5c6166",
        "created": "#86b300",
        "modified": "#f2ae49",
        "deleted": "#f07171",
        "syntax": {
          "attribute": { "color": "#f2ae49" },
          "boolean": { "color": "#a37acc" },
          "comment": { "color": "#9da5b0", "font_style": "italic" },
          "constant": { "color": "#a37acc" },
          "function": { "color": "#f2ae49" },
          "keyword": { "color": "#fa8d3e" },
          "number": { "color": "#a37acc" },
          "property": { "color": "#399ee6" },
          "string": { "color": "#86b300" },
          "type": { "color": "#399ee6" },
          "variable": { "color": "#5c6166" }
        }
      }
    }
  ]
}"##;

#[cfg(test)]
mod tests {
    use super::{
        BUILTIN_SENTINEL_THEME, BUILTIN_THEMES_JSON, update_toml_key_line, update_toml_theme_line,
    };

    #[test]
    fn updates_numeric_and_bool_keys_without_touching_similar_names() {
        let input = "# sizes\nui_font_size = 14.0\nui_font_size_note = 1\nshow_hidden_files = true\n";
        let out = update_toml_key_line(input, "ui_font_size", &toml::Value::Float(17.0));
        let out = update_toml_key_line(&out, "show_hidden_files", &toml::Value::Boolean(false));
        let out = update_toml_key_line(&out, "mono_font_size", &toml::Value::Float(13.0));
        assert!(out.contains("# sizes"));
        assert!(out.contains("ui_font_size = 17.0"));
        assert!(out.contains("ui_font_size_note = 1"));
        let (parsed, _warnings) = vinner_core::settings::parse_tolerant(&out);
        assert_eq!(parsed.ui_font_size, 17.0);
        assert!(!parsed.show_hidden_files);
        assert_eq!(parsed.mono_font_size, 13.0);
    }

    #[test]
    fn updates_theme_line_preserving_comments_and_other_keys() {
        let input = "# comment\ntheme = \"Default Dark\"\ntab_size = 4\n";
        let out = update_toml_theme_line(input, "Tokyo Night");
        assert!(out.contains("# comment"));
        assert!(out.contains("theme = \"Tokyo Night\""));
        assert!(out.contains("tab_size = 4"));
        let (parsed, warnings) = vinner_core::settings::parse_tolerant(&out);
        assert!(warnings.is_empty());
        assert_eq!(parsed.theme, "Tokyo Night");
        assert_eq!(parsed.tab_size, 4);
    }

    #[test]
    fn appends_theme_line_when_missing() {
        let input = "# custom\ntab_size = 2\n";
        let out = update_toml_theme_line(input, "Nord");
        let (parsed, warnings) = vinner_core::settings::parse_tolerant(&out);
        assert!(warnings.is_empty());
        assert_eq!(parsed.theme, "Nord");
        assert_eq!(parsed.tab_size, 2);
    }

    #[test]
    fn builtin_themes_json_parses_cleanly() {
        let parsed: gpui_kit::component::ThemeSet =
            serde_json::from_str(BUILTIN_THEMES_JSON).expect("valid ThemeSet JSON");
        assert!(parsed.themes.len() >= 10);
        assert!(
            parsed
                .themes
                .iter()
                .any(|t| t.name.as_ref() == BUILTIN_SENTINEL_THEME)
        );
    }
}
