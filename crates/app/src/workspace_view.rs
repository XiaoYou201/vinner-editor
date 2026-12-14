use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, Theme, TitleBar,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    dock::{
        DockArea, DockAreaState, DockEvent, DockLayout, DockPlacement, DockSkin, DockToggleEvent,
        Panel, PanelId, panel_handle,
    },
    h_flex, input,
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{
    FileIndex, FileIndexOptions, Settings, TabSession, WatchBatch, WatcherConfig, WindowSession,
    WorkspaceWatcher, default_config_dir, settings_path,
};

use crate::actions::{
    About, ActivateNextWindow, ActivatePreviousWindow, CloseTab, CloseWindow, FocusFileTree,
    FocusGitPanel, FocusSearchPanel, GitBlameFile, GitCommit, GitFetch, GitFileHistory,
    GitOpenLog, GitPull, GitPush, GitSwitchBranch, MinimizeWindow, NewWindow, NextTab, OpenFile,
    OpenFolder, OpenSettings, PrevTab, QuickOpen, ReopenWithEncoding, RevealActiveFile, Save,
    SaveWithEncoding, SelectTheme, ToggleGitToolWindow, ToggleMarkdownPreview,
    ToggleMarkdownSplit, ToggleSidebar, ZoomWindow,
};
use crate::git_state::{DiffViewMode, GitController, GitEvent, SyncOp, repo_rel_path};
use crate::panels::{
    CustomTabSpec, EDITOR_TABS_PANEL_NAME, EditorTabsEvent, EditorTabsPanel, FILE_TREE_PANEL_NAME,
    FileTreeEvent, FileTreePanel, GIT_TOOL_WINDOW_PANEL_NAME, GitChangesPanel, GitPanelEvent,
    GitToolTab, GitToolWindow, GitToolWindowEvent, MarkdownViewMode, SearchPanel,
    SearchPanelEvent, TabRestoreTarget, register_dock_panel_instance,
};
use crate::status_bar::{GitBranchStatus, StatusBarView};
use crate::theme;
use crate::workspaces::Workspaces;
use crate::views::{
    BlameView, BlameViewEvent, BranchPickerEvent, BranchPickerModal, DiffSource, DiffView,
    DiffViewEvent, EncodingPickerEvent, EncodingPickerModal, EncodingPickerMode, LogScope,
    LogView, LogViewEvent, PaletteCommand, QuickOpenEvent, QuickOpenModal, ThemePickerEvent,
    ThemePickerModal,
};

const DEFAULT_LEFT_DOCK_WIDTH: Pixels = px(280.);
const DEFAULT_BOTTOM_DOCK_HEIGHT: Pixels = px(300.);
/// Bumped when the dock schema changes so stale persisted layouts fall back to the default.
const DOCK_LAYOUT_VERSION: usize = 2;
const RECENT_PROJECTS_IN_MENU: usize = 10;

const UI_FONT_SIZE_RANGE: (f32, f32) = (12., 22.);
const MONO_FONT_SIZE_RANGE: (f32, f32) = (10., 28.);

/// A setting the title-bar settings menu can change in place.
#[derive(Debug, Clone, Copy)]
enum SettingsChange {
    UiFontSize(f32),
    MonoFontSize(f32),
    ResetFontSizes,
    ToggleHiddenFiles,
    ToggleIgnoredFiles,
    ToggleAutoSave,
}

impl SettingsChange {
    /// Mutates `settings` and returns the settings.toml keys to persist (empty = no change).
    fn apply(self, settings: &mut Settings) -> Vec<(&'static str, toml::Value)> {
        let font = |v: f32| toml::Value::Float(f64::from(v));
        match self {
            SettingsChange::UiFontSize(delta) => {
                let next = (settings.ui_font_size + delta).clamp(UI_FONT_SIZE_RANGE.0, UI_FONT_SIZE_RANGE.1);
                if next == settings.ui_font_size {
                    return Vec::new();
                }
                settings.ui_font_size = next;
                vec![("ui_font_size", font(next))]
            }
            SettingsChange::MonoFontSize(delta) => {
                let next =
                    (settings.mono_font_size + delta).clamp(MONO_FONT_SIZE_RANGE.0, MONO_FONT_SIZE_RANGE.1);
                if next == settings.mono_font_size {
                    return Vec::new();
                }
                settings.mono_font_size = next;
                vec![("mono_font_size", font(next))]
            }
            SettingsChange::ResetFontSizes => {
                let defaults = Settings::default();
                settings.ui_font_size = defaults.ui_font_size;
                settings.mono_font_size = defaults.mono_font_size;
                vec![
                    ("ui_font_size", font(defaults.ui_font_size)),
                    ("mono_font_size", font(defaults.mono_font_size)),
                ]
            }
            SettingsChange::ToggleHiddenFiles => {
                settings.show_hidden_files = !settings.show_hidden_files;
                vec![("show_hidden_files", toml::Value::Boolean(settings.show_hidden_files))]
            }
            SettingsChange::ToggleIgnoredFiles => {
                settings.show_ignored_files = !settings.show_ignored_files;
                vec![("show_ignored_files", toml::Value::Boolean(settings.show_ignored_files))]
            }
            SettingsChange::ToggleAutoSave => {
                settings.auto_save = !settings.auto_save;
                vec![("auto_save", toml::Value::Boolean(settings.auto_save))]
            }
        }
    }
}

const TITLE_BAR_HEIGHT: Pixels = px(40.);
/// macOS centers the 16px-tall traffic lights in a strip of `16 + 2 * y`, so `y = 12`
/// keeps them vertically centered in the 40px title bar.
pub const TRAFFIC_LIGHT_POSITION: Point<Pixels> = point(px(14.), px(12.));
/// Clears the three traffic lights (x = 14 .. ~68) when the window is not fullscreen.
const TITLE_BAR_TRAFFIC_LIGHT_INSET: Pixels = px(84.);

/// Workspace-level events broadcast to subsystems.
#[allow(dead_code)]
pub enum WorkspaceEvent {
    WatchBatch(WatchBatch),
    RootChanged(Option<PathBuf>),
}

/// Optional debug / automation startup actions driven by CLI flags.
#[derive(Debug, Clone, Default)]
pub struct StartupGitConfig {
    pub focus_git_panel: bool,
    pub focus_search_panel: bool,
    pub initial_search_query: Option<String>,
    pub open_diff_path: Option<String>,
    pub open_staged_diff_path: Option<String>,
    pub open_log: bool,
    pub open_blame_path: Option<String>,
    pub open_file_history_path: Option<String>,
    pub open_encoding_picker: bool,
    pub initial_diff_mode: DiffViewMode,
    pub initial_diff_wrap: bool,
    /// Optional Markdown viewing mode applied to the initially active Markdown tab.
    pub initial_markdown_mode: Option<MarkdownViewMode>,
    /// Optional `(repo_rel_path, hunk_index)` staged via `DiffView::stage_hunk` on startup.
    pub debug_stage_hunk: Option<(String, usize)>,
    /// Optional commit message submitted via `GitChangesPanel` after staging completes.
    pub debug_commit_message: Option<String>,
    /// Optional text appended to the active editor tab and saved via `EditorTabsPanel::save_active_tab`.
    pub debug_append_and_save: Option<String>,
}

enum ActiveModal {
    QuickOpen {
        modal: Entity<QuickOpenModal>,
        _sub: Subscription,
    },
    ThemePicker {
        modal: Entity<ThemePickerModal>,
        _sub: Subscription,
    },
    BranchPicker {
        modal: Entity<BranchPickerModal>,
        _sub: Subscription,
    },
    EncodingPicker {
        modal: Entity<EncodingPickerModal>,
        _sub: Subscription,
    },
    /// PyCharm-style "Find in Files" popup hosting the persistent [`SearchPanel`].
    FindInFiles,
}

/// Launch configuration passed into [`WorkspaceView::new`].
pub struct LaunchConfig {
    pub root_dir: Option<PathBuf>,
    pub explicit_open_files: Vec<PathBuf>,
    pub settings: Settings,
    pub settings_warnings: Vec<String>,
    /// Saved tabs and dock layout to restore for this window.
    pub restore: Option<WindowSession>,
    /// Single-file window: just an editor for this file, without file tree, Git, or session.
    pub single_file: Option<PathBuf>,
    pub open_quick_open_on_start: bool,
    pub startup_git: StartupGitConfig,
    pub launch_instant: Instant,
    pub bench_timing: bool,
}

impl LaunchConfig {
    /// A window opened from inside the app (Open Folder in a new window, New Window).
    pub fn new_window(
        root_dir: Option<PathBuf>,
        settings: Settings,
        restore: Option<WindowSession>,
    ) -> Self {
        Self {
            root_dir,
            explicit_open_files: Vec::new(),
            settings,
            settings_warnings: Vec::new(),
            restore,
            single_file: None,
            open_quick_open_on_start: false,
            startup_git: StartupGitConfig::default(),
            launch_instant: Instant::now(),
            bench_timing: false,
        }
    }

    /// A single-file window for `file`.
    pub fn single_file(file: PathBuf, settings: Settings) -> Self {
        Self {
            explicit_open_files: vec![file.clone()],
            single_file: Some(file),
            ..Self::new_window(None, settings, None)
        }
    }

    pub fn window_title(&self) -> String {
        match &self.single_file {
            Some(file) => format!("Vinner Editor — {}", folder_display_name(file)),
            None => window_title(self.root_dir.as_deref()),
        }
    }
}

/// Why a window is asking about unsaved edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseIntent {
    Window,
    Quit,
}

pub fn window_title(root: Option<&Path>) -> String {
    match root {
        Some(root) => format!("Vinner Editor — {}", folder_display_name(root)),
        None => "Vinner Editor".to_string(),
    }
}

pub fn window_options(title: String, bounds: Bounds<Pixels>) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            appears_transparent: true,
            traffic_light_position: Some(TRAFFIC_LIGHT_POSITION),
        }),
        app_owns_titlebar_drag: true,
        window_min_size: Some(size(px(640.), px(400.))),
        ..Default::default()
    }
}

/// Root window view coordinating `DockArea`, `FileTreePanel`, `GitChangesPanel`,
/// `SearchPanel`, `EditorTabsPanel`, `StatusBarView`, `GitController`, background
/// `WorkspaceWatcher` & `FileIndex`, modal palettes (Quick Open / Theme Picker /
/// Branch Picker / Encoding Picker), and `Session`.
pub struct WorkspaceView {
    root_dir: Option<PathBuf>,
    settings: Settings,
    single_file: Option<PathBuf>,
    workspace_gen: u64,

    dock_area: Entity<DockArea>,
    _dock_skin: Rc<DockSkin>,
    file_tree: Entity<FileTreePanel>,
    git_panel: Entity<GitChangesPanel>,
    git_log: Entity<LogView>,
    git_tool_window: Entity<GitToolWindow>,
    search_panel: Entity<SearchPanel>,
    editor_tabs: Entity<EditorTabsPanel>,
    status_bar: Entity<StatusBarView>,
    git: Entity<GitController>,

    file_index: Arc<RwLock<FileIndex>>,
    index_ready: bool,
    watcher: Option<WorkspaceWatcher>,
    _watcher_task: Option<Task<()>>,

    pending_startup_git: Option<StartupGitConfig>,
    pending_debug_commit: Option<String>,

    active_modal: Option<ActiveModal>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    custom_tab_subs: HashMap<SharedString, Subscription>,
}

impl EventEmitter<WorkspaceEvent> for WorkspaceView {}

impl WorkspaceView {
    pub fn new(config: LaunchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let root_dir = config
            .root_dir
            .map(|r| r.canonicalize().unwrap_or(r));
        let settings = config.settings;
        let restore = config.restore;

        let git = cx.new(|cx| {
            GitController::new(
                root_dir.clone(),
                config.startup_git.initial_diff_mode,
                config.startup_git.initial_diff_wrap,
                cx,
            )
        });
        let file_tree = cx.new(|cx| FileTreePanel::new(root_dir.clone(), &settings, cx));
        let git_panel = cx.new(|cx| GitChangesPanel::new(git.clone(), cx));
        let git_log = cx.new(|cx| LogView::new_embedded(git.clone(), cx));
        let initial_git_tab = if config.startup_git.focus_git_panel {
            GitToolTab::Changes
        } else {
            GitToolTab::Log
        };
        let git_tool_window = cx.new(|cx| {
            GitToolWindow::new(
                git.clone(),
                git_panel.clone(),
                git_log.clone(),
                initial_git_tab,
                cx,
            )
        });
        let search_panel = cx.new(|cx| SearchPanel::new(root_dir.clone(), cx));
        let editor_tabs =
            cx.new(|cx| EditorTabsPanel::new(root_dir.clone(), settings.clone(), cx));

        register_dock_panel_instance(cx, FILE_TREE_PANEL_NAME, file_tree.clone());
        register_dock_panel_instance(cx, GIT_TOOL_WINDOW_PANEL_NAME, git_tool_window.clone());
        register_dock_panel_instance(cx, EDITOR_TABS_PANEL_NAME, editor_tabs.clone());

        let (dock_area, dock_skin) =
            DockSkin::dock_area("vinner-workspace", Some(DOCK_LAYOUT_VERSION), window, cx);
        dock_skin.set_toggle_button_visible(false, cx);

        let single_file = config.single_file.is_some();
        if single_file {
            dock_area.update(cx, |area, cx| {
                area.set_center(
                    DockLayout::tabs().panel_view(panel_handle(editor_tabs.clone()), cx),
                    window,
                    cx,
                );
            });
            editor_tabs.update(cx, |tabs, cx| tabs.set_single_file(true, cx));
        } else {
            Self::install_or_restore_dock_layout(
                &dock_area,
                &file_tree,
                &git_tool_window,
                &editor_tabs,
                restore.as_ref().and_then(|r| r.dock_layout.as_ref()),
                window,
                cx,
            );
        }

        let sidebar_open = dock_area.read(cx).is_dock_open(DockPlacement::Left);
        editor_tabs.update(cx, |tabs, cx| tabs.set_sidebar_open(sidebar_open, cx));

        let weak_self = cx.entity().downgrade();
        let weak_for_sidebar = weak_self.clone();
        let weak_for_theme = weak_self.clone();
        let weak_for_branch = weak_self.clone();
        let weak_for_encoding = weak_self.clone();
        let weak_for_blame = weak_self.clone();
        let workspace_name: SharedString = root_dir
            .as_deref()
            .map(folder_display_name)
            .unwrap_or_else(|| "No Folder Open".into());
        let status_bar = cx.new(|cx| {
            let mut bar = StatusBarView::new(
                workspace_name,
                sidebar_open,
                settings.tab_size,
                settings.hard_tabs,
                move |window, cx| {
                    let _ = weak_for_sidebar
                        .update(cx, |this, cx| this.toggle_left_dock(window, cx));
                },
                move |window, cx| {
                    let _ = weak_for_theme
                        .update(cx, |this, cx| this.open_theme_picker(window, cx));
                },
            );
            bar.set_on_branch_click(
                Some(move |window: &mut Window, cx: &mut App| {
                    let _ = weak_for_branch
                        .update(cx, |this, cx| this.open_branch_picker(window, cx));
                }),
                cx,
            );
            bar.set_on_encoding_click(
                Some(move |window: &mut Window, cx: &mut App| {
                    let _ = weak_for_encoding.update(cx, |this, cx| {
                        this.open_encoding_picker(EncodingPickerMode::ChooseAction, window, cx);
                    });
                }),
                cx,
            );
            bar.set_on_blame_click(
                Some(move |window: &mut Window, cx: &mut App| {
                    let _ = weak_for_blame
                        .update(cx, |this, cx| this.open_blame_for_active_file(window, cx));
                }),
                cx,
            );
            if single_file {
                bar.set_show_sidebar_toggle(false, cx);
            }
            bar
        });

        let mut subscriptions = Vec::new();

        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, area, event: &DockEvent, _window, cx| {
                if matches!(event, DockEvent::LayoutChanged) {
                    let open = area.read(cx).is_dock_open(DockPlacement::Left);
                    this.sync_sidebar_open(open, cx);
                    this.schedule_session_save(cx);
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &dock_area,
            window,
            |this, _area, event: &DockToggleEvent, _window, cx| {
                match event.placement() {
                    DockPlacement::Left => this.sync_sidebar_open(event.is_open(), cx),
                    DockPlacement::Bottom => cx.notify(),
                    _ => return,
                }
                this.schedule_session_save(cx);
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &file_tree,
            window,
            |this, _tree, event: &FileTreeEvent, window, cx| match event {
                FileTreeEvent::OpenFile(path) => {
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(path.clone(), None, true, window, cx);
                    });
                }
                FileTreeEvent::OpenFileHistory(path) => {
                    this.open_file_history_for_abs_path(path, window, cx);
                }
                FileTreeEvent::OpenBlameFile(path) => {
                    this.open_blame_for_abs_path(path, window, cx);
                }
                FileTreeEvent::OpenFileRequested => {
                    this.open_file_dialog(window, cx);
                }
                FileTreeEvent::OpenFolderRequested => {
                    this.open_folder_dialog(window, cx);
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &git_panel,
            window,
            |this, _panel, event: &GitPanelEvent, window, cx| match event {
                GitPanelEvent::OpenDiff {
                    path,
                    staged,
                    orig_path,
                } => {
                    let source = if *staged {
                        DiffSource::Staged {
                            path: path.clone(),
                            orig_path: orig_path.clone(),
                        }
                    } else {
                        DiffSource::Unstaged { path: path.clone() }
                    };
                    this.open_diff_tab(source, window, cx);
                }
                GitPanelEvent::OpenFile(path) => {
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(path.clone(), None, true, window, cx);
                    });
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &git_tool_window,
            window,
            |this, _panel, event: &GitToolWindowEvent, window, cx| match event {
                GitToolWindowEvent::OpenBranchPicker => this.open_branch_picker(window, cx),
                GitToolWindowEvent::HideRequested => this.toggle_git_tool_window(window, cx),
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &git_log,
            window,
            |this, _view, event: &LogViewEvent, window, cx| match event {
                LogViewEvent::OpenCommitFileDiff { detail, file } => {
                    this.open_diff_tab(
                        DiffSource::Commit {
                            detail: Box::new(detail.clone()),
                            file: file.clone(),
                        },
                        window,
                        cx,
                    );
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &search_panel,
            window,
            |this, _panel, event: &SearchPanelEvent, window, cx| match event {
                SearchPanelEvent::OpenMatch {
                    path,
                    line_number,
                    byte_start,
                    byte_end,
                } => {
                    if matches!(this.active_modal, Some(ActiveModal::FindInFiles)) {
                        this.dismiss_modal(false, window, cx);
                    }
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file_at_match(
                            path.clone(),
                            *line_number,
                            *byte_start,
                            *byte_end,
                            window,
                            cx,
                        );
                    });
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &git,
            window,
            |this, _git, event: &GitEvent, window, cx| match event {
                GitEvent::StatusUpdated => {
                    this.sync_git_status_to_ui(window, cx);
                }
                GitEvent::IndexOrHeadChanged => {
                    let repo = this.git.read(cx).repo().cloned();
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.on_git_index_changed(repo, cx);
                    });
                }
                GitEvent::WorktreeChanged(_)
                | GitEvent::SyncStateChanged
                | GitEvent::DiffModeChanged(_) => {}
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &editor_tabs,
            window,
            |this, _tabs, event: &EditorTabsEvent, window, cx| match event {
                EditorTabsEvent::ActiveTabChanged(path) => {
                    this.file_tree
                        .update(cx, |tree, cx| tree.reveal_file(path.clone(), cx));
                    this.refresh_status_bar(cx);
                    this.schedule_session_save(cx);
                }
                EditorTabsEvent::StatusChanged => {
                    this.refresh_status_bar(cx);
                    if this.single_file.is_some() {
                        cx.notify();
                    }
                }
                EditorTabsEvent::TabsChanged => {
                    if this.single_file.is_some() && this.editor_tabs.read(cx).tab_count() == 0 {
                        this.close_window_now(window, cx);
                        return;
                    }
                    this.prune_closed_custom_tab_subs(cx);
                    this.refresh_file_git_colors(cx);
                    this.schedule_session_save(cx);
                }
                EditorTabsEvent::UnsavedVcsStateChanged => {
                    this.refresh_file_git_colors(cx);
                }
                EditorTabsEvent::FileSaved(path) => {
                    this.maybe_reload_settings_file(path, window, cx);
                    this.git.update(cx, |git, cx| git.refresh_now(cx));
                    this.schedule_session_save(cx);
                }
                EditorTabsEvent::ToggleSidebarRequested => {
                    this.toggle_left_dock(window, cx);
                }
                EditorTabsEvent::OpenFileRequested => {
                    this.open_file_dialog(window, cx);
                }
                EditorTabsEvent::OpenFolderRequested => {
                    this.open_folder_dialog(window, cx);
                }
                EditorTabsEvent::OpenBlameRequested(path) => {
                    this.open_blame_for_abs_path(path, window, cx);
                }
                EditorTabsEvent::OpenFileHistoryRequested(path) => {
                    this.open_file_history_for_abs_path(path, window, cx);
                }
                EditorTabsEvent::ReopenWithEncodingRequested => {
                    this.open_encoding_picker(EncodingPickerMode::Reopen, window, cx);
                }
                EditorTabsEvent::OpenCommitRequested(oid) => {
                    this.open_git_log_panel(Some(oid.clone()), window, cx);
                }
            },
        ));

        // Keep editor gutter decoration colors synced with live theme switches & hot reloads.
        subscriptions.push(cx.observe_global::<Theme>(|this, cx| {
            this.editor_tabs
                .update(cx, |tabs, cx| tabs.reapply_gutter_theme_colors(cx));
        }));

        // Forward WorkspaceEvents to GitController and SearchPanel.
        let self_entity = cx.entity().clone();
        subscriptions.push(cx.subscribe(&self_entity, |this, _, event: &WorkspaceEvent, cx| {
            match event {
                WorkspaceEvent::WatchBatch(batch) => {
                    this.git.update(cx, |git, cx| git.handle_watch_batch(batch, cx));
                }
                WorkspaceEvent::RootChanged(new_root) => {
                    this.git.update(cx, |git, cx| git.set_root(new_root.clone(), cx));
                    this.search_panel
                        .update(cx, |sp, cx| sp.set_root(new_root.clone(), cx));
                }
            }
        }));

        // Auto-save edited files when the user switches to another window or application.
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                Workspaces::note_activated(window.window_handle(), cx);
                Workspaces::schedule_save(cx);
            } else {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.auto_save_all(window, cx));
            }
        }));
        subscriptions.push(cx.observe_window_bounds(window, |_this, window, cx| {
            Workspaces::note_frame(window.window_handle(), window.window_bounds().get_bounds(), cx);
        }));

        // The window closes once its edits are saved (or discarded); the window itself
        // decides, so the platform close request is always declined here.
        let weak_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let Some(entity) = weak_close.upgrade() else {
                return true;
            };
            entity.update(cx, |this, cx| this.request_close_window(window, cx));
            false
        });

        let index_opts = FileIndexOptions::from_settings(&settings);
        let index_root = root_dir.clone().unwrap_or_default();
        let file_index = Arc::new(RwLock::new(FileIndex::empty(&index_root, index_opts)));
        let index_ready = root_dir.is_none();

        let focus_git_on_start = config.startup_git.focus_git_panel;
        let focus_search_on_start = config.startup_git.focus_search_panel;
        let initial_search_query = config.startup_git.initial_search_query.clone();
        let open_encoding_picker_on_start = config.startup_git.open_encoding_picker;
        let initial_markdown_mode = config.startup_git.initial_markdown_mode;
        let debug_append_and_save = config.startup_git.debug_append_and_save.clone();
        let has_startup_git = config.startup_git.open_diff_path.is_some()
            || config.startup_git.open_staged_diff_path.is_some()
            || config.startup_git.open_log
            || config.startup_git.open_blame_path.is_some()
            || config.startup_git.open_file_history_path.is_some()
            || config.startup_git.debug_stage_hunk.is_some()
            || config.startup_git.debug_commit_message.is_some();

        let mut view = Self {
            root_dir,
            settings,
            single_file: config.single_file,
            workspace_gen: 1,
            dock_area,
            _dock_skin: dock_skin,
            file_tree,
            git_panel,
            git_log,
            git_tool_window,
            search_panel,
            editor_tabs,
            status_bar,
            git,
            file_index,
            index_ready,
            watcher: None,
            _watcher_task: None,
            pending_startup_git: has_startup_git.then_some(config.startup_git),
            pending_debug_commit: None,
            active_modal: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            custom_tab_subs: HashMap::new(),
        };

        if focus_search_on_start {
            view.open_find_in_files(window, cx);
        } else if focus_git_on_start {
            view.focus_git_panel(window, cx);
        }

        if let Some(query) = initial_search_query {
            view.open_find_in_files(window, cx);
            view.search_panel.update(cx, |sp, cx| {
                sp.set_query_and_search(query, window, cx);
            });
        }

        // Start background workspace watcher and Cmd+P file index shortly after initial paint
        // so parallel directory walks do not contend with Metal first-frame submission.
        if view.root_dir.is_some() {
            let startup_gen = view.workspace_gen;
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.workspace_gen != startup_gen || this.root_dir.is_none() {
                        return;
                    }
                    this.start_watcher(window, cx);
                    this.rebuild_file_index_async(cx);
                });
            })
            .detach();
        }

        // Open CLI files, and restore the window's saved tabs asynchronously (the CLI files
        // stay active).
        let has_explicit_files = !config.explicit_open_files.is_empty();
        for (ix, path) in config.explicit_open_files.into_iter().enumerate() {
            let activate = ix == 0;
            view.editor_tabs.update(cx, |tabs, cx| {
                tabs.open_file(path, None, activate, window, cx);
            });
        }
        if let Some(md_mode) = initial_markdown_mode {
            view.editor_tabs.update(cx, |tabs, cx| {
                tabs.set_active_markdown_mode(md_mode, window, cx);
            });
        }
        if let Some(restore) = restore.filter(|r| !r.open_tabs.is_empty()) {
            let active = restore.active_tab.filter(|_| !has_explicit_files);
            view.restore_session_tabs_async(restore.open_tabs, active, window, cx);
        }

        if !config.settings_warnings.is_empty() {
            let summary = config.settings_warnings.join("\n");
            window.push_notification(
                Notification::warning(format!("settings.toml warnings:\n{summary}")),
                cx,
            );
        }

        if config.open_quick_open_on_start {
            view.open_quick_open(window, cx);
        } else if open_encoding_picker_on_start {
            // Defer briefly so any CLI-opened file has finished loading its detected encoding.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.open_encoding_picker(EncodingPickerMode::ChooseAction, window, cx);
                });
            })
            .detach();
        } else if !focus_git_on_start && !focus_search_on_start {
            // Ensure workspace actions (Cmd+P, Cmd+O, Cmd+B, Cmd+Shift+G/F, etc.) work
            // immediately on startup even when no editor tab is open.
            window.focus(&view.focus_handle, cx);
        }

        if let Some(append_text) = debug_append_and_save {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(450))
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.append_and_save_active_tab(&append_text, window, cx);
                    });
                });
            })
            .detach();
        }

        if config.bench_timing {
            let launch_instant = config.launch_instant;
            window.on_next_frame(move |_, _| {
                eprintln!(
                    "BENCH first_frame_ms={:.2}",
                    launch_instant.elapsed().as_secs_f64() * 1000.0
                );
            });
        }

        view
    }

    /// Updates the git branch slot in the bottom status bar.
    pub fn set_git_branch(&mut self, branch: Option<GitBranchStatus>, cx: &mut Context<Self>) {
        self.status_bar
            .update(cx, |bar, cx| bar.set_branch_status(branch, cx));
    }

    /// Opens (or focuses) a custom view such as a `DiffView`, `LogView`, or `BlameView`
    /// as a center tab.
    pub fn open_custom_tab(
        &mut self,
        spec: CustomTabSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.open_custom_tab(spec, window, cx));
    }

    /// Re-colors file-tree and tab names from Git status merged with unsaved editor buffers.
    fn refresh_file_git_colors(&mut self, cx: &mut Context<Self>) {
        let (repo_root, status_snapshot) = {
            let g = self.git.read(cx);
            (
                g.repo().map(|r| r.worktree_root().to_path_buf()),
                g.status().cloned(),
            )
        };
        let unsaved = self.editor_tabs.read(cx).unsaved_vcs_overrides();
        self.file_tree.update(cx, |tree, cx| {
            tree.set_git_status(repo_root.as_deref(), status_snapshot.as_ref(), &unsaved, cx);
        });
        self.editor_tabs.update(cx, |tabs, cx| {
            tabs.set_git_status(repo_root.as_deref(), status_snapshot.as_ref(), cx);
        });
    }

    fn sync_git_status_to_ui(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let branch = self.git.read(cx).branch_status();
        self.set_git_branch(branch, cx);
        self.refresh_file_git_colors(cx);

        let (status_snapshot, is_ready) = {
            let g = self.git.read(cx);
            (g.status().cloned(), g.repo().is_some())
        };

        if is_ready {
            if let Some(startup) = self.pending_startup_git.take() {
                self.run_startup_git_actions(startup, window, cx);
            } else if let Some(msg) = self.pending_debug_commit.clone() {
                let staged_count = status_snapshot
                    .as_ref()
                    .map(|s| s.staged_entries().count())
                    .unwrap_or(0);
                if staged_count > 0 {
                    self.pending_debug_commit = None;
                    self.git_panel.update(cx, |panel, cx| {
                        panel.set_commit_message_and_submit(msg, false, window, cx);
                    });
                }
            }
        }
    }

    fn run_startup_git_actions(
        &mut self,
        startup: StartupGitConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = startup.open_diff_path {
            self.open_diff_tab(DiffSource::Unstaged { path }, window, cx);
        }
        if let Some(path) = startup.open_staged_diff_path {
            let orig_path = self
                .git
                .read(cx)
                .status()
                .and_then(|s| s.entries.iter().find(|e| e.path == path))
                .and_then(|e| e.orig_path.clone());
            self.open_diff_tab(DiffSource::Staged { path, orig_path }, window, cx);
        }
        if startup.open_log {
            self.open_git_log_panel(None, window, cx);
        }
        if let Some(path) = startup.open_file_history_path {
            self.open_log_tab(LogScope::File(path), None, window, cx);
        }
        if let Some(path) = startup.open_blame_path {
            self.open_blame_tab(path, window, cx);
        }
        if let Some((path, hunk_index)) = startup.debug_stage_hunk {
            let diff_view = self.open_diff_tab(DiffSource::Unstaged { path }, window, cx);
            if let Some(msg) = startup.debug_commit_message {
                self.pending_debug_commit = Some(msg);
            }
            diff_view.update(cx, |v, cx| v.stage_hunk(hunk_index, window, cx));
        } else if let Some(msg) = startup.debug_commit_message {
            self.git_panel.update(cx, |panel, cx| {
                panel.set_commit_message_and_submit(msg, false, window, cx);
            });
        }
    }

    fn open_diff_tab(
        &mut self,
        source: DiffSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<DiffView> {
        let id = source.tab_id();
        let title = source.tab_title();
        let subtitle: SharedString = source.path().to_string().into();
        let diff_view = cx.new(|cx| DiffView::new(self.git.clone(), source, cx));
        let sub = cx.subscribe_in(
            &diff_view,
            window,
            |this, _view, event: &DiffViewEvent, window, cx| match event {
                DiffViewEvent::OpenFile(path) => {
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(path.clone(), None, true, window, cx);
                    });
                }
            },
        );
        self.custom_tab_subs.insert(id.clone(), sub);

        let diff_focus = diff_view.read(cx).focus_handle(cx);
        self.open_custom_tab(
            CustomTabSpec {
                id,
                title,
                subtitle: Some(subtitle),
                icon: Some(assets::IconName::FileDiff),
                view: diff_view.clone().into(),
                focus_handle: Some(diff_focus),
            },
            window,
            cx,
        );
        diff_view
    }

    fn open_log_tab(
        &mut self,
        scope: LogScope,
        initial_commit_oid: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = scope.tab_id();
        let already_open = self
            .editor_tabs
            .update(cx, |tabs, cx| tabs.focus_custom_tab(id.as_ref(), window, cx));
        if already_open {
            if let Some(oid) = initial_commit_oid
                && let Some(any_view) = self.editor_tabs.read(cx).get_custom_tab_view(id.as_ref())
                && let Ok(log_entity) = any_view.downcast::<LogView>()
            {
                log_entity.update(cx, |view, cx| view.focus_commit_oid(oid, cx));
            }
            return;
        }

        let title = scope.tab_title();
        let subtitle: SharedString = match &scope {
            LogScope::Repository => "Git History".into(),
            LogScope::File(path) => path.clone().into(),
        };
        let log_view = cx.new(|cx| LogView::new(self.git.clone(), scope, initial_commit_oid, cx));
        let sub = cx.subscribe_in(
            &log_view,
            window,
            |this, _view, event: &LogViewEvent, window, cx| match event {
                LogViewEvent::OpenCommitFileDiff { detail, file } => {
                    this.open_diff_tab(
                        DiffSource::Commit {
                            detail: Box::new(detail.clone()),
                            file: file.clone(),
                        },
                        window,
                        cx,
                    );
                }
            },
        );
        self.custom_tab_subs.insert(id.clone(), sub);

        let log_focus = log_view.read(cx).focus_handle(cx);
        self.open_custom_tab(
            CustomTabSpec {
                id,
                title,
                subtitle: Some(subtitle),
                icon: Some(assets::IconName::GitCommitHorizontal),
                view: log_view.into(),
                focus_handle: Some(log_focus),
            },
            window,
            cx,
        );
    }

    fn open_blame_tab(
        &mut self,
        repo_rel_path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = BlameView::tab_id_for_path(&repo_rel_path);
        let already_open = self
            .editor_tabs
            .update(cx, |tabs, cx| tabs.focus_custom_tab(id.as_ref(), window, cx));
        if already_open {
            return;
        }

        let title = BlameView::tab_title_for_path(&repo_rel_path);
        let subtitle: SharedString = repo_rel_path.clone().into();
        let blame_view = cx.new(|cx| BlameView::new(self.git.clone(), repo_rel_path, cx));
        let sub = cx.subscribe_in(
            &blame_view,
            window,
            |this, _view, event: &BlameViewEvent, window, cx| match event {
                BlameViewEvent::OpenCommit(oid) => {
                    this.open_git_log_panel(Some(oid.clone()), window, cx);
                }
                BlameViewEvent::OpenFile(path) => {
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(path.clone(), None, true, window, cx);
                    });
                }
                BlameViewEvent::OpenFileHistory(rel) => {
                    this.open_log_tab(LogScope::File(rel.clone()), None, window, cx);
                }
            },
        );
        self.custom_tab_subs.insert(id.clone(), sub);

        let blame_focus = blame_view.read(cx).focus_handle(cx);
        self.open_custom_tab(
            CustomTabSpec {
                id,
                title,
                subtitle: Some(subtitle),
                icon: Some(assets::IconName::GitCommitHorizontal),
                view: blame_view.into(),
                focus_handle: Some(blame_focus),
            },
            window,
            cx,
        );
    }

    fn open_blame_for_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_path) = self.editor_tabs.read(cx).active_file_path() else {
            window.push_notification(
                Notification::warning("Open a file tab first to run Git Blame"),
                cx,
            );
            return;
        };
        self.open_blame_for_abs_path(&active_path, window, cx);
    }

    fn open_blame_for_abs_path(&mut self, abs_path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rel) = self
            .git
            .read(cx)
            .repo()
            .and_then(|repo| repo_rel_path(repo, abs_path))
        else {
            window.push_notification(
                Notification::warning("File is not inside an active Git repository"),
                cx,
            );
            return;
        };
        self.open_blame_tab(rel, window, cx);
    }

    fn open_file_history_for_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(active_path) = self.editor_tabs.read(cx).active_file_path() else {
            window.push_notification(
                Notification::warning("Open a file tab first to view Git File History"),
                cx,
            );
            return;
        };
        self.open_file_history_for_abs_path(&active_path, window, cx);
    }

    fn open_file_history_for_abs_path(
        &mut self,
        abs_path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(rel) = self
            .git
            .read(cx)
            .repo()
            .and_then(|repo| repo_rel_path(repo, abs_path))
        else {
            window.push_notification(
                Notification::warning("File is not inside an active Git repository"),
                cx,
            );
            return;
        };
        self.open_log_tab(LogScope::File(rel), None, window, cx);
    }

    fn open_encoding_picker(
        &mut self,
        mode: EncodingPickerMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((current_enc, can_save)) = self.editor_tabs.read(cx).active_encoding_info() else {
            window.push_notification(
                Notification::warning("Open a file tab first to change its encoding"),
                cx,
            );
            return;
        };
        if mode == EncodingPickerMode::Save && !can_save {
            window.push_notification(
                Notification::warning(
                    "Cannot save a read-only, binary, or lossily decoded file with a new encoding; reopen it cleanly first.",
                ),
                cx,
            );
            return;
        }

        self.dismiss_modal(false, window, cx);
        let modal = cx.new(|cx| {
            EncodingPickerModal::new(mode, current_enc, can_save, window, cx)
        });
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &EncodingPickerEvent, window, cx| match event {
                EncodingPickerEvent::Reopen(enc) => {
                    let enc = *enc;
                    this.dismiss_modal(true, window, cx);
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.reopen_active_with_encoding(enc, window, cx);
                    });
                }
                EncodingPickerEvent::Save(enc) => {
                    let enc = *enc;
                    this.dismiss_modal(true, window, cx);
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.save_active_with_encoding(enc, window, cx);
                    });
                }
                EncodingPickerEvent::Dismissed => {
                    this.dismiss_modal(true, window, cx);
                }
            },
        );
        self.active_modal = Some(ActiveModal::EncodingPicker { modal, _sub: sub });
        cx.notify();
    }

    fn open_about_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let version = env!("CARGO_PKG_VERSION");
        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            dialog
                .title("About Vinner Editor")
                .w(px(400.))
                .child(
                    v_flex()
                        .gap_1p5()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("Vinner Editor"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(format!("Version {version}")),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Minimal Rust code editor built with GPUI Kit — file tree, multi-tab editing, diff, global search, and Git."),
                        ),
                )
                .footer(
                    DialogFooter::new().child(
                        Button::new("about-dialog-ok")
                            .primary()
                            .label("OK")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    fn prune_closed_custom_tab_subs(&mut self, cx: &App) {
        let tabs = self.editor_tabs.read(cx);
        self.custom_tab_subs
            .retain(|id, _| tabs.has_custom_tab(id.as_ref()));
    }

    fn open_branch_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.git.read(cx).repo().is_none() {
            window.push_notification(
                Notification::warning("Current folder is not a Git repository"),
                cx,
            );
            return;
        }
        self.dismiss_modal(false, window, cx);
        let modal = cx.new(|cx| BranchPickerModal::new(self.git.clone(), window, cx));
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &BranchPickerEvent, window, cx| match event {
                BranchPickerEvent::Switched(name) => {
                    let name = name.clone();
                    this.dismiss_modal(true, window, cx);
                    window.push_notification(
                        Notification::success(format!("Switched to branch \"{name}\"")),
                        cx,
                    );
                }
                BranchPickerEvent::Dismissed => {
                    this.dismiss_modal(true, window, cx);
                }
            },
        );
        self.active_modal = Some(ActiveModal::BranchPicker { modal, _sub: sub });
        cx.notify();
    }

    fn focus_file_tree_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_area.read(cx).is_dock_open(DockPlacement::Left) {
            self.toggle_left_dock(window, cx);
        }
        let panel_id = PanelId::from(self.file_tree.entity_id());
        self.dock_area
            .update(cx, |area, cx| area.select_panel(panel_id, window, cx));
        self.file_tree
            .update(cx, |tree, cx| tree.focus_tree(window, cx));
    }

    fn ensure_git_tool_window_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.dock_area.read(cx).is_dock_open(DockPlacement::Bottom) {
            self.dock_area.update(cx, |area, cx| {
                area.toggle_dock(DockPlacement::Bottom, window, cx);
            });
            self.schedule_session_save(cx);
            cx.notify();
        }
    }

    /// Shows the "Changes" tab of the bottom Git tool window.
    fn focus_git_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_git_tool_window_open(window, cx);
        self.git_tool_window
            .update(cx, |tw, cx| tw.show_tab(GitToolTab::Changes, window, cx));
    }

    /// Shows the "Log" tab of the bottom Git tool window, optionally focusing a commit.
    fn open_git_log_panel(
        &mut self,
        commit_oid: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_git_tool_window_open(window, cx);
        self.git_tool_window
            .update(cx, |tw, cx| tw.show_tab(GitToolTab::Log, window, cx));
        if let Some(oid) = commit_oid {
            self.git_log
                .update(cx, |log, cx| log.focus_commit_oid(oid, cx));
        }
    }

    fn toggle_git_tool_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock_area.update(cx, |area, cx| {
            area.toggle_dock(DockPlacement::Bottom, window, cx);
        });
        if self.dock_area.read(cx).is_dock_open(DockPlacement::Bottom) {
            let tab = self.git_tool_window.read(cx).active_tab();
            self.git_tool_window
                .update(cx, |tw, cx| tw.show_tab(tab, window, cx));
        } else {
            self.editor_tabs
                .update(cx, |tabs, cx| tabs.focus_active_editor(window, cx));
        }
        self.schedule_session_save(cx);
        cx.notify();
    }

    fn open_find_in_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.active_modal, Some(ActiveModal::FindInFiles)) {
            self.dismiss_modal(false, window, cx);
            self.active_modal = Some(ActiveModal::FindInFiles);
            cx.notify();
        }
        self.search_panel
            .update(cx, |panel, cx| panel.focus_query(window, cx));
    }

    fn render_find_in_files(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let toolbar_buttons = self
            .search_panel
            .update(cx, |panel, cx| panel.toolbar_buttons(window, cx))
            .unwrap_or_default();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;

        div()
            .id("find-in-files-backdrop")
            .absolute()
            .inset_0()
            .bg(theme.overlay)
            .occlude()
            .flex()
            .justify_center()
            .items_start()
            .pt(px(64.))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.dismiss_modal(true, window, cx)),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    this.dismiss_modal(true, window, cx);
                }
            }))
            .child(
                v_flex()
                    .id("find-in-files-surface")
                    .w(px(860.))
                    .max_w(relative(0.92))
                    .h(relative(0.72))
                    .bg(theme.popover)
                    .text_color(theme.popover_foreground)
                    .border_1()
                    .border_color(border)
                    .rounded(theme.radius_lg)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .h(px(36.))
                            .flex_shrink_0()
                            .px_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border)
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(assets::IconName::TextSearch).small())
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("Find in Files"),
                                    )
                                    .child(div().text_xs().text_color(muted).child("⌘⇧F · Esc to close")),
                            )
                            .child(
                                h_flex().items_center().gap_0p5().children(
                                    toolbar_buttons
                                        .into_iter()
                                        .map(|button| button.small().ghost().tab_stop(false)),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(self.search_panel.clone()),
                    ),
            )
            .into_any_element()
    }

    fn install_or_restore_dock_layout(
        dock_area: &Entity<DockArea>,
        file_tree: &Entity<FileTreePanel>,
        git_tool_window: &Entity<GitToolWindow>,
        editor_tabs: &Entity<EditorTabsPanel>,
        saved_layout: Option<&serde_json::Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut restored = false;
        if let Some(raw) = saved_layout
            && let Ok(state) = serde_json::from_value::<DockAreaState>(raw.clone())
        {
            let load_ok = dock_area
                .update(cx, |area, cx| area.load(state, window, cx))
                .is_ok();
            if load_ok {
                let area = dock_area.read(cx);
                let has_tree = area
                    .panel(PanelId::from(file_tree.entity_id()))
                    .is_some();
                let has_editor = area
                    .panel(PanelId::from(editor_tabs.entity_id()))
                    .is_some();
                let has_git = area
                    .panel(PanelId::from(git_tool_window.entity_id()))
                    .is_some();
                if has_tree && has_editor && has_git {
                    restored = true;
                }
            }
        }

        if !restored {
            dock_area.update(cx, |area, cx| {
                area.set_center(
                    DockLayout::tabs().panel_view(panel_handle(editor_tabs.clone()), cx),
                    window,
                    cx,
                );
                area.set_dock(
                    DockPlacement::Left,
                    DockLayout::tabs().panel_view(panel_handle(file_tree.clone()), cx),
                    window,
                    cx,
                );
                area.set_dock_size(DockPlacement::Left, DEFAULT_LEFT_DOCK_WIDTH, window, cx);
                area.set_dock(
                    DockPlacement::Bottom,
                    DockLayout::tabs().panel_view(panel_handle(git_tool_window.clone()), cx),
                    window,
                    cx,
                );
                area.set_dock_size(DockPlacement::Bottom, DEFAULT_BOTTOM_DOCK_HEIGHT, window, cx);
            });
        }
    }

    fn restore_session_tabs_async(
        &mut self,
        saved_tabs: Vec<TabSession>,
        saved_active: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let generation = self.workspace_gen;
        cx.spawn_in(window, async move |this, cx| {
            // Check file existence off the UI thread before creating tabs.
            let existing: Vec<TabSession> = cx
                .background_spawn(async move {
                    saved_tabs
                        .into_iter()
                        .filter(|tab| tab.path.is_file())
                        .collect()
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                if this.workspace_gen != generation || existing.is_empty() {
                    return;
                }
                let active_canonical = saved_active
                    .as_ref()
                    .map(|p| p.canonicalize().unwrap_or_else(|_| p.clone()));

                let mut activated_any = false;
                for tab in existing {
                    let tab_canon = tab.path.canonicalize().unwrap_or_else(|_| tab.path.clone());
                    let is_active = active_canonical.as_ref() == Some(&tab_canon);
                    if is_active {
                        activated_any = true;
                    }
                    let restore = TabRestoreTarget {
                        cursor_line: tab.cursor_line,
                        cursor_col: tab.cursor_col,
                        scroll_x: tab.scroll_x,
                        scroll_y: tab.scroll_y,
                    };
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(tab.path, Some(restore), is_active, window, cx);
                    });
                }

                if !activated_any {
                    this.editor_tabs
                        .update(cx, |tabs, cx| tabs.focus_active_editor(window, cx));
                }
            });
        })
        .detach();
    }

    fn start_watcher(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Drop previous watcher on a background thread so joining its thread never blocks UI.
        if let Some(old_watcher) = self.watcher.take() {
            cx.background_spawn(async move {
                drop(old_watcher);
            })
            .detach();
        }
        self._watcher_task = None;

        let Some(root) = self.root_dir.clone() else {
            return;
        };
        let watcher_cfg = WatcherConfig::from_settings(&self.settings);
        let generation = self.workspace_gen;
        let (tx, rx) = async_channel::bounded::<WatchBatch>(64);

        let task = cx.spawn_in(window, async move |this, cx| {
            let started = cx
                .background_spawn(async move {
                    WorkspaceWatcher::start(&root, watcher_cfg, move |batch| {
                        let _ = tx.try_send(batch);
                    })
                })
                .await;

            match started {
                Ok(watcher) => {
                    let keep_going = this
                        .update(cx, |this, _cx| {
                            if this.workspace_gen != generation {
                                false
                            } else {
                                this.watcher = Some(watcher);
                                true
                            }
                        })
                        .unwrap_or(false);
                    if !keep_going {
                        return;
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start workspace file watcher");
                    return;
                }
            }

            while let Ok(batch) = rx.recv().await {
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        if this.workspace_gen != generation {
                            return false;
                        }
                        this.handle_watch_batch(batch, window, cx);
                        true
                    })
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        });

        self._watcher_task = Some(task);
    }

    fn handle_watch_batch(
        &mut self,
        batch: WatchBatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.file_tree
            .update(cx, |tree, cx| tree.apply_watch_batch(&batch, cx));
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.handle_watch_batch(&batch, window, cx));

        if let Some(root) = self.root_dir.clone() {
            // Update FileIndex incrementally in the background without blocking readers on rebuilds.
            let index_arc = self.file_index.clone();
            let opts = FileIndexOptions::from_settings(&self.settings);
            let batch_for_index = batch.clone();
            let generation = self.workspace_gen;

            cx.spawn(async move |this, cx| {
                let changed = cx
                    .background_spawn(async move {
                        let ignore_changed = batch_for_index.worktree.iter().any(|c| {
                            matches!(
                                c.rel_path.file_name().and_then(|n| n.to_str()),
                                Some(".gitignore" | ".ignore")
                            )
                        }) || batch_for_index
                            .git_meta
                            .iter()
                            .any(|g| g.rel_path == Path::new(".git/info/exclude"));

                        if batch_for_index.needs_rescan || ignore_changed {
                            let rebuilt = FileIndex::build(&root, opts);
                            let mut guard = index_arc.write().unwrap_or_else(|e| e.into_inner());
                            *guard = rebuilt;
                            true
                        } else {
                            let mut guard = index_arc.write().unwrap_or_else(|e| e.into_inner());
                            let stats = guard.apply_watch_batch(&batch_for_index);
                            stats.rebuilt || stats.added > 0 || stats.removed > 0
                        }
                    })
                    .await;

                if changed {
                    let _ = this.update(cx, |this, cx| {
                        if this.workspace_gen != generation {
                            return;
                        }
                        if let Some(ActiveModal::QuickOpen { modal, .. }) = &this.active_modal {
                            modal.update(cx, |m, cx| m.refresh_matches(cx));
                        }
                    });
                }
            })
            .detach();
        }

        cx.emit(WorkspaceEvent::WatchBatch(batch));
    }

    fn rebuild_file_index_async(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root_dir.clone() else {
            self.index_ready = true;
            return;
        };
        self.index_ready = false;
        let opts = FileIndexOptions::from_settings(&self.settings);
        let index_arc = self.file_index.clone();
        let generation = self.workspace_gen;

        cx.spawn(async move |this, cx| {
            let built = cx
                .background_spawn(async move { FileIndex::build(&root, opts) })
                .await;

            {
                let mut guard = index_arc.write().unwrap_or_else(|e| e.into_inner());
                *guard = built;
            }

            let _ = this.update(cx, |this, cx| {
                if this.workspace_gen != generation {
                    return;
                }
                this.index_ready = true;
                if let Some(ActiveModal::QuickOpen { modal, .. }) = &this.active_modal {
                    modal.update(cx, |m, cx| m.set_index_ready(true, cx));
                }
            });
        })
        .detach();
    }

    fn toggle_left_dock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock_area.update(cx, |area, cx| {
            area.toggle_dock(DockPlacement::Left, window, cx);
        });
        let open = self.dock_area.read(cx).is_dock_open(DockPlacement::Left);
        self.sync_sidebar_open(open, cx);
        self.schedule_session_save(cx);
    }

    fn sync_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.status_bar
            .update(cx, |bar, cx| bar.set_sidebar_open(open, cx));
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.set_sidebar_open(open, cx));
    }

    fn refresh_status_bar(&mut self, cx: &mut Context<Self>) {
        let status = self.editor_tabs.read(cx).active_tab_status(cx);
        self.status_bar
            .update(cx, |bar, cx| bar.set_tab_status(status, cx));
    }

    fn open_quick_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_modal(false, window, cx);
        let modal = cx.new(|cx| {
            QuickOpenModal::new(self.file_index.clone(), self.index_ready, window, cx)
        });
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &QuickOpenEvent, window, cx| match event {
                QuickOpenEvent::OpenFile(path) => {
                    let path = path.clone();
                    this.dismiss_modal(false, window, cx);
                    this.editor_tabs.update(cx, |tabs, cx| {
                        tabs.open_file(path, None, true, window, cx);
                    });
                }
                QuickOpenEvent::RunCommand(cmd) => {
                    let cmd = *cmd;
                    this.dismiss_modal(false, window, cx);
                    this.run_palette_command(cmd, window, cx);
                }
                QuickOpenEvent::Dismiss => {
                    this.dismiss_modal(true, window, cx);
                }
            },
        );
        self.active_modal = Some(ActiveModal::QuickOpen { modal, _sub: sub });
        cx.notify();
    }

    fn open_theme_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_modal(false, window, cx);
        let modal = cx.new(|cx| ThemePickerModal::new(self.settings.clone(), window, cx));
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &ThemePickerEvent, window, cx| match event {
                ThemePickerEvent::Selected(theme_name) => {
                    let chosen = theme_name.clone();
                    this.dismiss_modal(true, window, cx);
                    this.select_and_persist_theme(chosen, window, cx);
                }
                ThemePickerEvent::Dismissed => {
                    // Revert any live preview back to the active saved theme.
                    theme::apply_settings_theme(&this.settings, cx);
                    this.dismiss_modal(true, window, cx);
                }
            },
        );
        self.active_modal = Some(ActiveModal::ThemePicker { modal, _sub: sub });
        cx.notify();
    }

    fn dismiss_modal(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_modal.take().is_some() {
            if restore_focus {
                self.editor_tabs
                    .update(cx, |tabs, cx| tabs.focus_active_editor(window, cx));
            }
            cx.notify();
        }
    }

    fn run_palette_command(
        &mut self,
        cmd: PaletteCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            PaletteCommand::SelectTheme => self.open_theme_picker(window, cx),
            PaletteCommand::OpenSettings => self.open_settings_file(window, cx),
            PaletteCommand::OpenFile => self.open_file_dialog(window, cx),
            PaletteCommand::OpenFolder => self.open_folder_dialog(window, cx),
            PaletteCommand::ToggleSidebar => self.toggle_left_dock(window, cx),
            PaletteCommand::RevealActiveFile => self.reveal_active_file(window, cx),
            PaletteCommand::FocusSearchPanel => self.open_find_in_files(window, cx),
            PaletteCommand::FocusGitPanel => self.focus_git_panel(window, cx),
            PaletteCommand::GitOpenLog => self.open_git_log_panel(None, window, cx),
            PaletteCommand::GitFileHistory => self.open_file_history_for_active_file(window, cx),
            PaletteCommand::GitBlameFile => self.open_blame_for_active_file(window, cx),
            PaletteCommand::GitCommit => {
                self.focus_git_panel(window, cx);
                self.git_panel
                    .update(cx, |panel, cx| panel.focus_commit_box(window, cx));
            }
            PaletteCommand::GitSwitchBranch => self.open_branch_picker(window, cx),
            PaletteCommand::GitStageAll => {
                self.git_panel
                    .update(cx, |panel, cx| panel.stage_all(window, cx));
            }
            PaletteCommand::GitFetch => {
                self.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Fetch, None, window, cx));
            }
            PaletteCommand::GitPull => {
                self.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Pull, None, window, cx));
            }
            PaletteCommand::GitPush => {
                self.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Push, None, window, cx));
            }
            PaletteCommand::ReopenWithEncoding => {
                self.open_encoding_picker(EncodingPickerMode::Reopen, window, cx);
            }
            PaletteCommand::SaveWithEncoding => {
                self.open_encoding_picker(EncodingPickerMode::Save, window, cx);
            }
            PaletteCommand::MarkdownTogglePreview => {
                self.editor_tabs
                    .update(cx, |tabs, cx| tabs.toggle_active_markdown_preview(window, cx));
            }
            PaletteCommand::MarkdownToggleSplit => {
                self.editor_tabs
                    .update(cx, |tabs, cx| tabs.toggle_active_markdown_split(window, cx));
            }
            PaletteCommand::MarkdownShowSource => {
                self.editor_tabs.update(cx, |tabs, cx| {
                    tabs.set_active_markdown_mode(MarkdownViewMode::Source, window, cx);
                });
            }
        }
    }

    fn select_and_persist_theme(
        &mut self,
        theme_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.settings.theme = theme_name.clone();
        theme::apply_settings_theme(&self.settings, cx);

        cx.spawn_in(window, async move |_this, cx| {
            let theme_for_bg = theme_name.clone();
            let res = cx
                .background_spawn(async move {
                    theme::persist_theme_to_settings_file(&theme_for_bg)
                })
                .await;
            if let Err(err) = res {
                let _ = cx.update(|window, cx| {
                    window.push_notification(
                        Notification::warning(format!(
                            "Applied theme \"{theme_name}\", but failed to save settings.toml: {err}"
                        )),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn open_settings_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config_dir) = default_config_dir() else {
            window.push_notification(
                Notification::error("Could not determine home directory for settings.toml"),
                cx,
            );
            return;
        };
        let path = settings_path(&config_dir);

        // Ensure default settings file exists off the UI thread before opening.
        cx.spawn_in(window, async move |this, cx| {
            let path_for_bg = path.clone();
            cx.background_spawn(async move {
                if !path_for_bg.exists() {
                    let _ = Settings::load();
                }
            })
            .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.editor_tabs.update(cx, |tabs, cx| {
                    tabs.open_file(path, None, true, window, cx);
                });
            });
        })
        .detach();
    }

    fn maybe_reload_settings_file(
        &mut self,
        saved_path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(config_dir) = default_config_dir() else {
            return;
        };
        let cfg_path = settings_path(&config_dir);
        let cfg_canon = cfg_path.canonicalize().unwrap_or(cfg_path);
        if saved_path != cfg_canon {
            return;
        }

        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx.background_spawn(async move { Settings::load() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.apply_updated_settings(loaded.settings, loaded.warnings, true, window, cx);
                Workspaces::broadcast_settings(window.window_handle(), this.settings.clone(), cx);
            });
        })
        .detach();
    }

    /// Applies a settings change made from the title-bar settings menu immediately and writes
    /// the changed keys back to settings.toml (comments and other keys are preserved).
    fn change_setting(&mut self, change: SettingsChange, window: &mut Window, cx: &mut Context<Self>) {
        let mut next = self.settings.clone();
        let values = change.apply(&mut next);
        if values.is_empty() {
            return;
        }
        self.apply_updated_settings(next, Vec::new(), false, window, cx);
        Workspaces::broadcast_settings(window.window_handle(), self.settings.clone(), cx);
        cx.spawn_in(window, async move |_this, cx| {
            let res = cx
                .background_spawn(async move { theme::persist_settings_values(&values) })
                .await;
            if let Err(err) = res {
                let _ = cx.update(|window, cx| {
                    window.push_notification(
                        Notification::warning(format!(
                            "Applied the setting, but failed to save settings.toml: {err}"
                        )),
                        cx,
                    );
                });
            }
        })
        .detach();
    }

    fn apply_updated_settings(
        &mut self,
        new_settings: Settings,
        warnings: Vec<String>,
        announce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ignore_changed = self.settings.show_hidden_files != new_settings.show_hidden_files
            || self.settings.show_ignored_files != new_settings.show_ignored_files
            || self.settings.extra_ignore_globs != new_settings.extra_ignore_globs;

        self.settings = new_settings.clone();
        theme::apply_settings_theme(&self.settings, cx);
        self.file_tree
            .update(cx, |tree, cx| tree.apply_settings(&self.settings, cx));
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.apply_settings(self.settings.clone(), cx));
        self.status_bar.update(cx, |bar, cx| {
            bar.set_indentation(self.settings.tab_size, self.settings.hard_tabs, cx);
        });

        if ignore_changed && self.root_dir.is_some() {
            self.start_watcher(window, cx);
            self.rebuild_file_index_async(cx);
        }

        if !warnings.is_empty() {
            window.push_notification(
                Notification::warning(format!("settings.toml warnings:\n{}", warnings.join("\n"))),
                cx,
            );
        } else if announce {
            window.push_notification(Notification::info("Settings reloaded"), cx);
        }
        cx.notify();
    }

    fn open_file_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open File".into()),
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let files: Vec<PathBuf> = paths.into_iter().filter(|p| !p.is_dir()).collect();
            if files.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_chosen_files(files, window, cx);
            });
        })
        .detach();
    }

    fn open_chosen_files(
        &mut self,
        files: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.single_file.is_some() {
            // Single-file windows hide the tab strip; delegate to Workspaces so each file opens
            // in its own single-file window (or activates an existing matching window/project).
            cx.defer(move |cx| Workspaces::open_paths(files, cx));
            return;
        }
        let last_ix = files.len().saturating_sub(1);
        for (ix, path) in files.into_iter().enumerate() {
            let activate = ix == last_ix;
            self.editor_tabs.update(cx, |tabs, cx| {
                tabs.open_file(path, None, activate, window, cx);
            });
        }
    }

    fn open_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Folder".into()),
        });

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = receiver.await else {
                return;
            };
            let Some(new_root) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.open_folder(new_root, window, cx);
            });
        })
        .detach();
    }

    /// Opens `folder`: focuses the window already showing it, uses this window if it has no
    /// folder yet, and otherwise asks whether to replace this window's folder or open a new
    /// window (as PyCharm does).
    fn open_folder(&mut self, folder: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let root = folder.canonicalize().unwrap_or(folder);
        if self.root_dir.as_deref() == Some(root.as_path()) {
            return;
        }
        if let Some(existing) = Workspaces::window_for_root(&root, cx) {
            Workspaces::activate(existing, cx);
            return;
        }
        if self.single_file.is_some() {
            let settings = self.settings.clone();
            cx.defer(move |cx| Workspaces::open_new_window(Some(root), settings, cx));
            return;
        }
        if self.root_dir.is_none() {
            self.request_switch_workspace_root(root, window, cx);
            return;
        }

        let weak = cx.entity().downgrade();
        let settings = self.settings.clone();
        let name = folder_display_name(&root);
        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let weak_this = weak.clone();
            let root_this = root.clone();
            let root_new = root.clone();
            let settings = settings.clone();
            dialog
                .title("Open Folder")
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(format!("Where would you like to open “{name}”?"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child(root.display().to_string()),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("open-folder-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("open-folder-this-window")
                                .label("This Window")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak_this.update(cx, |this, cx| {
                                        this.request_switch_workspace_root(
                                            root_this.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .child(
                            Button::new("open-folder-new-window")
                                .primary()
                                .label("New Window")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let root = root_new.clone();
                                    let settings = settings.clone();
                                    cx.defer(move |cx| {
                                        Workspaces::open_new_window(Some(root), settings, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn open_empty_window(&mut self, cx: &mut Context<Self>) {
        let settings = self.settings.clone();
        cx.defer(move |cx| Workspaces::open_new_window(None, settings, cx));
    }

    fn request_switch_workspace_root(
        &mut self,
        new_root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dirty_count = self.editor_tabs.read(cx).dirty_file_count();
        if dirty_count == 0 {
            self.switch_workspace_root(new_root, window, cx);
            return;
        }

        let weak = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let weak = weak.clone();
            let new_root = new_root.clone();
            dialog
                .title("Switch Workspace Folder?")
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(format!(
                            "You have unsaved changes in {dirty_count} file(s)."
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Opening another folder will close current tabs and discard unsaved edits."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("switch-folder-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("switch-folder-confirm")
                                .danger()
                                .label("Discard & Open Folder")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak.update(cx, |this, cx| {
                                        this.switch_workspace_root(new_root.clone(), window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn switch_workspace_root(
        &mut self,
        new_root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = new_root.canonicalize().unwrap_or(new_root);
        self.workspace_gen = self.workspace_gen.wrapping_add(1);
        self.root_dir = Some(canonical.clone());
        Workspaces::record_root(window.window_handle(), &canonical, cx);

        let folder_name = folder_display_name(&canonical);
        window.set_window_title(&format!("Vinner Editor — {folder_name}"));

        self.dismiss_modal(false, window, cx);
        self.custom_tab_subs.clear();
        self.editor_tabs.update(cx, |tabs, cx| {
            tabs.close_all_tabs(cx);
            tabs.set_workspace_root(Some(canonical.clone()), cx);
        });
        self.file_tree.update(cx, |tree, cx| {
            tree.set_root(canonical.clone(), &self.settings, cx);
        });
        self.status_bar.update(cx, |bar, cx| {
            bar.set_workspace_name(folder_name, cx);
            bar.set_tab_status(None, cx);
            bar.set_branch_status(None, cx);
        });

        self.start_watcher(window, cx);
        self.rebuild_file_index_async(cx);
        self.schedule_session_save(cx);
        cx.emit(WorkspaceEvent::RootChanged(Some(canonical)));
        cx.notify();
    }

    fn reveal_active_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_file_tree_panel(window, cx);
        let active = self.editor_tabs.read(cx).active_file_path();
        self.file_tree.update(cx, |tree, cx| {
            tree.reveal_file(active, cx);
        });
    }

    /// Saved state of this window (tabs and dock layout), if it shows a folder.
    pub fn window_session(&self, cx: &App) -> Option<WindowSession> {
        let root = self.root_dir.clone()?;
        let (open_tabs, active_tab) = self.editor_tabs.read(cx).collect_tab_sessions(cx);
        let dock_state = self.dock_area.read(cx).dump(cx);
        Some(WindowSession {
            root,
            open_tabs,
            active_tab,
            dock_layout: serde_json::to_value(&dock_state).ok(),
            bounds: None,
        })
    }

    fn schedule_session_save(&mut self, cx: &mut Context<Self>) {
        Workspaces::schedule_save(cx);
    }

    /// Opens `path` as the active tab in this window and focuses it.
    pub fn open_file_in_tab(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.open_file(path, None, true, window, cx));
    }

    pub fn dirty_file_count(&self, cx: &App) -> usize {
        self.editor_tabs.read(cx).dirty_file_count()
    }

    pub fn auto_save_enabled(&self, cx: &App) -> bool {
        self.editor_tabs.read(cx).auto_save_enabled()
    }

    pub fn save_in_progress(&self, cx: &App) -> bool {
        self.editor_tabs.read(cx).save_in_progress()
    }

    pub fn auto_save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor_tabs
            .update(cx, |tabs, cx| tabs.auto_save_all(window, cx));
    }

    pub fn apply_settings_from_other_window(
        &mut self,
        settings: Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_updated_settings(settings, Vec::new(), false, window, cx);
    }
}

impl Focusable for WorkspaceView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;

        let modal_el: Option<AnyElement> = match &self.active_modal {
            Some(ActiveModal::QuickOpen { modal, .. }) => Some(modal.clone().into_any_element()),
            Some(ActiveModal::ThemePicker { modal, .. }) => Some(modal.clone().into_any_element()),
            Some(ActiveModal::BranchPicker { modal, .. }) => Some(modal.clone().into_any_element()),
            Some(ActiveModal::EncodingPicker { modal, .. }) => {
                Some(modal.clone().into_any_element())
            }
            Some(ActiveModal::FindInFiles) => Some(self.render_find_in_files(window, cx)),
            None => None,
        };

        div()
            .id("vinner-workspace-root")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .bg(bg)
            .text_color(fg)
            // The rem base is gpui-kit's 16px design size; unsized workspace text reads at 14px.
            .text_sm()
            .on_action(cx.listener(|this, _: &About, window, cx| {
                this.open_about_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewWindow, _window, cx| {
                this.open_empty_window(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.request_close_window(window, cx);
            }))
            .on_action(cx.listener(|_this, _: &ActivateNextWindow, _window, cx| {
                Workspaces::activate_adjacent(true, cx);
            }))
            .on_action(cx.listener(|_this, _: &ActivatePreviousWindow, _window, cx| {
                Workspaces::activate_adjacent(false, cx);
            }))
            .on_action(cx.listener(|_this, _: &MinimizeWindow, window, _cx| {
                window.minimize_window();
            }))
            .on_action(cx.listener(|_this, _: &ZoomWindow, window, _cx| {
                window.zoom_window();
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                if this.single_file.is_none() {
                    this.toggle_left_dock(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Save, window, cx| {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.save_active_tab(window, cx));
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if this.active_modal.is_some() {
                    this.dismiss_modal(true, window, cx);
                    return;
                }
                if this.single_file.is_some() {
                    this.request_close_window(window, cx);
                    return;
                }
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.request_close_active_tab(window, cx));
            }))
            .on_action(cx.listener(|this, _: &QuickOpen, window, cx| {
                if matches!(this.active_modal, Some(ActiveModal::QuickOpen { .. })) {
                    this.dismiss_modal(true, window, cx);
                } else {
                    this.open_quick_open(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &SelectTheme, window, cx| {
                if matches!(this.active_modal, Some(ActiveModal::ThemePicker { .. })) {
                    theme::apply_settings_theme(&this.settings, cx);
                    this.dismiss_modal(true, window, cx);
                } else {
                    this.open_theme_picker(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenFile, window, cx| {
                this.open_file_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenFolder, window, cx| {
                this.open_folder_dialog(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings_file(window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.select_next_tab(window, cx));
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.select_prev_tab(window, cx));
            }))
            .on_action(cx.listener(|this, _: &FocusFileTree, window, cx| {
                if this.single_file.is_none() {
                    this.focus_file_tree_panel(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusGitPanel, window, cx| {
                if this.single_file.is_none() {
                    this.focus_git_panel(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearchPanel, window, cx| {
                this.open_find_in_files(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleGitToolWindow, window, cx| {
                if this.single_file.is_none() {
                    this.toggle_git_tool_window(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RevealActiveFile, window, cx| {
                if this.single_file.is_none() {
                    this.reveal_active_file(window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &GitCommit, window, cx| {
                this.focus_git_panel(window, cx);
                this.git_panel
                    .update(cx, |panel, cx| panel.focus_commit_box(window, cx));
            }))
            .on_action(cx.listener(|this, _: &GitFetch, window, cx| {
                this.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Fetch, None, window, cx));
            }))
            .on_action(cx.listener(|this, _: &GitPull, window, cx| {
                this.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Pull, None, window, cx));
            }))
            .on_action(cx.listener(|this, _: &GitPush, window, cx| {
                this.git
                    .update(cx, |g, cx| g.start_sync(SyncOp::Push, None, window, cx));
            }))
            .on_action(cx.listener(|this, _: &GitSwitchBranch, window, cx| {
                this.open_branch_picker(window, cx);
            }))
            .on_action(cx.listener(|this, _: &GitOpenLog, window, cx| {
                this.open_git_log_panel(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &GitFileHistory, window, cx| {
                this.open_file_history_for_active_file(window, cx);
            }))
            .on_action(cx.listener(|this, _: &GitBlameFile, window, cx| {
                this.open_blame_for_active_file(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ReopenWithEncoding, window, cx| {
                this.open_encoding_picker(EncodingPickerMode::Reopen, window, cx);
            }))
            .on_action(cx.listener(|this, _: &SaveWithEncoding, window, cx| {
                this.open_encoding_picker(EncodingPickerMode::Save, window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleMarkdownPreview, window, cx| {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.toggle_active_markdown_preview(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleMarkdownSplit, window, cx| {
                this.editor_tabs
                    .update(cx, |tabs, cx| tabs.toggle_active_markdown_split(window, cx));
            }))
            // Fallbacks so Edit -> Find / Replace work even if focus is outside the editor.
            .on_action(cx.listener(|this, _: &input::Search, window, cx| {
                this.editor_tabs.update(cx, |tabs, cx| {
                    tabs.dispatch_to_active_editor(Box::new(input::Search), window, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &input::Replace, window, cx| {
                this.editor_tabs.update(cx, |tabs, cx| {
                    tabs.dispatch_to_active_editor(Box::new(input::Replace), window, cx);
                });
            }))
            .child(
                v_flex()
                    .size_full()
                    .child(self.render_title_bar(window, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(self.dock_area.clone()),
                    )
                    .child(self.status_bar.clone()),
            )
            .children(modal_el)
    }
}

impl WorkspaceView {
    /// Closes this window once its edited files are saved (auto-save on) or the user agrees
    /// to discard them.
    fn request_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty_count = self.dirty_file_count(cx);
        if dirty_count == 0 {
            self.close_window_now(window, cx);
        } else if self.auto_save_enabled(cx) {
            self.save_all_then_close_window(window, cx);
        } else {
            let weak = cx.entity().downgrade();
            open_unsaved_changes_dialog(weak, dirty_count, CloseIntent::Window, window, cx);
        }
    }

    /// With auto-save on, closing saves edited files first (as PyCharm does). Files that still
    /// can't be saved (settings.toml, failed or paused saves) fall back to the unsaved dialog.
    fn save_all_then_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.auto_save_all(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            for _ in 0..60 {
                let saving = this
                    .update(cx, |this, cx| this.save_in_progress(cx))
                    .unwrap_or(false);
                if !saving {
                    break;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                let dirty_count = this.dirty_file_count(cx);
                if dirty_count == 0 {
                    this.close_window_now(window, cx);
                } else {
                    let weak = cx.entity().downgrade();
                    open_unsaved_changes_dialog(weak, dirty_count, CloseIntent::Window, window, cx);
                }
            });
        })
        .detach();
    }

    /// Closing the last window quits, and the session keeps it so it reopens next launch;
    /// any other window is dropped from the session.
    fn close_window_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if Workspaces::window_count(cx) <= 1 {
            cx.quit();
            return;
        }
        Workspaces::remove(window.window_handle(), cx);
        window.remove_window();
    }

    /// PyCharm-style unified title bar: the macOS traffic lights sit inside it, followed by
    /// the project widget and the Git tool window toggle on the left, and quick-access tool
    /// buttons on the right.
    fn render_title_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let git_open = self.dock_area.read(cx).is_dock_open(DockPlacement::Bottom);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let badge_bg = theme.primary;
        let badge_fg = theme.primary_foreground;
        let project_name: SharedString = match (&self.single_file, &self.root_dir) {
            (Some(file), _) => folder_display_name(file),
            (None, Some(root)) => folder_display_name(root),
            (None, None) => "No Folder Open".into(),
        };
        let single_file = self.single_file.is_some();
        let initials = project_initials(&project_name);
        let left_inset = if window.is_fullscreen() {
            px(12.)
        } else {
            TITLE_BAR_TRAFFIC_LIGHT_INSET
        };

        let view = cx.entity().downgrade();
        let current_root = self.root_dir.clone();
        let project_button = Button::new("titlebar-project")
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .tooltip("Projects")
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(if let Some(file) = &self.single_file {
                                crate::file_icons::render_file_icon(file, px(16.), muted)
                            } else {
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .justify_center()
                                    .size(px(20.))
                                    .rounded(px(5.))
                                    .bg(badge_bg)
                                    .text_color(badge_fg)
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .child(initials)
                                    .into_any_element()
                            })
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(project_name),
                            )
                            .child(Icon::new(IconName::ChevronDown).small().text_color(muted)),
                    )
                    .dropdown_menu(move |menu, _window, cx| {
                        let Some(view) = view.upgrade() else {
                            return menu;
                        };
                        let view_open_file = view.clone();
                        let view_open = view.clone();
                        let view_new = view.clone();
                        let mut menu = menu
                            .item(PopupMenuItem::new("Open File…  ⇧⌘O").on_click(
                                move |_, window, cx| {
                                    view_open_file.update(cx, |this, cx| {
                                        this.open_file_dialog(window, cx);
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("Open Folder…  ⌘O").on_click(
                                move |_, window, cx| {
                                    view_open.update(cx, |this, cx| {
                                        this.open_folder_dialog(window, cx);
                                    });
                                },
                            ))
                            .item(PopupMenuItem::new("New Window  ⇧⌘N").on_click(
                                move |_, _window, cx| {
                                    view_new.update(cx, |this, cx| this.open_empty_window(cx));
                                },
                            ));
                        let recent: Vec<PathBuf> = Workspaces::recent_roots(cx)
                            .into_iter()
                            .filter(|p| Some(p) != current_root.as_ref() && p.is_dir())
                            .take(RECENT_PROJECTS_IN_MENU)
                            .collect();
                        if !recent.is_empty() {
                            menu = menu.separator().label("Recent Projects");
                        }
                        for root in recent {
                            let open = Workspaces::window_for_root(&root, cx).is_some();
                            let label = format!(
                                "{}{}    {}",
                                folder_display_name(&root),
                                if open { " (open)" } else { "" },
                                abbreviate_home(&root)
                            );
                            let view = view.clone();
                            menu = menu.item(PopupMenuItem::new(label).on_click(
                                move |_, window, cx| {
                                    view.update(cx, |this, cx| {
                                        this.open_folder(root.clone(), window, cx);
                                    });
                                },
                            ));
                        }
                        menu
                    });

        let single_file_md_mode = if single_file {
            self.editor_tabs.read(cx).active_markdown_mode()
        } else {
            None
        };

        TitleBar::new()
            .h(TITLE_BAR_HEIGHT)
            .pl(left_inset)
            .pr_2()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(project_button)
                    .when(!single_file, |row| row.child(
                        title_bar_button(
                            "titlebar-git-toggle",
                            Icon::new(assets::IconName::GitBranch),
                            if git_open {
                                "Hide Git Tool Window (⌘9)"
                            } else {
                                "Show Git Tool Window (⌘9)"
                            },
                            cx.listener(|this, _, window, cx| this.toggle_git_tool_window(window, cx)),
                        )
                        .selected(git_open),
                    )),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .when_some(single_file_md_mode, |row, mode| {
                        row.child(
                            title_bar_button(
                                "titlebar-md-source",
                                Icon::new(assets::IconName::Code),
                                "Markdown: Source",
                                cx.listener(|this, _, window, cx| {
                                    this.editor_tabs.update(cx, |tabs, cx| {
                                        tabs.set_active_markdown_mode(
                                            MarkdownViewMode::Source,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            )
                            .selected(mode == MarkdownViewMode::Source),
                        )
                        .child(
                            title_bar_button(
                                "titlebar-md-split",
                                Icon::new(assets::IconName::Columns2),
                                "Markdown: Split Preview (⌘K V)",
                                cx.listener(|this, _, window, cx| {
                                    this.editor_tabs.update(cx, |tabs, cx| {
                                        tabs.set_active_markdown_mode(
                                            MarkdownViewMode::Split,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            )
                            .selected(mode == MarkdownViewMode::Split),
                        )
                        .child(
                            title_bar_button(
                                "titlebar-md-preview",
                                Icon::new(assets::IconName::Eye),
                                "Markdown: Preview (⇧⌘V)",
                                cx.listener(|this, _, window, cx| {
                                    this.editor_tabs.update(cx, |tabs, cx| {
                                        tabs.set_active_markdown_mode(
                                            MarkdownViewMode::Preview,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                            )
                            .selected(mode == MarkdownViewMode::Preview),
                        )
                    })
                    .when(!single_file, |row| row.child(title_bar_button(
                        "titlebar-quick-open",
                        Icon::new(IconName::Search),
                        "Quick Open (⌘P)",
                        cx.listener(|this, _, window, cx| this.open_quick_open(window, cx)),
                    )))
                    .child(self.render_settings_menu_button(cx)),
            )
    }

    /// Gear button opening a settings menu whose changes apply immediately and are written back
    /// to settings.toml; the raw file is the last entry.
    fn render_settings_menu_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        Button::new("titlebar-settings")
            .icon(Icon::new(IconName::Settings))
            .ghost()
            .tab_stop(false)
            .tooltip("Settings")
            .dropdown_menu(move |menu, _window, cx| {
                let Some(view) = view.upgrade() else {
                    return menu;
                };
                let settings = view.read(cx).settings.clone();
                let change_item = |label: &str, change: SettingsChange| {
                    let view = view.clone();
                    PopupMenuItem::new(label.to_string()).on_click(move |_, window, cx| {
                        view.update(cx, |this, cx| this.change_setting(change, window, cx));
                    })
                };
                let view_theme = view.clone();
                let view_file = view.clone();

                menu.label(format!(
                    "Interface {} pt · Editor font {} pt",
                    settings.ui_font_size, settings.mono_font_size
                ))
                .item(change_item("Increase Interface Size", SettingsChange::UiFontSize(1.)))
                .item(change_item("Decrease Interface Size", SettingsChange::UiFontSize(-1.)))
                .item(change_item("Increase Editor Font Size", SettingsChange::MonoFontSize(1.)))
                .item(change_item("Decrease Editor Font Size", SettingsChange::MonoFontSize(-1.)))
                .item(change_item("Reset Font Sizes", SettingsChange::ResetFontSizes))
                .separator()
                .item(
                    change_item("Show Hidden Files", SettingsChange::ToggleHiddenFiles)
                        .checked(settings.show_hidden_files),
                )
                .item(
                    change_item("Show Git-Ignored Files", SettingsChange::ToggleIgnoredFiles)
                        .checked(settings.show_ignored_files),
                )
                .separator()
                .item(
                    change_item("Auto Save", SettingsChange::ToggleAutoSave)
                        .checked(settings.auto_save),
                )
                .separator()
                .item(PopupMenuItem::new("Select Theme…  ⌘K ⌘T").on_click(move |_, window, cx| {
                    view_theme.update(cx, |this, cx| this.open_theme_picker(window, cx));
                }))
                .item(PopupMenuItem::new("Open settings.toml  ⌘,").on_click(move |_, window, cx| {
                    view_file.update(cx, |this, cx| this.open_settings_file(window, cx));
                }))
            })
    }
}

pub fn open_unsaved_changes_dialog(
    weak: WeakEntity<WorkspaceView>,
    dirty_count: usize,
    intent: CloseIntent,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _window, cx| {
        let muted = cx.theme().muted_foreground;
        let weak_confirm = weak.clone();
        dialog
            .title("Unsaved Changes")
            .w(px(440.))
            .child(
                v_flex()
                    .gap_1()
                    .child(format!(
                        "You have unsaved changes in {dirty_count} file(s). Close anyway?"
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Unsaved edits will be lost if you close without saving."),
                    ),
            )
            .footer(
                DialogFooter::new()
                    .child(
                        Button::new("window-close-cancel")
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("window-close-discard")
                            .danger()
                            .label(match intent {
                                CloseIntent::Window => "Discard & Close",
                                CloseIntent::Quit => "Discard & Quit",
                            })
                            .on_click(move |_, window, cx| {
                                window.close_dialog(cx);
                                match intent {
                                    CloseIntent::Window => {
                                        let _ = weak_confirm.update(cx, |this, cx| {
                                            this.close_window_now(window, cx);
                                        });
                                    }
                                    CloseIntent::Quit => cx.quit(),
                                }
                            }),
                    ),
            )
    });
}

fn title_bar_button(
    id: &'static str,
    icon: Icon,
    tooltip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id)
        .icon(icon)
        .ghost()
        .tab_stop(false)
        .tooltip(tooltip)
        .on_click(on_click)
}

/// Up to two uppercase initials for the project badge, e.g. `vinner-editor` -> `VE`.
fn project_initials(name: &str) -> String {
    let initials: String = name
        .split(['-', '_', ' ', '.'])
        .filter_map(|word| word.chars().next())
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect();
    if initials.is_empty() {
        name.chars().take(1).flat_map(char::to_uppercase).collect()
    } else {
        initials
    }
}

pub fn folder_display_name(root: &Path) -> SharedString {
    root.file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| root.display().to_string())
        .into()
}

/// `path` with the home directory shown as `~`.
fn abbreviate_home(path: &Path) -> String {
    let home = std::env::home_dir();
    match home.and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::project_initials;

    #[test]
    fn project_initials_use_word_starts() {
        assert_eq!(project_initials("vinner-editor"), "VE");
        assert_eq!(project_initials("my_cool.project"), "MC");
        assert_eq!(project_initials("zed"), "Z");
        assert_eq!(project_initials("极简编辑器"), "极");
        assert_eq!(project_initials("-"), "-");
    }
}
