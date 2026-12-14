use std::rc::Rc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    status_bar::StatusBar,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{LineEnding, TextEncoding};

/// Git branch summary rendered in the left branch slot of [`StatusBarView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitBranchStatus {
    pub branch_name: SharedString,
    /// Optional compact detail (e.g. ahead/behind or dirty count).
    pub detail: Option<SharedString>,
}

/// Blame annotation for the active editor cursor's current line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineBlameStatus {
    /// Compact status bar text: `author, relative_date · summary` (or `You · Uncommitted`).
    pub label: SharedString,
    /// Full tooltip text shown on hover.
    pub tooltip: SharedString,
}

/// Snapshot of the currently active center tab shown in the bottom status bar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActiveTabStatus {
    pub display_path: SharedString,
    pub language: SharedString,
    /// 1-based line and column when an editable/text document is active.
    pub cursor: Option<(usize, usize)>,
    pub line_ending: Option<LineEnding>,
    pub encoding: Option<TextEncoding>,
    pub has_bom: bool,
    pub dirty: bool,
    pub readonly: bool,
    pub deleted_on_disk: bool,
    /// Lazily computed Git blame info for the active editor's current line.
    pub line_blame: Option<LineBlameStatus>,
}

type StatusClickHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// Bottom status bar entity owned by `WorkspaceView`.
///
/// Layout (mirrors PyCharm's classic status bar):
/// - Left: sidebar toggle button, active file path / badges, current line blame
/// - Right: `Ln X, Col Y`, indentation, clickable encoding button, line ending,
///   language, theme picker button, and the git branch widget in the far-right corner.
pub struct StatusBarView {
    sidebar_open: bool,
    show_sidebar_toggle: bool,
    branch_status: Option<GitBranchStatus>,
    on_branch_click: Option<StatusClickHandler>,
    on_encoding_click: Option<StatusClickHandler>,
    on_blame_click: Option<StatusClickHandler>,
    tab_status: Option<ActiveTabStatus>,
    tab_size: usize,
    hard_tabs: bool,
    workspace_name: SharedString,
    on_toggle_sidebar: StatusClickHandler,
    on_open_theme_picker: StatusClickHandler,
}

impl StatusBarView {
    pub fn new(
        workspace_name: SharedString,
        sidebar_open: bool,
        tab_size: usize,
        hard_tabs: bool,
        on_toggle_sidebar: impl Fn(&mut Window, &mut App) + 'static,
        on_open_theme_picker: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            sidebar_open,
            show_sidebar_toggle: true,
            branch_status: None,
            on_branch_click: None,
            on_encoding_click: None,
            on_blame_click: None,
            tab_status: None,
            tab_size,
            hard_tabs,
            workspace_name,
            on_toggle_sidebar: Rc::new(on_toggle_sidebar),
            on_open_theme_picker: Rc::new(on_open_theme_picker),
        }
    }

    pub fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open != open {
            self.sidebar_open = open;
            cx.notify();
        }
    }

    /// Single-file windows have no sidebar to toggle.
    pub fn set_show_sidebar_toggle(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_sidebar_toggle = show;
        cx.notify();
    }

    pub fn set_workspace_name(&mut self, name: SharedString, cx: &mut Context<Self>) {
        if self.workspace_name != name {
            self.workspace_name = name;
            cx.notify();
        }
    }

    pub fn set_indentation(&mut self, tab_size: usize, hard_tabs: bool, cx: &mut Context<Self>) {
        if self.tab_size != tab_size || self.hard_tabs != hard_tabs {
            self.tab_size = tab_size;
            self.hard_tabs = hard_tabs;
            cx.notify();
        }
    }

    pub fn set_tab_status(&mut self, status: Option<ActiveTabStatus>, cx: &mut Context<Self>) {
        if self.tab_status != status {
            self.tab_status = status;
            cx.notify();
        }
    }

    pub fn set_branch_status(&mut self, branch: Option<GitBranchStatus>, cx: &mut Context<Self>) {
        if self.branch_status != branch {
            self.branch_status = branch;
            cx.notify();
        }
    }

    pub fn set_on_branch_click(
        &mut self,
        handler: Option<impl Fn(&mut Window, &mut App) + 'static>,
        cx: &mut Context<Self>,
    ) {
        self.on_branch_click = handler.map(|h| Rc::new(h) as StatusClickHandler);
        cx.notify();
    }

    pub fn set_on_encoding_click(
        &mut self,
        handler: Option<impl Fn(&mut Window, &mut App) + 'static>,
        cx: &mut Context<Self>,
    ) {
        self.on_encoding_click = handler.map(|h| Rc::new(h) as StatusClickHandler);
        cx.notify();
    }

    pub fn set_on_blame_click(
        &mut self,
        handler: Option<impl Fn(&mut Window, &mut App) + 'static>,
        cx: &mut Context<Self>,
    ) {
        self.on_blame_click = handler.map(|h| Rc::new(h) as StatusClickHandler);
        cx.notify();
    }
}

impl Render for StatusBarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let warning = theme.warning;
        let danger = theme.danger;
        let theme_name = theme.theme_name().clone();

        let toggle_cb = self.on_toggle_sidebar.clone();
        let sidebar_icon = if self.sidebar_open {
            IconName::PanelLeft
        } else {
            IconName::PanelLeftOpen
        };

        let theme_cb = self.on_open_theme_picker.clone();
        let branch_click = self.on_branch_click.clone();
        let encoding_click = self.on_encoding_click.clone();
        let blame_click = self.on_blame_click.clone();
        let indent_label = if self.hard_tabs {
            format!("Tabs: {}", self.tab_size)
        } else {
            format!("Spaces: {}", self.tab_size)
        };

        let mut bar = StatusBar::new().h(rems(1.75)).py_0().px_2().text_sm();
        if self.show_sidebar_toggle {
            bar = bar.left(
                Button::new("status-toggle-sidebar")
                    .icon(sidebar_icon)
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .tooltip("Toggle Sidebar (⌘B)")
                    .on_click(move |_, window, cx| toggle_cb(window, cx)),
            );
        }

        let branch_btn = self.branch_status.as_ref().map(|branch| {
            let label = match &branch.detail {
                Some(detail) if !detail.is_empty() => format!("{} {}", branch.branch_name, detail),
                _ => branch.branch_name.to_string(),
            };
            let btn = Button::new("status-git-branch")
                .small()
                .ghost()
                .tab_stop(false)
                .icon(Icon::new(assets::IconName::GitBranch).small())
                .tooltip("Switch Branch")
                .label(label);
            if let Some(cb) = branch_click {
                btn.on_click(move |_, window, cx| cb(window, cx))
            } else {
                btn
            }
        });

        if let Some(tab) = &self.tab_status {
            bar = bar.left(
                h_flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .max_w(px(280.))
                            .text_color(fg)
                            .child(tab.display_path.clone()),
                    )
                    .when(tab.dirty, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_color(warning)
                                .font_weight(FontWeight::MEDIUM)
                                .child("● Modified"),
                        )
                    })
                    .when(tab.deleted_on_disk, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_color(danger)
                                .font_weight(FontWeight::MEDIUM)
                                .child("Deleted on disk"),
                        )
                    })
                    .when(tab.readonly, |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_color(muted)
                                .child("Read-only"),
                        )
                    }),
            );

            // Current-line Git blame annotation (lazily computed for active clean tracked files).
            if let Some(blame) = &tab.line_blame {
                let label = truncate_chars(blame.label.as_ref(), 52);
                let btn = Button::new("status-line-blame")
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .icon(Icon::new(assets::IconName::GitCommitHorizontal).small())
                    .label(label)
                    .tooltip(blame.tooltip.clone());
                let btn = if let Some(cb) = blame_click {
                    btn.on_click(move |_, window, cx| cb(window, cx))
                } else {
                    btn
                };
                bar = bar.left(btn);
            }

            if let Some((line, col)) = tab.cursor {
                bar = bar.right(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .text_color(fg)
                        .child(format!("Ln {line}, Col {col}")),
                );
            }

            if tab.cursor.is_some() {
                bar = bar.right(div().flex_shrink_0().px_1().child(indent_label));
            }

            if let Some(encoding) = tab.encoding {
                let enc_label = format_encoding(encoding, tab.has_bom);
                let btn = Button::new("status-encoding")
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .label(enc_label)
                    .tooltip("Select Encoding (Reopen / Save with Encoding)");
                let btn = if let Some(cb) = encoding_click {
                    btn.on_click(move |_, window, cx| cb(window, cx))
                } else {
                    btn
                };
                bar = bar.right(btn);
            }

            if let Some(le) = tab.line_ending {
                bar = bar.right(div().flex_shrink_0().px_1().child(format_line_ending(le)));
            }

            if !tab.language.is_empty() {
                bar = bar.right(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .text_color(fg)
                        .child(tab.language.clone()),
                );
            }
        } else {
            bar = bar.left(
                div()
                    .truncate()
                    .text_color(muted)
                    .child(self.workspace_name.clone()),
            );
        }

        bar.right(
            Button::new("status-theme-picker")
                .small()
                .ghost()
                .tab_stop(false)
                .icon(Icon::new(IconName::Palette).small())
                .label(theme_name)
                .tooltip("Select Theme (⌘K ⌘T)")
                .on_click(move |_, window, cx| theme_cb(window, cx)),
        )
        .when_some(branch_btn, |bar, btn| bar.right(btn))
    }
}

pub fn format_language_label(lang: Option<&str>) -> SharedString {
    match lang {
        Some("rust") => "Rust".into(),
        Some("python") => "Python".into(),
        Some("go") => "Go".into(),
        Some("java") => "Java".into(),
        Some("kotlin") => "Kotlin".into(),
        Some("scala") => "Scala".into(),
        Some("javascript") => "JavaScript".into(),
        Some("typescript") => "TypeScript".into(),
        Some("tsx") => "TSX".into(),
        Some("html") => "HTML".into(),
        Some("css") => "CSS".into(),
        Some("sql") => "SQL".into(),
        Some("json") => "JSON".into(),
        Some("yaml") => "YAML".into(),
        Some("toml") => "TOML".into(),
        Some("markdown") => "Markdown".into(),
        Some("bash") => "Shell".into(),
        Some("c") => "C".into(),
        Some("cpp") => "C++".into(),
        Some("ruby") => "Ruby".into(),
        Some("php") => "PHP".into(),
        Some("lua") => "Lua".into(),
        Some("make") => "Makefile".into(),
        Some("diff") => "Diff".into(),
        Some("xml") => "XML".into(),
        Some(other) => other.to_string().into(),
        None => "Plain Text".into(),
    }
}

fn format_line_ending(le: LineEnding) -> &'static str {
    match le {
        LineEnding::Lf => "LF",
        LineEnding::Crlf => "CRLF",
        LineEnding::Mixed => "Mixed",
    }
}

pub fn format_encoding(enc: TextEncoding, has_bom: bool) -> String {
    let base = enc.base_encoding().display_name();
    match (has_bom, enc.had_decoding_errors()) {
        (true, true) => format!("{base} with BOM (Lossy)"),
        (true, false) => format!("{base} with BOM"),
        (false, true) => format!("{base} (Lossy)"),
        (false, false) => base.to_string(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::format_encoding;
    use vinner_core::TextEncoding;

    #[test]
    fn formats_encoding_display_names_cleanly() {
        assert_eq!(format_encoding(TextEncoding::Utf8, false), "UTF-8");
        assert_eq!(format_encoding(TextEncoding::Utf8, true), "UTF-8 with BOM");
        assert_eq!(format_encoding(TextEncoding::Gbk, false), "GBK");
        assert_eq!(format_encoding(TextEncoding::Gb18030, false), "GB18030");
        assert_eq!(format_encoding(TextEncoding::Utf16Le, true), "UTF-16 LE with BOM");
        assert_eq!(format_encoding(TextEncoding::Utf8Lossy, false), "UTF-8 (Lossy)");
    }
}
