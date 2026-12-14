use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, RwLock};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, ThemeConfig,
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{FileIndex, FileMatch, FuzzyMatcher, Settings};

use crate::theme;

const MAX_QUICK_OPEN_RESULTS: usize = 60;

/// Built-in palette commands available by prefixing the Cmd+P query with `>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteCommand {
    SelectTheme,
    OpenSettings,
    OpenFile,
    OpenFolder,
    ToggleSidebar,
    RevealActiveFile,
    FocusSearchPanel,
    FocusGitPanel,
    GitOpenLog,
    GitFileHistory,
    GitBlameFile,
    GitCommit,
    GitFetch,
    GitPull,
    GitPush,
    GitSwitchBranch,
    GitStageAll,
    ReopenWithEncoding,
    SaveWithEncoding,
    MarkdownTogglePreview,
    MarkdownToggleSplit,
    MarkdownShowSource,
}

#[derive(Clone, Copy)]
struct CommandSpec {
    command: PaletteCommand,
    label: &'static str,
    shortcut: &'static str,
    keywords: &'static str,
}

const PALETTE_COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        command: PaletteCommand::SelectTheme,
        label: "Select Color Theme…",
        shortcut: "⌘K ⌘T",
        keywords: "theme color dark light appearance palette",
    },
    CommandSpec {
        command: PaletteCommand::OpenSettings,
        label: "Open Settings (settings.toml)",
        shortcut: "⌘,",
        keywords: "settings config preferences toml font",
    },
    CommandSpec {
        command: PaletteCommand::OpenFile,
        label: "Open File…",
        shortcut: "⇧⌘O",
        keywords: "open file document path",
    },
    CommandSpec {
        command: PaletteCommand::OpenFolder,
        label: "Open Folder…",
        shortcut: "⌘O",
        keywords: "open folder workspace directory project",
    },
    CommandSpec {
        command: PaletteCommand::ToggleSidebar,
        label: "Toggle Sidebar",
        shortcut: "⌘B",
        keywords: "sidebar explorer panel dock left",
    },
    CommandSpec {
        command: PaletteCommand::RevealActiveFile,
        label: "Reveal Active File in Explorer",
        shortcut: "⌘⇧R",
        keywords: "reveal locate active file tree explorer",
    },
    CommandSpec {
        command: PaletteCommand::FocusSearchPanel,
        label: "Search: Find in Files",
        shortcut: "⌘⇧F",
        keywords: "search find grep global files workspace regex",
    },
    CommandSpec {
        command: PaletteCommand::ReopenWithEncoding,
        label: "Reopen with Encoding…",
        shortcut: "",
        keywords: "encoding charset gbk utf8 utf16 big5 shiftjis reopen decode",
    },
    CommandSpec {
        command: PaletteCommand::SaveWithEncoding,
        label: "Save with Encoding…",
        shortcut: "",
        keywords: "encoding charset gbk utf8 utf16 big5 shiftjis save convert",
    },
    CommandSpec {
        command: PaletteCommand::MarkdownTogglePreview,
        label: "Markdown: Toggle Preview",
        shortcut: "⇧⌘V",
        keywords: "markdown md preview render view",
    },
    CommandSpec {
        command: PaletteCommand::MarkdownToggleSplit,
        label: "Markdown: Toggle Split Preview",
        shortcut: "⌘K V",
        keywords: "markdown md split side preview render",
    },
    CommandSpec {
        command: PaletteCommand::MarkdownShowSource,
        label: "Markdown: Show Source",
        shortcut: "",
        keywords: "markdown md source code edit raw",
    },
    CommandSpec {
        command: PaletteCommand::FocusGitPanel,
        label: "Git: Show Changes",
        shortcut: "⌘⇧G",
        keywords: "git panel changes source control sidebar",
    },
    CommandSpec {
        command: PaletteCommand::GitBlameFile,
        label: "Git: Blame File",
        shortcut: "",
        keywords: "git blame annotate line author commit",
    },
    CommandSpec {
        command: PaletteCommand::GitFileHistory,
        label: "Git: File History",
        shortcut: "",
        keywords: "git file history log commits follow",
    },
    CommandSpec {
        command: PaletteCommand::GitOpenLog,
        label: "Git: Open Log",
        shortcut: "",
        keywords: "git log history commits graph",
    },
    CommandSpec {
        command: PaletteCommand::GitCommit,
        label: "Git: Commit",
        shortcut: "⌘↵",
        keywords: "git commit message amend stage",
    },
    CommandSpec {
        command: PaletteCommand::GitSwitchBranch,
        label: "Git: Switch Branch",
        shortcut: "",
        keywords: "git branch switch checkout create",
    },
    CommandSpec {
        command: PaletteCommand::GitStageAll,
        label: "Git: Stage All",
        shortcut: "",
        keywords: "git stage add all changes",
    },
    CommandSpec {
        command: PaletteCommand::GitFetch,
        label: "Git: Fetch",
        shortcut: "",
        keywords: "git fetch remote sync",
    },
    CommandSpec {
        command: PaletteCommand::GitPull,
        label: "Git: Pull",
        shortcut: "",
        keywords: "git pull remote sync update",
    },
    CommandSpec {
        command: PaletteCommand::GitPush,
        label: "Git: Push",
        shortcut: "",
        keywords: "git push remote sync publish upstream",
    },
];

/// Events emitted by [`QuickOpenModal`].
pub enum QuickOpenEvent {
    OpenFile(PathBuf),
    RunCommand(PaletteCommand),
    Dismiss,
}

/// Cmd+P Quick Open modal palette over [`FileIndex`] + reusable [`FuzzyMatcher`].
///
/// Prefixing the query with `>` switches to command mode (including `Select Color Theme…`).
pub struct QuickOpenModal {
    input: Entity<InputState>,
    file_index: Arc<RwLock<FileIndex>>,
    index_ready: bool,
    matcher: FuzzyMatcher,
    file_matches: Vec<FileMatch>,
    command_matches: Vec<CommandSpec>,
    command_mode: bool,
    selected_ix: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<QuickOpenEvent> for QuickOpenModal {}

impl QuickOpenModal {
    pub fn new(
        file_index: Arc<RwLock<FileIndex>>,
        index_ready: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search files by name… (type '>' for commands)")
        });

        let input_sub = cx.subscribe_in(&input, window, |this, _input, event: &InputEvent, window, cx| {
            match event {
                InputEvent::Change => {
                    this.refresh_matches(cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.confirm_selected(window, cx);
                }
                _ => {}
            }
        });

        input.update(cx, |state, cx| state.focus(window, cx));

        let mut modal = Self {
            input,
            file_index,
            index_ready,
            matcher: FuzzyMatcher::new(),
            file_matches: Vec::new(),
            command_matches: Vec::new(),
            command_mode: false,
            selected_ix: 0,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![input_sub],
        };
        modal.refresh_matches(cx);
        modal
    }

    pub fn set_index_ready(&mut self, ready: bool, cx: &mut Context<Self>) {
        self.index_ready = ready;
        self.refresh_matches(cx);
    }

    pub fn refresh_matches(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().to_string();
        if let Some(cmd_query) = query.strip_prefix('>') {
            self.command_mode = true;
            let needle = cmd_query.trim().to_ascii_lowercase();
            self.command_matches = PALETTE_COMMANDS
                .iter()
                .copied()
                .filter(|spec| {
                    if needle.is_empty() {
                        return true;
                    }
                    spec.label.to_ascii_lowercase().contains(&needle)
                        || spec.keywords.contains(&needle)
                })
                .collect();
            self.file_matches.clear();
        } else {
            self.command_mode = false;
            self.command_matches.clear();
            let guard = self.file_index.read().unwrap_or_else(|e| e.into_inner());
            self.file_matches = guard.search_with(&query, MAX_QUICK_OPEN_RESULTS, &mut self.matcher);
        }

        let len = self.item_count();
        if len == 0 {
            self.selected_ix = 0;
        } else {
            self.selected_ix = self.selected_ix.min(len - 1);
        }
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn item_count(&self) -> usize {
        if self.command_mode {
            self.command_matches.len()
        } else {
            self.file_matches.len()
        }
    }

    fn select_prev(&mut self, cx: &mut Context<Self>) {
        let len = self.item_count();
        if len == 0 {
            return;
        }
        self.selected_ix = if self.selected_ix == 0 {
            len - 1
        } else {
            self.selected_ix - 1
        };
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_next(&mut self, cx: &mut Context<Self>) {
        let len = self.item_count();
        if len == 0 {
            return;
        }
        self.selected_ix = (self.selected_ix + 1) % len;
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn confirm_selected(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.command_mode {
            if let Some(spec) = self.command_matches.get(self.selected_ix) {
                cx.emit(QuickOpenEvent::RunCommand(spec.command));
            }
        } else if let Some(hit) = self.file_matches.get(self.selected_ix) {
            cx.emit(QuickOpenEvent::OpenFile(hit.abs_path.clone()));
        }
    }

    fn activate_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.selected_ix = ix;
        if self.command_mode {
            if let Some(spec) = self.command_matches.get(ix) {
                cx.emit(QuickOpenEvent::RunCommand(spec.command));
            }
        } else if let Some(hit) = self.file_matches.get(ix) {
            cx.emit(QuickOpenEvent::OpenFile(hit.abs_path.clone()));
        }
    }
}

impl Focusable for QuickOpenModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for QuickOpenModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let popover_bg = theme.popover;
        let popover_fg = theme.popover_foreground;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let highlight_fg = theme.list_highlight_foreground;
        let overlay = theme.overlay;
        let radius = theme.radius_lg;

        let item_count = self.item_count();
        let selected_ix = self.selected_ix;
        let command_mode = self.command_mode;
        let index_ready = self.index_ready;
        let total_indexed = self
            .file_index
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .len();

        let view = cx.entity().clone();
        let list_view = view.clone();

        div()
            .id("quick-open-backdrop")
            .absolute()
            .inset_0()
            .bg(overlay)
            .occlude()
            .flex()
            .justify_center()
            .items_start()
            .pt(px(64.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _, _window, cx| {
                    cx.emit(QuickOpenEvent::Dismiss);
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let ctrl = event.keystroke.modifiers.control;
                if key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.emit(QuickOpenEvent::Dismiss);
                } else if key == "up" || (ctrl && key == "p") {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.select_prev(cx);
                } else if key == "down" || (ctrl && key == "n") {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.select_next(cx);
                }
            }))
            .child(
                v_flex()
                    .id("quick-open-surface")
                    .w(px(600.))
                    .max_w(relative(0.9))
                    .bg(popover_bg)
                    .text_color(popover_fg)
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(border)
                            .child(Icon::new(IconName::Search).small().text_color(muted_fg))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .cleanable(true),
                                ),
                            ),
                    )
                    .child(if item_count == 0 {
                        div()
                            .px_4()
                            .py_6()
                            .text_xs()
                            .text_color(muted_fg)
                            .child(if !command_mode && !index_ready {
                                "Indexing workspace files…"
                            } else {
                                "No matching results"
                            })
                            .into_any_element()
                    } else {
                        let list_height = px((item_count.min(12) as f32) * 32.0 + 8.0);
                        div()
                            .w_full()
                            .h(list_height)
                            .py_1()
                            .child(
                                uniform_list(
                                    "quick-open-list",
                                    item_count,
                                    move |range, _window, cx| {
                                        let state = list_view.read(cx);
                                        range
                                            .map(|ix| {
                                                let is_selected = ix == selected_ix;
                                                let click_view = list_view.clone();

                                                if state.command_mode {
                                                    let spec = state.command_matches[ix];
                                                    ListItem::new(ix)
                                                        .w_full()
                                                        .selected(is_selected)
                                                        .h(px(32.))
                                                        .px_3()
                                                        .text_sm()
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_3()
                                                                .child(
                                                                    h_flex()
                                                                        .items_center()
                                                                        .gap_2()
                                                                        .child(
                                                                            Icon::new(IconName::Settings2)
                                                                                .small()
                                                                                .text_color(muted_fg),
                                                                        )
                                                                        .child(spec.label),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .text_xs()
                                                                        .text_color(muted_fg)
                                                                        .child(spec.shortcut),
                                                                ),
                                                        )
                                                        .on_click(move |_, _window, cx| {
                                                            click_view.update(cx, |this, cx| {
                                                                this.activate_index(ix, cx);
                                                            });
                                                        })
                                                        .into_any_element()
                                                } else {
                                                    let hit = &state.file_matches[ix];
                                                    let (name_el, dir_el) = render_highlighted_path(
                                                        &hit.rel_path,
                                                        &hit.matched_indices,
                                                        highlight_fg,
                                                        muted_fg,
                                                    );
                                                    ListItem::new(ix)
                                                        .w_full()
                                                        .selected(is_selected)
                                                        .h(px(32.))
                                                        .px_3()
                                                        .text_sm()
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .gap_2()
                                                                .overflow_hidden()
                                                                .child(
                                                                    crate::file_icons::render_file_icon(
                                                                        std::path::Path::new(&hit.rel_path),
                                                                        px(15.),
                                                                        muted_fg,
                                                                    ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .flex_shrink_0()
                                                                        .child(name_el),
                                                                )
                                                                .when_some(dir_el, |row, dir| {
                                                                    row.child(
                                                                        div()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .truncate()
                                                                            .text_xs()
                                                                            .text_color(muted_fg)
                                                                            .child(dir),
                                                                    )
                                                                }),
                                                        )
                                                        .on_click(move |_, _window, cx| {
                                                            click_view.update(cx, |this, cx| {
                                                                this.activate_index(ix, cx);
                                                            });
                                                        })
                                                        .into_any_element()
                                                }
                                            })
                                            .collect()
                                    },
                                )
                                .size_full()
                                .track_scroll(&self.scroll_handle),
                            )
                            .into_any_element()
                    })
                    .child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .justify_between()
                            .items_center()
                            .border_t_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted_fg)
                            .child("↑↓ navigate · ↵ open · Esc close")
                            .child(if command_mode {
                                "Commands".to_string()
                            } else if !index_ready {
                                "Indexing…".to_string()
                            } else {
                                format!("{total_indexed} files")
                            }),
                    ),
            )
    }
}

/// Events emitted by [`ThemePickerModal`].
pub enum ThemePickerEvent {
    Selected(String),
    Dismissed,
}

/// Modal palette for selecting and live-previewing themes (Cmd+K Cmd+T or status bar).
pub struct ThemePickerModal {
    input: Entity<InputState>,
    settings: Settings,
    all_themes: Vec<Rc<ThemeConfig>>,
    filtered: Vec<Rc<ThemeConfig>>,
    selected_ix: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ThemePickerEvent> for ThemePickerModal {}

impl ThemePickerModal {
    pub fn new(settings: Settings, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Filter color themes…"));
        let all_themes = theme::sorted_themes(cx);
        let active_name = settings.theme.clone();

        let selected_ix = all_themes
            .iter()
            .position(|t| t.name.as_ref().eq_ignore_ascii_case(&active_name))
            .unwrap_or(0);

        let input_sub = cx.subscribe_in(&input, window, |this, _input, event: &InputEvent, _window, cx| {
            match event {
                InputEvent::Change => {
                    this.refresh_filter(cx);
                }
                InputEvent::PressEnter { .. } => {
                    this.confirm_selected(cx);
                }
                _ => {}
            }
        });

        input.update(cx, |state, cx| state.focus(window, cx));

        let scroll_handle = UniformListScrollHandle::new();
        scroll_handle.scroll_to_item(selected_ix, ScrollStrategy::Center);

        Self {
            input,
            settings,
            filtered: all_themes.clone(),
            all_themes,
            selected_ix,
            scroll_handle,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![input_sub],
        }
    }

    fn refresh_filter(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value().trim().to_ascii_lowercase();
        let mut ranked: Vec<(u8, usize, Rc<ThemeConfig>)> = self
            .all_themes
            .iter()
            .enumerate()
            .filter_map(|(ix, t)| {
                let rank = theme_match_rank(t.name.as_ref(), t.mode.name(), &query)?;
                Some((rank, ix, t.clone()))
            })
            .collect();
        ranked.sort_by_key(|(rank, ix, _)| (*rank, *ix));
        self.filtered = ranked.into_iter().map(|(_, _, t)| t).collect();
        self.selected_ix = 0;
        self.preview_selected(cx);
        self.scroll_handle
            .scroll_to_item(0, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_prev(&mut self, cx: &mut Context<Self>) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected_ix = if self.selected_ix == 0 {
            self.filtered.len() - 1
        } else {
            self.selected_ix - 1
        };
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        self.preview_selected(cx);
        cx.notify();
    }

    fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected_ix = (self.selected_ix + 1) % self.filtered.len();
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        self.preview_selected(cx);
        cx.notify();
    }

    fn preview_selected(&self, cx: &mut Context<Self>) {
        if let Some(cfg) = self.filtered.get(self.selected_ix) {
            theme::preview_theme(cfg.name.as_ref(), &self.settings, cx);
        }
    }

    fn confirm_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(cfg) = self.filtered.get(self.selected_ix) {
            cx.emit(ThemePickerEvent::Selected(cfg.name.to_string()));
        }
    }

    fn activate_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(cfg) = self.filtered.get(ix) {
            self.selected_ix = ix;
            cx.emit(ThemePickerEvent::Selected(cfg.name.to_string()));
        }
    }
}

impl Focusable for ThemePickerModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ThemePickerModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let popover_bg = theme.popover;
        let popover_fg = theme.popover_foreground;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let overlay = theme.overlay;
        let radius = theme.radius_lg;

        let count = self.filtered.len();
        let selected_ix = self.selected_ix;
        let saved_theme = self.settings.theme.clone();
        let list_view = cx.entity().clone();

        div()
            .id("theme-picker-backdrop")
            .absolute()
            .inset_0()
            .bg(overlay)
            .occlude()
            .flex()
            .justify_center()
            .items_start()
            .pt(px(64.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_this, _, _window, cx| {
                    cx.emit(ThemePickerEvent::Dismissed);
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let ctrl = event.keystroke.modifiers.control;
                if key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.emit(ThemePickerEvent::Dismissed);
                } else if key == "up" || (ctrl && key == "p") {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.select_prev(cx);
                } else if key == "down" || (ctrl && key == "n") {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.select_next(cx);
                }
            }))
            .child(
                v_flex()
                    .id("theme-picker-surface")
                    .w(px(460.))
                    .max_w(relative(0.9))
                    .bg(popover_bg)
                    .text_color(popover_fg)
                    .border_1()
                    .border_color(border)
                    .rounded(radius)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .px_3()
                            .py_2()
                            .gap_2()
                            .items_center()
                            .border_b_1()
                            .border_color(border)
                            .child(Icon::new(IconName::Palette).small().text_color(muted_fg))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.input)
                                        .appearance(false)
                                        .bordered(false)
                                        .focus_bordered(false)
                                        .cleanable(true),
                                ),
                            ),
                    )
                    .child(if count == 0 {
                        div()
                            .px_4()
                            .py_6()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("No matching themes")
                            .into_any_element()
                    } else {
                        let list_height = px((count.min(12) as f32) * 32.0 + 8.0);
                        div()
                            .w_full()
                            .h(list_height)
                            .py_1()
                            .child(
                                uniform_list(
                                    "theme-picker-list",
                                    count,
                                    move |range, _window, cx| {
                                        let state = list_view.read(cx);
                                        range
                                            .map(|ix| {
                                                let cfg = &state.filtered[ix];
                                                let is_selected = ix == selected_ix;
                                                let is_saved =
                                                    cfg.name.as_ref().eq_ignore_ascii_case(&saved_theme);
                                                let mode_icon = if cfg.mode.is_dark() {
                                                    IconName::Moon
                                                } else {
                                                    IconName::Sun
                                                };
                                                let click_view = list_view.clone();

                                                ListItem::new(ix)
                                                    .w_full()
                                                    .selected(is_selected)
                                                    .h(px(32.))
                                                    .px_3()
                                                    .text_sm()
                                                    .child(
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .justify_between()
                                                            .gap_2()
                                                            .child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .child(
                                                                        Icon::new(mode_icon)
                                                                            .small()
                                                                            .text_color(muted_fg),
                                                                    )
                                                                    .child(cfg.name.clone()),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .when(is_saved, |row| {
                                                                        row.child(
                                                                            Icon::new(IconName::Check)
                                                                                .small(),
                                                                        )
                                                                    })
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(muted_fg)
                                                                            .child(if cfg.mode.is_dark() {
                                                                                "Dark"
                                                                            } else {
                                                                                "Light"
                                                                            }),
                                                                    ),
                                                            ),
                                                    )
                                                    .on_click(move |_, _window, cx| {
                                                        click_view.update(cx, |this, cx| {
                                                            this.activate_index(ix, cx);
                                                        });
                                                    })
                                                    .into_any_element()
                                            })
                                            .collect()
                                    },
                                )
                                .size_full()
                                .track_scroll(&self.scroll_handle),
                            )
                            .into_any_element()
                    })
                    .child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .justify_between()
                            .items_center()
                            .border_t_1()
                            .border_color(border)
                            .text_xs()
                            .text_color(muted_fg)
                            .child("↑↓ preview · ↵ save to settings.toml · Esc cancel")
                            .child(format!("{count} themes")),
                    ),
            )
    }
}

/// Splits `rel_path` into filename + optional parent directory with UTF-8 safe highlight spans
/// derived from `matched_indices` (0-based Unicode scalar indices into `rel_path`).
fn render_highlighted_path(
    rel_path: &str,
    matched_indices: &[u32],
    highlight_fg: Hsla,
    muted_fg: Hsla,
) -> (StyledText, Option<StyledText>) {
    let name_hl = HighlightStyle {
        color: Some(highlight_fg),
        font_weight: Some(FontWeight::BOLD),
        ..Default::default()
    };
    let dir_hl = HighlightStyle {
        color: Some(highlight_fg),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let _ = muted_fg;

    if let Some(slash_byte) = rel_path.rfind('/') {
        let dir_str = &rel_path[..slash_byte];
        let name_str = &rel_path[slash_byte + 1..];
        let dir_chars = dir_str.chars().count() as u32;
        let name_char_offset = dir_chars + 1;

        let name_ranges = char_indices_to_byte_ranges(name_str, name_char_offset, matched_indices, name_hl);
        let dir_ranges = char_indices_to_byte_ranges(dir_str, 0, matched_indices, dir_hl);

        let name_text = if name_ranges.is_empty() {
            StyledText::new(name_str.to_string())
        } else {
            StyledText::new(name_str.to_string()).with_highlights(name_ranges)
        };
        let dir_text = if dir_ranges.is_empty() {
            StyledText::new(dir_str.to_string())
        } else {
            StyledText::new(dir_str.to_string()).with_highlights(dir_ranges)
        };
        (name_text, Some(dir_text))
    } else {
        let name_ranges = char_indices_to_byte_ranges(rel_path, 0, matched_indices, name_hl);
        let name_text = if name_ranges.is_empty() {
            StyledText::new(rel_path.to_string())
        } else {
            StyledText::new(rel_path.to_string()).with_highlights(name_ranges)
        };
        (name_text, None)
    }
}

fn char_indices_to_byte_ranges(
    slice: &str,
    char_offset: u32,
    matched_indices: &[u32],
    style: HighlightStyle,
) -> Vec<(Range<usize>, HighlightStyle)> {
    if matched_indices.is_empty() || slice.is_empty() {
        return Vec::new();
    }

    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    let mut match_pos = matched_indices.partition_point(|&i| i < char_offset);

    for (local_char_ix, (byte_start, ch)) in slice.char_indices().enumerate() {
        if match_pos >= matched_indices.len() {
            break;
        }
        let global_char_ix = char_offset + local_char_ix as u32;
        while match_pos < matched_indices.len() && matched_indices[match_pos] < global_char_ix {
            match_pos += 1;
        }
        if match_pos < matched_indices.len() && matched_indices[match_pos] == global_char_ix {
            let byte_end = byte_start + ch.len_utf8();
            if let Some((last_range, _)) = out.last_mut()
                && last_range.end == byte_start
            {
                last_range.end = byte_end;
            } else {
                out.push((byte_start..byte_end, style));
            }
            match_pos += 1;
        }
    }

    out
}

fn theme_match_rank(name: &str, mode_name: &str, query_lower: &str) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let lower = name.to_ascii_lowercase();
    if lower == query_lower {
        Some(0)
    } else if lower.starts_with(query_lower) {
        Some(1)
    } else if lower.contains(query_lower) {
        Some(2)
    } else if mode_name.contains(query_lower) {
        Some(3)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{char_indices_to_byte_ranges, theme_match_rank};
    use gpui_kit::HighlightStyle;

    #[test]
    fn ranks_exact_theme_name_ahead_of_prefix_and_substring_matches() {
        let exact = theme_match_rank("Tokyo Night", "dark", "tokyo night").unwrap();
        let prefix = theme_match_rank("Tokyo Night Light", "light", "tokyo night").unwrap();
        let mode_only = theme_match_rank("Nord", "dark", "dark").unwrap();
        assert!(exact < prefix);
        assert!(prefix < mode_only);
        assert!(theme_match_rank("Nord", "dark", "gruvbox").is_none());
    }

    #[test]
    fn converts_unicode_char_indices_into_valid_utf8_byte_ranges() {
        let s = "中文目录/文档.rs";
        // Matches '文'(5) and '档'(6) inside "文档.rs" (char_offset = 5).
        let name = "文档.rs";
        let ranges = char_indices_to_byte_ranges(name, 5, &[5, 6], HighlightStyle::default());
        assert_eq!(ranges.len(), 1);
        assert_eq!(&name[ranges[0].0.clone()], "文档");
        let _ = s;
    }
}
