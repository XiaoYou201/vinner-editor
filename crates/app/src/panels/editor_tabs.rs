use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, ResizableState, Selectable as _, Sizable as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    dock::{BasePanel, Panel, PanelControl, PanelEvent},
    h_flex, h_resizable,
    input::{
        Editor, EditorState, GutterDecoration, GutterDecorationCollection, InputEvent,
        OverviewRulerDecoration, OverviewRulerDecorationCollection, OverviewRulerLane, Position,
        Rope, RopeExt as _, TabSize,
    },
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    notification::Notification,
    resizable_panel,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{
    DocumentContent, DocumentError, DocumentMeta, ExternalChange, FileSizeClass, FileSnapshot,
    LargeFile, LargeFileOpen, LineEnding, LoadOptions, LoadedDocument, SaveOptions, Settings,
    TabSession, TextEncoding, WatchBatch, decode_bytes_with_encoding, detect_language,
    detect_language_with_shebang, load_document, reopen_document, save_document,
};
use vinner_diff::{GutterMarker, compute_gutter_markers_bytes};
use vinner_git::{BlameGroup, GitRepo, MAX_DIFF_FILE_BYTES, RepoStatus};

use crate::git_state::{change_bar_colors, format_relative_time, repo_rel_path};
use crate::panels::file_tree::{FileGitStatus, apply_buffer_override, git_status_by_abs_path};
use crate::status_bar::{ActiveTabStatus, LineBlameStatus, format_language_label};
use crate::views::{
    LargeFileView, MAX_MARKDOWN_PREVIEW_BYTES, MarkdownPreviewEvent, MarkdownPreviewView,
};

const GUTTER_DEBOUNCE: Duration = Duration::from_millis(150);
const MARKDOWN_SYNC_DEBOUNCE: Duration = Duration::from_millis(250);

/// Viewing mode for Markdown documents inside a single tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MarkdownViewMode {
    /// Raw Markdown source editor only (default: zero preview memory overhead).
    #[default]
    Source,
    /// Side-by-side source editor and live-rendered preview.
    Split,
    /// Full-width rendered Markdown preview.
    Preview,
}

/// Stable dock panel name used in `DockAreaState` persistence.
pub const EDITOR_TABS_PANEL_NAME: &str = "EditorTabsPanel";

/// Identity of a tab in [`EditorTabsPanel`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabId {
    File(PathBuf),
    /// Unique key for custom center views (e.g. `"diff:unstaged:src/main.rs"`, `"git:log"`).
    Custom(SharedString),
}

/// Which tabs a tab context-menu "Close …" command applies to, relative to the clicked tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseScope {
    This,
    Others,
    Left,
    Right,
    All,
}

/// Specification for opening a non-file custom view (such as a Diff view or Git log view)
/// inside the center tab strip.
pub struct CustomTabSpec {
    pub id: SharedString,
    pub title: SharedString,
    pub subtitle: Option<SharedString>,
    pub icon: Option<assets::IconName>,
    pub view: AnyView,
    pub focus_handle: Option<FocusHandle>,
}

/// Optional cursor & scroll state restored after an async file load finishes.
#[derive(Debug, Clone, Copy, Default)]
pub struct TabRestoreTarget {
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub scroll_x: f32,
    pub scroll_y: f32,
}

/// Optional search-match jump target (1-based line + 0-based UTF-8 byte offsets within line).
#[derive(Debug, Clone, Copy)]
struct MatchJumpTarget {
    line_number: u64,
    byte_start: usize,
    byte_end: usize,
}

/// Per-tab lazy Git blame cache storing only contiguous commit groups (no duplicate line text).
enum TabBlameCache {
    Idle,
    Loading,
    Loaded(Vec<BlameGroup>),
    Unavailable,
}

/// Events emitted by [`EditorTabsPanel`] toward `WorkspaceView`.
pub enum EditorTabsEvent {
    ActiveTabChanged(Option<PathBuf>),
    StatusChanged,
    TabsChanged,
    FileSaved(PathBuf),
    ToggleSidebarRequested,
    OpenFileRequested,
    OpenFolderRequested,
    OpenBlameRequested(PathBuf),
    OpenFileHistoryRequested(PathBuf),
    ReopenWithEncodingRequested,
    /// A blame annotation was clicked; show that commit in the Git log.
    OpenCommitRequested(String),
    /// Whether some open file's unsaved buffer differs from `HEAD` changed (file-tree colors).
    UnsavedVcsStateChanged,
}

struct CustomTab {
    title: SharedString,
    subtitle: Option<SharedString>,
    icon: Option<assets::IconName>,
    view: AnyView,
    focus_handle: Option<FocusHandle>,
}

enum DocumentBody {
    /// Tab exists in the strip (e.g. restored from session or opened in background via `--open`)
    /// and will read disk + construct `EditorState` on first activation.
    Deferred,
    Loading,
    Editable {
        editor: Entity<EditorState>,
        gutter_collection: GutterDecorationCollection,
        overview_collection: OverviewRulerDecorationCollection,
        _subscriptions: Vec<Subscription>,
    },
    Binary {
        size_bytes: u64,
    },
    /// Read-only viewer for files above the large-file threshold.
    LargeFile {
        view: Entity<LargeFileView>,
    },
    /// Above the large-file threshold in an encoding the viewer can't split into lines.
    TooLarge {
        size_bytes: u64,
        encoding: TextEncoding,
    },
    Error {
        message: String,
    },
}

struct DocumentTab {
    path: PathBuf,
    language: Option<&'static str>,
    meta: Option<DocumentMeta>,
    snapshot: Option<FileSnapshot>,
    body: DocumentBody,
    dirty: bool,
    readonly: bool,
    deleted_on_disk: bool,
    external_conflict_open: bool,
    saving: bool,
    edit_version: u64,
    load_seq: u64,
    last_cursor: Position,
    pending_restore: Option<TabRestoreTarget>,
    pending_match_jump: Option<MatchJumpTarget>,
    /// Cached `HEAD:<path>` blob for debounced change-bar diffs while editing, so the bars show
    /// everything not yet committed (staged or not).
    /// `None` = not cached; `Some(None)` = not in HEAD (untracked/new) or outside repo (no bars);
    /// `Some(Some(bytes))` = HEAD blob normalized to match the editor buffer.
    git_head_blob: Option<Option<Arc<Vec<u8>>>>,
    last_gutter_markers: Vec<GutterMarker>,
    gutter_dirty: bool,
    gutter_debounce_task: Option<Task<()>>,
    gutter_seq: u64,
    /// Lazy per-file-revision Git blame groups for status-bar blame and gutter annotations.
    blame_cache: TabBlameCache,
    blame_seq: u64,
    /// "Annotate with Git Blame" column shown left of the editor gutter.
    annotate: bool,
    /// Pending idle-timer auto-save; replaced on every edit.
    auto_save_task: Option<Task<()>>,
    /// Set after an auto-save fails so it isn't retried on every pause; a manual save clears it.
    auto_save_paused: bool,
    /// Markdown viewing mode (always [`MarkdownViewMode::Source`] for non-Markdown files).
    markdown_mode: MarkdownViewMode,
    /// Lazily created rendered Markdown preview; dropped when in Source mode or tab is inactive.
    markdown_preview: Option<Entity<MarkdownPreviewView>>,
    markdown_preview_sub: Option<Subscription>,
    /// Resizable split ratio state for [`MarkdownViewMode::Split`].
    markdown_split_state: Option<Entity<ResizableState>>,
    /// Debounced preview refresh task scheduled on source edits.
    markdown_sync_task: Option<Task<()>>,
}

enum TabKind {
    Document(Box<DocumentTab>),
    Custom(CustomTab),
}

struct CenterTab {
    id: TabId,
    kind: TabKind,
}

/// Center dock panel owning the multi-tab strip, per-tab [`EditorState`] buffers,
/// binary/too-large placeholders, dirty close confirmations, external change handling,
/// Git gutter/overview-ruler decorations, lazy status-bar blame, encoding operations,
/// and custom center view tabs (DiffView / LogView / BlameView).
pub struct EditorTabsPanel {
    workspace_root: Option<PathBuf>,
    settings: Settings,
    git_repo: Option<GitRepo>,
    tabs: Vec<CenterTab>,
    active_index: Option<usize>,
    tab_scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    next_load_seq: u64,
    sidebar_open: bool,
    /// Tab under the pointer at the last right-click; consumed when the tab context menu builds.
    context_menu_tab: Option<TabId>,
    /// Git status of open files (absolute paths), used to color tab titles.
    file_git_status: HashMap<PathBuf, FileGitStatus>,
    /// Single-file window: one document and no tab strip.
    single_file: bool,
}

impl EventEmitter<PanelEvent> for EditorTabsPanel {}
impl EventEmitter<EditorTabsEvent> for EditorTabsPanel {}

impl EditorTabsPanel {
    pub fn new(workspace_root: Option<PathBuf>, settings: Settings, cx: &mut Context<Self>) -> Self {
        Self {
            workspace_root,
            settings,
            git_repo: None,
            tabs: Vec::new(),
            active_index: None,
            tab_scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            next_load_seq: 1,
            sidebar_open: true,
            context_menu_tab: None,
            file_git_status: HashMap::new(),
            single_file: false,
        }
    }

    /// Hides the tab strip for a window that shows a single file.
    pub fn set_single_file(&mut self, single_file: bool, cx: &mut Context<Self>) {
        self.single_file = single_file;
        cx.notify();
    }

    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Records per-file Git status so tab titles can be colored like the file tree.
    pub fn set_git_status(
        &mut self,
        repo_root: Option<&Path>,
        status: Option<&RepoStatus>,
        cx: &mut Context<Self>,
    ) {
        let next = match (repo_root, status) {
            (Some(root), Some(status)) => git_status_by_abs_path(root, status),
            _ => HashMap::new(),
        };
        if next != self.file_git_status {
            self.file_git_status = next;
            cx.notify();
        }
    }

    /// Open documents with unsaved edits that exist in `HEAD`, mapped to whether the buffer
    /// currently differs from `HEAD` (judged by the change-bar diff).
    pub fn unsaved_vcs_overrides(&self) -> HashMap<PathBuf, bool> {
        self.tabs
            .iter()
            .filter_map(|tab| match &tab.kind {
                TabKind::Document(doc) => {
                    unsaved_buffer_differs(doc).map(|differs| (doc.path.clone(), differs))
                }
                TabKind::Custom(_) => None,
            })
            .collect()
    }

    fn effective_git_status(&self, doc: &DocumentTab) -> Option<FileGitStatus> {
        let git = self.file_git_status.get(&doc.path).copied();
        match unsaved_buffer_differs(doc) {
            Some(differs) => apply_buffer_override(git, differs),
            None => git,
        }
    }

    pub fn set_sidebar_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.sidebar_open != open {
            self.sidebar_open = open;
            cx.notify();
        }
    }

    pub fn set_workspace_root(&mut self, root: Option<PathBuf>, cx: &mut Context<Self>) {
        self.workspace_root = root;
        self.git_repo = None;
        cx.notify();
    }

    /// Invalidates cached Git index blobs & blame caches and recomputes gutter + overview
    /// ruler decorations for the active editable tab (marking inactive tabs dirty for lazy
    /// recomputation on next activation).
    pub fn on_git_index_changed(&mut self, repo: Option<GitRepo>, cx: &mut Context<Self>) {
        self.git_repo = repo;
        let active_ix = self.active_index;
        let mut active_path_to_recompute: Option<PathBuf> = None;

        for (ix, tab) in self.tabs.iter_mut().enumerate() {
            let TabKind::Document(doc) = &mut tab.kind else {
                continue;
            };
            doc.git_head_blob = None;
            doc.gutter_debounce_task = None;
            doc.gutter_seq = doc.gutter_seq.wrapping_add(1);
            doc.blame_cache = TabBlameCache::Idle;
            doc.blame_seq = doc.blame_seq.wrapping_add(1);
            if self.git_repo.is_none() {
                doc.last_gutter_markers.clear();
                doc.gutter_dirty = false;
                if let DocumentBody::Editable {
                    gutter_collection,
                    overview_collection,
                    ..
                } = &doc.body
                {
                    gutter_collection.clear(cx);
                    overview_collection.clear(cx);
                }
            } else if matches!(doc.body, DocumentBody::Editable { .. }) {
                if active_ix == Some(ix) {
                    doc.gutter_dirty = false;
                    active_path_to_recompute = Some(doc.path.clone());
                } else {
                    doc.gutter_dirty = true;
                }
            }
        }

        if let Some(path) = active_path_to_recompute {
            self.recompute_tab_gutter_now(&path, false, cx);
        }
        if self.active_index.is_some() {
            cx.emit(EditorTabsEvent::StatusChanged);
            self.ensure_active_tab_blame(cx);
            cx.notify();
        }
    }

    /// Re-applies existing gutter and overview ruler decorations with the current theme colors.
    pub fn reapply_gutter_theme_colors(&mut self, cx: &mut Context<Self>) {
        let (created, modified, deleted) = change_bar_colors(cx);

        for tab in &self.tabs {
            let TabKind::Document(doc) = &tab.kind else {
                continue;
            };
            if let DocumentBody::Editable {
                editor,
                gutter_collection,
                overview_collection,
                ..
            } = &doc.body
            {
                let (gutter_decs, overview_decs) = markers_to_decorations(
                    editor.read(cx).text(),
                    &doc.last_gutter_markers,
                    created,
                    modified,
                    deleted,
                );
                gutter_collection.set(gutter_decs, cx);
                overview_collection.set(overview_decs, cx);
            }
        }
    }

    /// Applies updated [`Settings`] (tab size / hard tabs / large file threshold) to all open editors.
    pub fn apply_settings(&mut self, settings: Settings, cx: &mut Context<Self>) {
        let tab_changed = self.settings.tab_size != settings.tab_size
            || self.settings.hard_tabs != settings.hard_tabs;
        self.settings = settings;

        if tab_changed {
            let tab_size = TabSize {
                tab_size: self.settings.tab_size,
                hard_tabs: self.settings.hard_tabs,
            };
            for tab in &self.tabs {
                if let TabKind::Document(doc) = &tab.kind
                    && let DocumentBody::Editable { editor, .. } = &doc.body
                {
                    editor.update(cx, |state, cx| {
                        state.set_tab_size(tab_size, cx);
                    });
                }
            }
            cx.emit(EditorTabsEvent::StatusChanged);
        }
    }

    /// Opens a file in a tab (or activates its existing tab if already open).
    /// All disk I/O runs on `cx.background_spawn`.
    pub fn open_file(
        &mut self,
        path: PathBuf,
        restore: Option<TabRestoreTarget>,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = canonicalize_or_keep(path);
        let tab_id = TabId::File(canonical.clone());

        if let Some(existing_ix) = self.tabs.iter().position(|t| t.id == tab_id) {
            if activate {
                self.activate_tab(existing_ix, window, cx);
            }
            return;
        }

        let will_activate = activate || self.active_index.is_none();
        let load_seq = if will_activate {
            self.alloc_load_seq()
        } else {
            0
        };
        let doc = DocumentTab {
            path: canonical.clone(),
            language: None,
            meta: None,
            snapshot: None,
            body: if will_activate {
                DocumentBody::Loading
            } else {
                DocumentBody::Deferred
            },
            dirty: false,
            readonly: false,
            deleted_on_disk: false,
            external_conflict_open: false,
            saving: false,
            edit_version: 0,
            load_seq,
            last_cursor: Position::new(0, 0),
            pending_restore: restore,
            pending_match_jump: None,
            git_head_blob: None,
            last_gutter_markers: Vec::new(),
            gutter_dirty: false,
            gutter_debounce_task: None,
            gutter_seq: 0,
            blame_cache: TabBlameCache::Idle,
            blame_seq: 0,
            annotate: false,
            auto_save_task: None,
            auto_save_paused: false,
            markdown_mode: MarkdownViewMode::Source,
            markdown_preview: None,
            markdown_preview_sub: None,
            markdown_split_state: None,
            markdown_sync_task: None,
        };

        self.tabs.push(CenterTab {
            id: tab_id,
            kind: TabKind::Document(Box::new(doc)),
        });
        let new_ix = self.tabs.len() - 1;

        if will_activate {
            if let Some(prev_ix) = self.active_index {
                self.release_inactive_tab_caches(prev_ix);
            }
            self.active_index = Some(new_ix);
            self.tab_scroll_handle.scroll_to_item(new_ix);
            cx.emit(EditorTabsEvent::ActiveTabChanged(Some(canonical.clone())));
        }
        cx.emit(EditorTabsEvent::TabsChanged);
        if will_activate {
            cx.emit(EditorTabsEvent::StatusChanged);
        }
        cx.notify();

        if will_activate {
            self.spawn_load_document(canonical, load_seq, false, None, window, cx);
        }
    }

    /// Opens `path` (or activates its existing tab) and selects/scrolls to the match range
    /// specified by 1-based `line_number` and 0-based UTF-8 byte offsets within that line.
    pub fn open_file_at_match(
        &mut self,
        path: PathBuf,
        line_number: u64,
        byte_start: usize,
        byte_end: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let canonical = canonicalize_or_keep(path);
        let jump = MatchJumpTarget {
            line_number,
            byte_start,
            byte_end,
        };
        let tab_id = TabId::File(canonical.clone());

        if let Some(existing_ix) = self.tabs.iter().position(|t| t.id == tab_id) {
            self.activate_tab(existing_ix, window, cx);
            let editor_opt = match &mut self.tabs[existing_ix].kind {
                TabKind::Document(doc) => match &doc.body {
                    DocumentBody::Editable { editor, .. } => Some(editor.clone()),
                    DocumentBody::Loading | DocumentBody::Deferred => {
                        doc.pending_match_jump = Some(jump);
                        None
                    }
                    _ => None,
                },
                TabKind::Custom(_) => None,
            };
            if let Some(editor) = editor_opt {
                apply_match_jump_to_editor(&editor, jump, window, cx);
            }
            return;
        }

        self.open_file(canonical.clone(), None, true, window, cx);
        if let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == &canonical))
            && let TabKind::Document(doc) = &mut self.tabs[ix].kind
        {
            doc.pending_match_jump = Some(jump);
        }
    }

    /// Returns `true` if a custom tab with `id` is currently open.
    pub fn has_custom_tab(&self, id: &str) -> bool {
        self.tabs
            .iter()
            .any(|t| matches!(&t.id, TabId::Custom(existing) if existing.as_ref() == id))
    }

    /// Returns the [`AnyView`] of an open custom tab by ID, if present.
    pub fn get_custom_tab_view(&self, id: &str) -> Option<AnyView> {
        self.tabs.iter().find_map(|t| match (&t.id, &t.kind) {
            (TabId::Custom(existing), TabKind::Custom(custom)) if existing.as_ref() == id => {
                Some(custom.view.clone())
            }
            _ => None,
        })
    }

    /// Focuses an existing custom tab by ID without recreating its view. Returns `true` if found.
    pub fn focus_custom_tab(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let target = TabId::Custom(id.to_string().into());
        if let Some(ix) = self.tabs.iter().position(|t| t.id == target) {
            self.activate_tab(ix, window, cx);
            true
        } else {
            false
        }
    }

    /// Opens (or focuses, if already open) a custom view such as a DiffView or Git Log view
    /// inside the center tab strip.
    pub fn open_custom_tab(
        &mut self,
        spec: CustomTabSpec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab_id = TabId::Custom(spec.id);
        if let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) {
            if let TabKind::Custom(existing) = &mut self.tabs[ix].kind {
                existing.title = spec.title;
                existing.subtitle = spec.subtitle;
                existing.icon = spec.icon;
                existing.view = spec.view;
                existing.focus_handle = spec.focus_handle;
            }
            self.activate_tab(ix, window, cx);
            return;
        }

        self.tabs.push(CenterTab {
            id: tab_id,
            kind: TabKind::Custom(CustomTab {
                title: spec.title,
                subtitle: spec.subtitle,
                icon: spec.icon,
                view: spec.view,
                focus_handle: spec.focus_handle,
            }),
        });
        let new_ix = self.tabs.len() - 1;
        self.activate_tab(new_ix, window, cx);
        cx.emit(EditorTabsEvent::TabsChanged);
    }

    /// Closes all tabs unconditionally (used when switching workspace folder after confirmation).
    pub fn close_all_tabs(&mut self, cx: &mut Context<Self>) {
        self.tabs.clear();
        self.active_index = None;
        cx.emit(EditorTabsEvent::ActiveTabChanged(None));
        cx.emit(EditorTabsEvent::StatusChanged);
        cx.emit(EditorTabsEvent::TabsChanged);
        cx.notify();
    }

    pub fn dirty_file_count(&self) -> usize {
        self.tabs
            .iter()
            .filter(|tab| matches!(&tab.kind, TabKind::Document(doc) if doc.dirty))
            .count()
    }

    pub fn active_file_path(&self) -> Option<PathBuf> {
        let tab = self.active_tab()?;
        match &tab.kind {
            TabKind::Document(doc) => Some(doc.path.clone()),
            TabKind::Custom(_) => None,
        }
    }

    /// Returns `(current_encoding, can_save_with_encoding)` for the active document tab.
    pub fn active_encoding_info(&self) -> Option<(TextEncoding, bool)> {
        let tab = self.active_tab()?;
        let TabKind::Document(doc) = &tab.kind else {
            return None;
        };
        let enc = doc.meta.as_ref().map(|m| m.encoding).unwrap_or_default();
        let can_save = matches!(doc.body, DocumentBody::Editable { .. }) && !doc.readonly;
        Some((enc, can_save))
    }

    /// Reopens the active document tab using `encoding`, prompting first if dirty.
    pub fn reopen_active_with_encoding(
        &mut self,
        encoding: TextEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let TabKind::Document(doc) = &tab.kind else {
            return;
        };
        let path = doc.path.clone();
        if !doc.dirty {
            self.execute_reopen_with_encoding(path, encoding, window, cx);
            return;
        }

        let file_name = file_name_str(&path);
        let weak = cx.entity().downgrade();
        let path_for_confirm = path;
        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let weak = weak.clone();
            let path_for_confirm = path_for_confirm.clone();
            let file_name = file_name.clone();
            dialog
                .title("Reopen with Encoding?")
                .w(px(450.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(format!(
                            "\"{file_name}\" has unsaved changes. Reopen as {}?",
                            encoding.display_name()
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Reopening from disk will discard your unsaved edits."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("reopen-enc-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("reopen-enc-confirm")
                                .danger()
                                .label("Discard & Reopen")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak.update(cx, |this, cx| {
                                        this.execute_reopen_with_encoding(
                                            path_for_confirm.clone(),
                                            encoding,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        ),
                )
        });
    }

    fn execute_reopen_with_encoding(
        &mut self,
        path: PathBuf,
        encoding: TextEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == &path))
        else {
            return;
        };
        let load_seq = self.alloc_load_seq();
        if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
            doc.dirty = false;
            doc.external_conflict_open = false;
            doc.load_seq = load_seq;
        }
        self.spawn_load_document(path, load_seq, true, Some(encoding), window, cx);
    }

    /// Saves the active document tab re-encoded as `encoding`.
    pub fn save_active_with_encoding(
        &mut self,
        encoding: TextEncoding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        self.save_tab_internal(tab.id.clone(), Some(encoding), false, false, window, cx);
    }

    /// Focuses the active editor and dispatches `action` (fallback for Edit menu commands).
    pub fn dispatch_to_active_editor(
        &mut self,
        action: Box<dyn Action>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(tab) = self.active_tab()
            && let TabKind::Document(doc) = &tab.kind
            && let DocumentBody::Editable { editor, .. } = &doc.body
        {
            editor.update(cx, |state, cx| state.focus(window, cx));
            window.dispatch_action(action, cx);
            true
        } else {
            false
        }
    }

    /// Builds a status-bar snapshot for the active tab.
    pub fn active_tab_status(&self, cx: &App) -> Option<ActiveTabStatus> {
        let tab = self.active_tab()?;
        match &tab.kind {
            TabKind::Document(doc) => {
                let display_path = self.display_rel_path(&doc.path);
                let cursor = match &doc.body {
                    DocumentBody::Editable { editor, .. } => {
                        let pos = editor.read(cx).cursor_position();
                        Some((pos.line as usize + 1, pos.character as usize + 1))
                    }
                    _ => None,
                };
                let language = match &doc.body {
                    DocumentBody::Binary { .. } => "Binary".into(),
                    DocumentBody::LargeFile { .. } => "Large File".into(),
                    DocumentBody::TooLarge { .. } => "Too Large".into(),
                    DocumentBody::Loading | DocumentBody::Deferred => "Loading…".into(),
                    DocumentBody::Error { .. } => "Error".into(),
                    DocumentBody::Editable { .. } => format_language_label(doc.language),
                };
                let line_blame = if !doc.dirty
                    && matches!(doc.body, DocumentBody::Editable { .. })
                    && let TabBlameCache::Loaded(groups) = &doc.blame_cache
                {
                    lookup_line_blame(groups, doc.last_cursor.line as usize)
                } else {
                    None
                };
                Some(ActiveTabStatus {
                    display_path,
                    language,
                    cursor,
                    line_ending: doc.meta.as_ref().map(|m| m.line_ending),
                    encoding: doc.meta.as_ref().map(|m| m.encoding),
                    has_bom: doc.meta.as_ref().is_some_and(|m| m.has_bom),
                    dirty: doc.dirty,
                    readonly: doc.readonly,
                    deleted_on_disk: doc.deleted_on_disk,
                    line_blame,
                })
            }
            TabKind::Custom(custom) => Some(ActiveTabStatus {
                display_path: custom
                    .subtitle
                    .clone()
                    .unwrap_or_else(|| custom.title.clone()),
                language: custom.title.clone(),
                ..Default::default()
            }),
        }
    }

    /// Captures all open document tabs (with cursor & scroll positions) for `Session`.
    pub fn collect_tab_sessions(&self, cx: &App) -> (Vec<TabSession>, Option<PathBuf>) {
        let mut sessions = Vec::new();
        for tab in &self.tabs {
            let TabKind::Document(doc) = &tab.kind else {
                continue;
            };
            let (cursor_line, cursor_col, scroll_x, scroll_y) = match &doc.body {
                DocumentBody::Editable { editor, .. } => {
                    let state = editor.read(cx);
                    let pos = state.cursor_position();
                    let offset = state.scroll_offset();
                    (
                        pos.line as usize,
                        pos.character as usize,
                        f32::from(offset.x),
                        f32::from(offset.y),
                    )
                }
                DocumentBody::LargeFile { view } => {
                    (view.read(cx).current_line().unwrap_or(0) as usize, 0, 0.0, 0.0)
                }
                _ => doc.pending_restore.map_or((0, 0, 0.0, 0.0), |r| {
                    (r.cursor_line, r.cursor_col, r.scroll_x, r.scroll_y)
                }),
            };
            sessions.push(TabSession {
                path: doc.path.clone(),
                cursor_line,
                cursor_col,
                scroll_y,
                scroll_x,
            });
        }
        (sessions, self.active_file_path())
    }

    pub fn focus_active_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.active_tab() {
            match &tab.kind {
                TabKind::Document(doc) => match &doc.body {
                    DocumentBody::Editable { editor, .. } => {
                        if doc.markdown_mode == MarkdownViewMode::Preview
                            && let Some(preview) = &doc.markdown_preview
                        {
                            window.focus(&preview.focus_handle(cx), cx);
                        } else {
                            editor.update(cx, |state, cx| state.focus(window, cx));
                        }
                    }
                    DocumentBody::LargeFile { view } => {
                        window.focus(&view.focus_handle(cx), cx);
                    }
                    _ => window.focus(&self.focus_handle, cx),
                },
                TabKind::Custom(custom) => {
                    if let Some(handle) = &custom.focus_handle {
                        window.focus(handle, cx);
                    } else {
                        window.focus(&self.focus_handle, cx);
                    }
                }
            }
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Returns the active Markdown document's view mode when the active tab is an editable
    /// Markdown file (used by single-file windows whose tab bar is hidden).
    pub fn active_markdown_mode(&self) -> Option<MarkdownViewMode> {
        let tab = self.active_tab()?;
        let TabKind::Document(doc) = &tab.kind else {
            return None;
        };
        (is_markdown_document(doc) && matches!(doc.body, DocumentBody::Editable { .. }))
            .then_some(doc.markdown_mode)
    }

    /// Sets the Markdown viewing mode (`Source` / `Split` / `Preview`) for the active tab.
    pub fn set_active_markdown_mode(
        &mut self,
        mode: MarkdownViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            window.push_notification(
                Notification::warning("Open a Markdown file first to use Markdown Preview"),
                cx,
            );
            return;
        };
        self.set_markdown_mode_at(ix, mode, true, window, cx);
    }

    /// Toggles `Source` / `Split` -> `Preview`, and `Preview` -> `Source` on the active Markdown tab.
    pub fn toggle_active_markdown_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            window.push_notification(
                Notification::warning("Open a Markdown file first to toggle Markdown Preview"),
                cx,
            );
            return;
        };
        let next = match self.tabs.get(ix).map(|t| &t.kind) {
            Some(TabKind::Document(doc)) => {
                next_mode_for_preview_toggle(doc.markdown_mode)
            }
            _ => MarkdownViewMode::Preview,
        };
        self.set_markdown_mode_at(ix, next, true, window, cx);
    }

    /// Toggles `Source` / `Preview` -> `Split`, and `Split` -> `Source` on the active Markdown tab.
    pub fn toggle_active_markdown_split(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            window.push_notification(
                Notification::warning("Open a Markdown file first to toggle Split Preview"),
                cx,
            );
            return;
        };
        let next = match self.tabs.get(ix).map(|t| &t.kind) {
            Some(TabKind::Document(doc)) => next_mode_for_split_toggle(doc.markdown_mode),
            _ => MarkdownViewMode::Split,
        };
        self.set_markdown_mode_at(ix, next, true, window, cx);
    }

    fn set_markdown_mode_at(
        &mut self,
        ix: usize,
        mode: MarkdownViewMode,
        notify_if_unsupported: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        let TabKind::Document(doc) = &tab.kind else {
            if notify_if_unsupported {
                window.push_notification(
                    Notification::warning("Markdown Preview is only available for Markdown files"),
                    cx,
                );
            }
            return;
        };
        if !is_markdown_document(doc) {
            if notify_if_unsupported {
                window.push_notification(
                    Notification::warning("Active file is not a Markdown document"),
                    cx,
                );
            }
            return;
        }
        if matches!(doc.body, DocumentBody::LargeFile { .. } | DocumentBody::TooLarge { .. }) {
            if notify_if_unsupported && mode != MarkdownViewMode::Source {
                window.push_notification(
                    Notification::warning(format!(
                        "Markdown file exceeds {}; preview is disabled to keep memory low",
                        format_bytes(MAX_MARKDOWN_PREVIEW_BYTES as u64)
                    )),
                    cx,
                );
            }
            return;
        }
        if matches!(doc.body, DocumentBody::Binary { .. } | DocumentBody::Error { .. }) {
            return;
        }

        if mode == MarkdownViewMode::Source {
            if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
                doc.markdown_mode = MarkdownViewMode::Source;
                doc.markdown_preview = None;
                doc.markdown_preview_sub = None;
                doc.markdown_split_state = None;
                doc.markdown_sync_task = None;
            }
            if self.active_index == Some(ix) {
                self.focus_active_editor(window, cx);
                cx.emit(EditorTabsEvent::StatusChanged);
            }
            cx.notify();
            return;
        }

        // If the tab is still loading, remember the requested mode so `finish_load_document`
        // creates the preview as soon as the buffer arrives.
        let is_editable = matches!(
            self.tabs[ix].kind,
            TabKind::Document(ref doc) if matches!(doc.body, DocumentBody::Editable { .. })
        );
        if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
            doc.markdown_mode = mode;
            if mode == MarkdownViewMode::Split {
                if doc.markdown_split_state.is_none() {
                    doc.markdown_split_state = Some(cx.new(|_| ResizableState::default()));
                }
            } else {
                doc.markdown_split_state = None;
            }
        }
        if !is_editable {
            cx.notify();
            return;
        }

        if !self.ensure_markdown_preview_for_tab(ix, notify_if_unsupported, window, cx) {
            return;
        }
        if self.active_index == Some(ix) {
            self.focus_active_editor(window, cx);
            cx.emit(EditorTabsEvent::StatusChanged);
        }
        cx.notify();
    }

    /// Creates `markdown_preview` for an editable Markdown tab whose mode is `Split` or `Preview`.
    /// Resets back to `Source` if the document exceeds [`MAX_MARKDOWN_PREVIEW_BYTES`].
    fn ensure_markdown_preview_for_tab(
        &mut self,
        ix: usize,
        notify_if_too_large: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((path, mode, already_present, text_bytes, text)) =
            self.tabs.get(ix).and_then(|tab| match &tab.kind {
                TabKind::Document(doc)
                    if is_markdown_document(doc)
                        && doc.markdown_mode != MarkdownViewMode::Source =>
                {
                    let DocumentBody::Editable { editor, .. } = &doc.body else {
                        return None;
                    };
                    let state = editor.read(cx);
                    let len = state.text().len();
                    let text = if doc.markdown_preview.is_none() && len <= MAX_MARKDOWN_PREVIEW_BYTES
                    {
                        Some(state.value().to_string())
                    } else {
                        None
                    };
                    Some((
                        doc.path.clone(),
                        doc.markdown_mode,
                        doc.markdown_preview.is_some(),
                        len,
                        text,
                    ))
                }
                _ => None,
            })
        else {
            return false;
        };

        if text_bytes > MAX_MARKDOWN_PREVIEW_BYTES {
            if let Some(TabKind::Document(doc)) = self.tabs.get_mut(ix).map(|t| &mut t.kind) {
                doc.markdown_mode = MarkdownViewMode::Source;
                doc.markdown_preview = None;
                doc.markdown_preview_sub = None;
                doc.markdown_split_state = None;
                doc.markdown_sync_task = None;
            }
            if notify_if_too_large {
                window.push_notification(
                    Notification::warning(format!(
                        "Markdown file is {} (limit {}); preview disabled to keep memory low",
                        format_bytes(text_bytes as u64),
                        format_bytes(MAX_MARKDOWN_PREVIEW_BYTES as u64),
                    )),
                    cx,
                );
            }
            cx.notify();
            return false;
        }

        if already_present {
            if mode == MarkdownViewMode::Split
                && let Some(TabKind::Document(doc)) = self.tabs.get_mut(ix).map(|t| &mut t.kind)
                && doc.markdown_split_state.is_none()
            {
                doc.markdown_split_state = Some(cx.new(|_| ResizableState::default()));
            }
            return true;
        }

        let initial_text = text.unwrap_or_default();
        let preview = cx.new(|cx| MarkdownPreviewView::new(&path, &initial_text, cx));
        let path_for_events = path.clone();
        let sub = cx.subscribe_in(
            &preview,
            window,
            move |this, _view, event: &MarkdownPreviewEvent, window, cx| match event {
                MarkdownPreviewEvent::OpenLocalFile(target) => {
                    this.open_markdown_link(target.clone(), window, cx);
                }
                MarkdownPreviewEvent::ToggleTask {
                    marker_range,
                    checked,
                } => {
                    this.apply_markdown_task_toggle(
                        &path_for_events,
                        marker_range.clone(),
                        *checked,
                        window,
                        cx,
                    );
                }
            },
        );

        if let Some(TabKind::Document(doc)) = self.tabs.get_mut(ix).map(|t| &mut t.kind) {
            if mode == MarkdownViewMode::Split && doc.markdown_split_state.is_none() {
                doc.markdown_split_state = Some(cx.new(|_| ResizableState::default()));
            }
            doc.markdown_preview = Some(preview);
            doc.markdown_preview_sub = Some(sub);
        }
        true
    }

    fn schedule_markdown_preview_sync(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        if doc.markdown_preview.is_none() {
            return;
        }
        let target_path = path.to_path_buf();
        doc.markdown_sync_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(MARKDOWN_SYNC_DEBOUNCE)
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.sync_markdown_preview_now(&target_path, window, cx);
            });
        }));
    }

    fn sync_markdown_preview_now(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let (preview, text_len, text) = match &mut self.tabs[ix].kind {
            TabKind::Document(doc) => {
                doc.markdown_sync_task = None;
                let Some(preview) = doc.markdown_preview.clone() else {
                    return;
                };
                let DocumentBody::Editable { editor, .. } = &doc.body else {
                    return;
                };
                let state = editor.read(cx);
                let len = state.text().len();
                let text = (len <= MAX_MARKDOWN_PREVIEW_BYTES).then(|| state.value().to_string());
                (preview, len, text)
            }
            TabKind::Custom(_) => return,
        };

        if text_len > MAX_MARKDOWN_PREVIEW_BYTES {
            self.set_markdown_mode_at(ix, MarkdownViewMode::Source, false, window, cx);
            window.push_notification(
                Notification::warning(format!(
                    "Markdown file grew past {}; preview closed to keep memory low",
                    format_bytes(MAX_MARKDOWN_PREVIEW_BYTES as u64)
                )),
                cx,
            );
            return;
        }

        if let Some(text) = text {
            preview.update(cx, |view, cx| view.set_markdown(&text, cx));
        }
    }

    fn apply_markdown_task_toggle(
        &mut self,
        path: &Path,
        marker_range: Range<usize>,
        checked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let editor = match &self.tabs[ix].kind {
            TabKind::Document(doc) if !doc.readonly => match &doc.body {
                DocumentBody::Editable { editor, .. } => editor.clone(),
                _ => return,
            },
            _ => return,
        };

        let replacement = {
            let state = editor.read(cx);
            let rope = state.text();
            if marker_range.start > marker_range.end || marker_range.end > rope.len() {
                return;
            }
            let slice = rope.slice(marker_range.clone()).to_string();
            match task_marker_replacement(&slice, checked) {
                Some(rep) => rep,
                None => return,
            }
        };

        editor.update(cx, |state, cx| {
            let prev_sel = state.selected_range();
            let prev_scroll = state.scroll_offset();
            state.set_selected_range(marker_range, cx);
            state.replace(replacement, window, cx);
            let max_offset = state.text().len();
            let restored = prev_sel.start.min(max_offset)..prev_sel.end.min(max_offset);
            state.set_selected_range(restored, cx);
            state.set_scroll_offset(prev_scroll, cx);
        });
        // Refresh immediately so checkbox toggles feel snappy without waiting for the debounce.
        self.sync_markdown_preview_now(path, window, cx);
    }

    fn open_markdown_link(&mut self, target: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let resolved = target.canonicalize().unwrap_or(target);
        if resolved.is_file() {
            self.open_file(resolved, None, true, window, cx);
        } else {
            window.push_notification(
                Notification::warning(format!("Linked file not found: {}", resolved.display())),
                cx,
            );
        }
    }

    pub fn select_next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let next = self
            .active_index
            .map(|ix| (ix + 1) % self.tabs.len())
            .unwrap_or(0);
        self.activate_tab(next, window, cx);
    }

    pub fn select_prev_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.len() < 2 {
            return;
        }
        let prev = self
            .active_index
            .map(|ix| (ix + self.tabs.len() - 1) % self.tabs.len())
            .unwrap_or(0);
        self.activate_tab(prev, window, cx);
    }

    /// Saves the currently active document tab asynchronously via `vinner_core::save_document`.
    pub fn save_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        self.save_tab_by_id(tab.id.clone(), false, window, cx);
    }

    /// Appends `suffix` to the active editable document tab and triggers the regular UI save
    /// path (used by `--debug-append-and-save` verification).
    pub fn append_and_save_active_tab(
        &mut self,
        suffix: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(ix) else {
            return;
        };
        let tab_id = tab.id.clone();
        let TabKind::Document(doc) = &mut tab.kind else {
            return;
        };
        if doc.readonly {
            return;
        }
        let DocumentBody::Editable { editor, .. } = &doc.body else {
            return;
        };
        let mut updated = editor.read(cx).value().to_string();
        updated.push_str(suffix);
        editor.update(cx, |state, cx| {
            state.set_value(updated, window, cx);
        });
        doc.edit_version = doc.edit_version.wrapping_add(1);
        doc.dirty = true;
        self.save_tab_by_id(tab_id, false, window, cx);
    }

    /// Requests closing the currently active tab (`Cmd+W`), prompting if unsaved changes exist.
    pub fn request_close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get(ix) else {
            return;
        };
        self.request_close_tab(tab.id.clone(), window, cx);
    }

    /// Handles external filesystem changes from [`WatchBatch`] for all open document tabs.
    ///
    /// Snapshot checks run in `cx.background_spawn`:
    /// - Clean modified tab -> silent reload preserving cursor and scroll without stealing focus.
    /// - Dirty modified tab -> confirmation dialog (Reload from Disk / Keep My Changes).
    /// - Deleted file -> marks tab as deleted on disk.
    pub fn handle_watch_batch(&mut self, batch: &WatchBatch, window: &mut Window, cx: &mut Context<Self>) {
        if batch.worktree.is_empty() && !batch.needs_rescan {
            return;
        }

        let candidates: Vec<(PathBuf, FileSnapshot)> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let TabKind::Document(doc) = &tab.kind else {
                    return None;
                };
                if doc.saving {
                    return None;
                }
                let snapshot = doc.snapshot.clone()?;
                let affected = batch.needs_rescan
                    || batch.worktree.iter().any(|change| {
                        change.abs_path == doc.path || doc.path.starts_with(&change.abs_path)
                    });
                affected.then(|| (doc.path.clone(), snapshot))
            })
            .collect();

        if candidates.is_empty() {
            return;
        }

        cx.spawn_in(window, async move |this, cx| {
            let results: Vec<(PathBuf, Result<ExternalChange, String>)> = cx
                .background_spawn(async move {
                    candidates
                        .into_iter()
                        .map(|(path, snap)| {
                            let res = snap.check_thorough(&path).map_err(|e| e.to_string());
                            (path, res)
                        })
                        .collect()
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                for (path, res) in results {
                    match res {
                        Ok(ExternalChange::Unchanged) => {}
                        Ok(ExternalChange::Deleted) => {
                            this.mark_tab_deleted(&path, cx);
                        }
                        Ok(ExternalChange::Modified) => {
                            this.handle_external_modification(&path, window, cx);
                        }
                        Err(err) => {
                            tracing::debug!(
                                path = %path.display(),
                                error = %err,
                                "failed to check external change"
                            );
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn alloc_load_seq(&mut self) -> u64 {
        let seq = self.next_load_seq;
        self.next_load_seq = self.next_load_seq.wrapping_add(1);
        seq
    }

    fn active_tab(&self) -> Option<&CenterTab> {
        self.active_index.and_then(|ix| self.tabs.get(ix))
    }

    fn release_inactive_tab_caches(&mut self, ix: usize) {
        if let Some(tab) = self.tabs.get_mut(ix)
            && let TabKind::Document(doc) = &mut tab.kind
        {
            doc.git_head_blob = None;
            doc.blame_cache = TabBlameCache::Idle;
            doc.blame_seq = doc.blame_seq.wrapping_add(1);
            // Drop rendered Markdown preview AST/layout while inactive; `markdown_mode` is kept
            // so switching back re-creates the preview cleanly with at most one active in memory.
            doc.markdown_preview = None;
            doc.markdown_preview_sub = None;
            doc.markdown_sync_task = None;
        }
    }

    fn activate_tab(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        let prev_ix = self.active_index;
        let changed = prev_ix != Some(ix);
        if changed && let Some(prev) = prev_ix {
            if let Some(TabKind::Document(doc)) = self.tabs.get(prev).map(|t| &t.kind)
                && doc.dirty
            {
                let prev_path = doc.path.clone();
                self.auto_save_file(&prev_path, window, cx);
            }
            self.release_inactive_tab_caches(prev);
        }
        self.active_index = Some(ix);
        self.tab_scroll_handle.scroll_to_item(ix);

        let mut deferred_to_load: Option<(PathBuf, u64)> = None;
        let mut gutter_to_recompute: Option<PathBuf> = None;
        let mut focus_custom: Option<FocusHandle> = None;
        let mut focus_panel_fallback = false;

        if let Some(tab) = self.tabs.get_mut(ix) {
            match &mut tab.kind {
                TabKind::Document(doc) => match &doc.body {
                    DocumentBody::Deferred => {
                        let seq = self.next_load_seq;
                        self.next_load_seq = self.next_load_seq.wrapping_add(1);
                        doc.body = DocumentBody::Loading;
                        doc.load_seq = seq;
                        deferred_to_load = Some((doc.path.clone(), seq));
                        focus_panel_fallback = true;
                    }
                    DocumentBody::Editable { editor, .. } => {
                        if doc.markdown_mode != MarkdownViewMode::Preview {
                            editor.update(cx, |state, cx| state.focus(window, cx));
                        }
                        if doc.gutter_dirty && self.git_repo.is_some() {
                            doc.gutter_dirty = false;
                            gutter_to_recompute = Some(doc.path.clone());
                        }
                    }
                    DocumentBody::LargeFile { view } => {
                        focus_custom = Some(view.focus_handle(cx));
                    }
                    _ => {
                        focus_panel_fallback = true;
                    }
                },
                TabKind::Custom(custom) => {
                    if let Some(handle) = &custom.focus_handle {
                        focus_custom = Some(handle.clone());
                    } else {
                        focus_panel_fallback = true;
                    }
                }
            }
        }

        if self.ensure_markdown_preview_for_tab(ix, false, window, cx)
            && let Some(TabKind::Document(doc)) = self.tabs.get(ix).map(|t| &t.kind)
            && doc.markdown_mode == MarkdownViewMode::Preview
            && let Some(preview) = &doc.markdown_preview
        {
            focus_custom = Some(preview.focus_handle(cx));
        }

        if let Some(handle) = focus_custom {
            window.focus(&handle, cx);
        } else if focus_panel_fallback {
            window.focus(&self.focus_handle, cx);
        }

        if let Some((path, seq)) = deferred_to_load {
            self.spawn_load_document(path, seq, false, None, window, cx);
        }
        if let Some(path) = gutter_to_recompute {
            self.recompute_tab_gutter_now(&path, false, cx);
        }

        if changed {
            cx.emit(EditorTabsEvent::ActiveTabChanged(self.active_file_path()));
            cx.emit(EditorTabsEvent::StatusChanged);
            cx.emit(EditorTabsEvent::TabsChanged);
            self.ensure_active_tab_blame(cx);
        }
        cx.notify();
    }

    /// Lazily computes Git blame groups for the active clean tracked editable tab.
    fn ensure_active_tab_blame(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let Some(active_ix) = self.active_index else {
            return;
        };
        let Some(tab) = self.tabs.get_mut(active_ix) else {
            return;
        };
        let TabKind::Document(doc) = &mut tab.kind else {
            return;
        };
        // Annotations keep blame loaded while editing; lines may drift until the next save.
        if (doc.dirty && !doc.annotate) || !matches!(doc.body, DocumentBody::Editable { .. }) {
            return;
        }
        if !matches!(doc.blame_cache, TabBlameCache::Idle) {
            return;
        }

        doc.blame_seq = doc.blame_seq.wrapping_add(1);
        let seq = doc.blame_seq;
        doc.blame_cache = TabBlameCache::Loading;
        let path = doc.path.clone();
        let path_for_bg = path.clone();

        cx.spawn(async move |this, cx| {
            let groups = cx
                .background_spawn(async move {
                    let rel = repo_rel_path(&repo, &path_for_bg)?;
                    // Skip untracked / never-committed files without reading the blob.
                    repo.object_size(&format!("HEAD:{rel}")).ok().flatten()?;
                    repo.blame(&rel, None).ok().map(|res| res.groups)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                let Some(ix) = this
                    .tabs
                    .iter()
                    .position(|t| matches!(&t.id, TabId::File(p) if p == &path))
                else {
                    return;
                };
                if let TabKind::Document(doc) = &mut this.tabs[ix].kind {
                    if doc.blame_seq != seq {
                        return;
                    }
                    doc.blame_cache = match groups {
                        Some(g) => TabBlameCache::Loaded(g),
                        None => {
                            doc.annotate = false;
                            TabBlameCache::Unavailable
                        }
                    };
                    if doc.annotate {
                        cx.notify();
                    }
                }
                if this.active_index == Some(ix) {
                    cx.emit(EditorTabsEvent::StatusChanged);
                }
            });
        })
        .detach();
    }

    fn spawn_load_document(
        &mut self,
        path: PathBuf,
        load_seq: u64,
        is_reload: bool,
        encoding_override: Option<TextEncoding>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let options = LoadOptions::from_settings(&self.settings);
        let path_for_bg = path.clone();

        cx.spawn_in(window, async move |this, cx| {
            let (result, large) = cx
                .background_spawn(async move {
                    let loaded = match encoding_override {
                        Some(enc) => reopen_document(&path_for_bg, enc, &options),
                        None => load_document(&path_for_bg, &options),
                    };
                    let large = match &loaded {
                        Ok(doc) if doc.content == DocumentContent::TooLarge => {
                            Some(LargeFile::open(&path_for_bg, encoding_override))
                        }
                        _ => None,
                    };
                    (loaded, large)
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.finish_load_document(&path, load_seq, is_reload, result, large, window, cx);
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_load_document(
        &mut self,
        path: &Path,
        load_seq: u64,
        is_reload: bool,
        result: Result<LoadedDocument, vinner_core::DocumentError>,
        large: Option<std::io::Result<LargeFileOpen>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(tab_ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };

        let is_active = self.active_index == Some(tab_ix);
        let tab_size = TabSize {
            tab_size: self.settings.tab_size,
            hard_tabs: self.settings.hard_tabs,
        };

        // Check sequence number and dirty guard before mutating.
        {
            let TabKind::Document(doc) = &self.tabs[tab_ix].kind else {
                return;
            };
            if doc.load_seq != load_seq {
                return;
            }
            if is_reload && doc.dirty {
                return;
            }
        }

        match result {
            Ok(loaded) => {
                let readonly = loaded.should_open_read_only();
                match loaded.content {
                    DocumentContent::Text(text) => {
                        let detected_lang = if readonly {
                            None
                        } else {
                            detect_language_with_shebang(&loaded.path, text.lines().next())
                        };
                        let highlighter_lang = detected_lang.unwrap_or("text");

                        // If reloading into an existing EditorState, update in-place while
                        // preserving cursor & scroll without stealing focus.
                        let existing_editor = match &self.tabs[tab_ix].kind {
                            TabKind::Document(doc) => match &doc.body {
                                DocumentBody::Editable { editor, .. } => Some(editor.clone()),
                                _ => None,
                            },
                            TabKind::Custom(_) => None,
                        };

                        let heavy = text.len() > HEAVY_DOCUMENT_BYTES;
                        let (new_body, restored_cursor, created_editor_for_jump) =
                            if let Some(editor) = existing_editor {
                                let prev_pos = editor.read(cx).cursor_position();
                                let prev_scroll = editor.read(cx).scroll_offset();
                                editor.update(cx, |state, cx| {
                                    state.set_readonly(readonly, cx);
                                    state.set_soft_wrap(!heavy, window, cx);
                                    state.set_folding(!readonly && !heavy, window, cx);
                                    state.set_highlighter(highlighter_lang, cx);
                                    state.set_value(text, window, cx);
                                    let line_count = state.text().lines_len();
                                    let clamped_line =
                                        (prev_pos.line as usize).min(line_count.saturating_sub(1));
                                    let clamped =
                                        Position::new(clamped_line as u32, prev_pos.character);
                                    let offset = state.text().position_to_offset(&clamped);
                                    state.set_selected_range(offset..offset, cx);
                                    state.set_scroll_offset(prev_scroll, cx);
                                });
                                let cur_pos = editor.read(cx).cursor_position();
                                (None, cur_pos, Some(editor))
                            } else {
                                let pending_restore = match &mut self.tabs[tab_ix].kind {
                                    TabKind::Document(doc) => doc.pending_restore.take(),
                                    TabKind::Custom(_) => None,
                                };

                                let editor = cx.new(|cx| {
                                    let mut state = EditorState::new(window, cx)
                                        .language(highlighter_lang)
                                        .line_number(true)
                                        .soft_wrap(!heavy)
                                        .folding(!readonly && !heavy)
                                        .searchable(true)
                                        .tab_size(tab_size);
                                    if readonly {
                                        state.set_readonly(true, cx);
                                    }
                                    state.set_value(text, window, cx);

                                    if let Some(restore) = pending_restore {
                                        let line_count = state.text().lines_len();
                                        let line =
                                            restore.cursor_line.min(line_count.saturating_sub(1));
                                        let pos =
                                            Position::new(line as u32, restore.cursor_col as u32);
                                        let offset = state.text().position_to_offset(&pos);
                                        state.set_selected_range(offset..offset, cx);
                                        state.set_scroll_offset(
                                            point(px(restore.scroll_x), px(restore.scroll_y)),
                                            cx,
                                        );
                                    } else {
                                        state.set_selected_range(0..0, cx);
                                    }
                                    state
                                });

                                let path_for_change = loaded.path.clone();
                                let change_sub = cx.subscribe_in(
                                    &editor,
                                    window,
                                    move |this, _ed, event: &InputEvent, window, cx| {
                                        if matches!(event, InputEvent::Change) {
                                            this.on_editor_changed(&path_for_change, window, cx);
                                        }
                                    },
                                );

                                let path_for_obs = loaded.path.clone();
                                let obs_sub = cx.observe(&editor, move |this, ed, cx| {
                                    this.on_editor_observed(&path_for_obs, &ed, cx);
                                });

                                if is_active && !is_reload {
                                    editor.update(cx, |state, cx| state.focus(window, cx));
                                }

                                let cur_pos = editor.read(cx).cursor_position();
                                let (gutter_collection, overview_collection) =
                                    editor.update(cx, |state, cx| {
                                        (
                                            state.create_gutter_decorations_collection(
                                                Vec::new(),
                                                cx,
                                            ),
                                            state.create_overview_ruler_decorations_collection(
                                                Vec::new(),
                                                cx,
                                            ),
                                        )
                                    });
                                let editor_clone = editor.clone();
                                (
                                    Some(DocumentBody::Editable {
                                        editor,
                                        gutter_collection,
                                        overview_collection,
                                        _subscriptions: vec![change_sub, obs_sub],
                                    }),
                                    cur_pos,
                                    Some(editor_clone),
                                )
                            };

                        let pending_jump = match &mut self.tabs[tab_ix].kind {
                            TabKind::Document(doc) => {
                                if let Some(body) = new_body {
                                    doc.body = body;
                                }
                                doc.language = detected_lang;
                                doc.meta = Some(loaded.meta);
                                doc.snapshot = Some(loaded.snapshot);
                                doc.readonly = readonly;
                                doc.dirty = false;
                                doc.deleted_on_disk = false;
                                doc.external_conflict_open = false;
                                doc.last_cursor = restored_cursor;
                                doc.blame_cache = TabBlameCache::Idle;
                                doc.blame_seq = doc.blame_seq.wrapping_add(1);
                                doc.pending_match_jump.take()
                            }
                            TabKind::Custom(_) => None,
                        };
                        if let (Some(jump), Some(editor)) = (pending_jump, created_editor_for_jump)
                        {
                            apply_match_jump_to_editor(&editor, jump, window, cx);
                            if let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind {
                                doc.last_cursor = editor.read(cx).cursor_position();
                            }
                        }
                        if self.git_repo.is_some() {
                            if is_active {
                                self.recompute_tab_gutter_now(&loaded.path, true, cx);
                                self.ensure_active_tab_blame(cx);
                            } else if let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind {
                                doc.gutter_dirty = true;
                            }
                        }
                        if is_active {
                            let has_preview = matches!(
                                self.tabs[tab_ix].kind,
                                TabKind::Document(ref doc) if doc.markdown_preview.is_some()
                            );
                            if has_preview {
                                self.sync_markdown_preview_now(&loaded.path, window, cx);
                            } else if self.ensure_markdown_preview_for_tab(tab_ix, false, window, cx)
                                && !is_reload
                            {
                                self.focus_active_editor(window, cx);
                            }
                        }
                    }
                    DocumentContent::Binary => {
                        if let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind {
                            doc.body = DocumentBody::Binary {
                                size_bytes: loaded.meta.size_bytes,
                            };
                            doc.language = None;
                            doc.meta = Some(loaded.meta);
                            doc.snapshot = Some(loaded.snapshot);
                            doc.readonly = true;
                            doc.dirty = false;
                            doc.deleted_on_disk = false;
                            doc.markdown_mode = MarkdownViewMode::Source;
                            doc.markdown_preview = None;
                            doc.markdown_preview_sub = None;
                            doc.markdown_split_state = None;
                            doc.markdown_sync_task = None;
                        }
                    }
                    DocumentContent::TooLarge => {
                        let mut meta = loaded.meta;
                        let size_bytes = meta.size_bytes;
                        let body = match large {
                            Some(Ok(LargeFileOpen::Text(file))) => {
                                meta.encoding = file.encoding();
                                meta.is_non_utf8 = !file.encoding().is_utf8();
                                self.large_file_body(tab_ix, file, is_active, window, cx)
                            }
                            Some(Ok(LargeFileOpen::Binary)) => {
                                meta.is_binary = true;
                                DocumentBody::Binary { size_bytes }
                            }
                            Some(Ok(LargeFileOpen::UnsupportedEncoding(encoding))) => {
                                DocumentBody::TooLarge { size_bytes, encoding }
                            }
                            Some(Err(err)) => DocumentBody::Error { message: err.to_string() },
                            None => DocumentBody::TooLarge { size_bytes, encoding: meta.encoding },
                        };
                        if let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind {
                            doc.body = body;
                            doc.language = None;
                            doc.meta = Some(meta);
                            doc.snapshot = Some(loaded.snapshot);
                            doc.readonly = true;
                            doc.dirty = false;
                            doc.deleted_on_disk = false;
                            doc.markdown_mode = MarkdownViewMode::Source;
                            doc.markdown_preview = None;
                            doc.markdown_preview_sub = None;
                            doc.markdown_split_state = None;
                            doc.markdown_sync_task = None;
                        }
                    }
                }
            }
            Err(err) => {
                if let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind {
                    doc.body = DocumentBody::Error {
                        message: err.to_string(),
                    };
                    doc.readonly = true;
                    doc.dirty = false;
                    doc.markdown_mode = MarkdownViewMode::Source;
                    doc.markdown_preview = None;
                    doc.markdown_preview_sub = None;
                    doc.markdown_split_state = None;
                    doc.markdown_sync_task = None;
                }
            }
        }

        if is_active {
            cx.emit(EditorTabsEvent::StatusChanged);
        }
        cx.notify();
    }

    /// Body for a file shown in the large-file viewer: reuses the tab's viewer on reload so
    /// the scroll position survives, otherwise creates one and applies any pending jump.
    fn large_file_body(
        &mut self,
        tab_ix: usize,
        file: LargeFile,
        is_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentBody {
        let TabKind::Document(doc) = &mut self.tabs[tab_ix].kind else {
            return DocumentBody::Loading;
        };
        if let DocumentBody::LargeFile { view } = &doc.body {
            let view = view.clone();
            view.update(cx, |view, cx| view.replace_file(file, cx));
            return DocumentBody::LargeFile { view };
        }
        let target_line = match (doc.pending_match_jump.take(), doc.pending_restore.take()) {
            (Some(jump), _) => Some(jump.line_number.saturating_sub(1)),
            (None, Some(restore)) if restore.cursor_line > 0 => Some(restore.cursor_line as u64),
            _ => None,
        };
        let view = cx.new(|cx| {
            let mut view = LargeFileView::new(file, window, cx);
            if let Some(line) = target_line {
                view.go_to_line(line, cx);
            }
            view
        });
        if is_active {
            window.focus(&view.focus_handle(cx), cx);
        }
        DocumentBody::LargeFile { view }
    }

    fn on_editor_changed(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        if doc.readonly {
            return;
        }
        doc.edit_version = doc.edit_version.wrapping_add(1);
        let became_dirty = !doc.dirty;
        doc.dirty = true;
        if became_dirty {
            // Status bar hides line blame while dirty; drop blame groups immediately.
            doc.blame_cache = TabBlameCache::Idle;
            doc.blame_seq = doc.blame_seq.wrapping_add(1);
            cx.emit(EditorTabsEvent::StatusChanged);
            cx.notify();
        }
        if self.git_repo.is_some() {
            self.schedule_tab_gutter_recompute(path, cx);
        }
        self.schedule_markdown_preview_sync(path, window, cx);
        self.schedule_auto_save(ix, window, cx);
    }

    /// Restarts the idle timer after which the edited document at `ix` is saved automatically.
    fn schedule_auto_save(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.auto_save {
            return;
        }
        let delay = Duration::from_millis(self.settings.auto_save_delay_ms);
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        let path = doc.path.clone();
        doc.auto_save_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update_in(cx, |this, window, cx| this.auto_save_file(&path, window, cx));
        }));
    }

    /// Saves the document at `path` if auto-save applies to it right now.
    fn auto_save_file(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings.auto_save || is_settings_file(path) {
            return;
        }
        let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut tab.kind else {
            return;
        };
        doc.auto_save_task = None;
        // A file deleted or changed on disk waits for the user's decision; a failed auto-save
        // stays paused until the user saves manually.
        if !doc.dirty
            || doc.readonly
            || doc.saving
            || doc.deleted_on_disk
            || doc.external_conflict_open
            || doc.auto_save_paused
        {
            return;
        }
        self.save_tab_internal(TabId::File(path.to_path_buf()), None, false, true, window, cx);
    }

    /// Auto-saves every edited document now (window lost focus, or the app is quitting).
    pub fn auto_save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty: Vec<PathBuf> = self
            .tabs
            .iter()
            .filter_map(|t| match &t.kind {
                TabKind::Document(doc) if doc.dirty => Some(doc.path.clone()),
                _ => None,
            })
            .collect();
        for path in dirty {
            self.auto_save_file(&path, window, cx);
        }
    }

    pub fn auto_save_enabled(&self) -> bool {
        self.settings.auto_save
    }

    pub fn save_in_progress(&self) -> bool {
        self.tabs
            .iter()
            .any(|t| matches!(&t.kind, TabKind::Document(doc) if doc.saving))
    }

    fn schedule_tab_gutter_recompute(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        let path_owned = doc.path.clone();
        doc.gutter_debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GUTTER_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                this.recompute_tab_gutter_now(&path_owned, true, cx);
            });
        }));
    }

    /// Computes Git gutter markers for `path` against its cached `HEAD` blob (or fetches
    /// the blob first if uncached or `use_cached_base == false`).
    ///
    /// Files absent from `HEAD` (untracked or newly added) and files outside the Git
    /// repository receive no gutter markers.
    fn recompute_tab_gutter_now(
        &mut self,
        path: &Path,
        use_cached_base: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };

        let (current_text, cached_base, seq, encoding, line_ending, has_bom) = {
            let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
                return;
            };
            let DocumentBody::Editable { editor, .. } = &doc.body else {
                return;
            };
            doc.gutter_seq = doc.gutter_seq.wrapping_add(1);
            let seq = doc.gutter_seq;
            let cached = if use_cached_base {
                doc.git_head_blob.clone()
            } else {
                None
            };
            let encoding = doc
                .meta
                .as_ref()
                .map(|m| m.encoding)
                .unwrap_or(TextEncoding::Utf8);
            let line_ending = doc
                .meta
                .as_ref()
                .map(|m| m.line_ending)
                .unwrap_or(LineEnding::Lf);
            let has_bom = doc.meta.as_ref().is_some_and(|m| m.has_bom);
            (
                editor.read(cx).value().to_string(),
                cached,
                seq,
                encoding,
                line_ending,
                has_bom,
            )
        };

        // Fast path: known untracked or outside repo.
        if matches!(cached_base, Some(None)) {
            self.apply_tab_gutter_markers(path, seq, None, Vec::new(), cx);
            return;
        }

        let path_owned = path.to_path_buf();
        let path_for_bg = path_owned.clone();

        cx.spawn(async move |this, cx| {
            let (fetched_base, markers) = cx
                .background_spawn(async move {
                    let (new_cache, base_arc) = match cached_base {
                        Some(Some(arc)) => (None, Some(arc)),
                        Some(None) => (None, None),
                        None => {
                            let loaded = repo_rel_path(&repo, &path_for_bg)
                                .filter(|rel| {
                                    repo.object_size(&format!("HEAD:{rel}"))
                                        .ok()
                                        .flatten()
                                        .is_some_and(|size| size <= MAX_DIFF_FILE_BYTES)
                                })
                                .and_then(|rel| repo.read_head_blob(&rel).ok().flatten())
                                .map(|raw| {
                                    Arc::new(normalize_index_blob_for_editor(
                                        raw,
                                        encoding,
                                        line_ending,
                                        has_bom,
                                    ))
                                });
                            (Some(loaded.clone()), loaded)
                        }
                    };

                    let markers = match base_arc {
                        Some(base) => compute_gutter_markers_bytes(&base, current_text.as_bytes()),
                        None => Vec::new(),
                    };
                    (new_cache, markers)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.apply_tab_gutter_markers(&path_owned, seq, fetched_base, markers, cx);
            });
        })
        .detach();
    }

    fn apply_tab_gutter_markers(
        &mut self,
        path: &Path,
        seq: u64,
        fetched_base: Option<Option<Arc<Vec<u8>>>>,
        markers: Vec<GutterMarker>,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };

        let (created, modified, deleted) = change_bar_colors(cx);

        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        if doc.gutter_seq != seq {
            return;
        }
        let unsaved_before = unsaved_buffer_differs(doc);
        if let Some(base) = fetched_base {
            // Retain the index blob only while actively editing (dirty) so clean idle tabs
            // do not hold duplicate copies of file contents in memory.
            if doc.dirty || base.is_none() {
                doc.git_head_blob = Some(base);
            } else {
                doc.git_head_blob = None;
            }
        }
        doc.last_gutter_markers = markers.clone();
        if unsaved_buffer_differs(doc) != unsaved_before {
            cx.emit(EditorTabsEvent::UnsavedVcsStateChanged);
            cx.notify();
        }

        if let DocumentBody::Editable {
            editor,
            gutter_collection,
            overview_collection,
            ..
        } = &doc.body
        {
            let (gutter_decs, overview_decs) = markers_to_decorations(
                editor.read(cx).text(),
                &markers,
                created,
                modified,
                deleted,
            );
            gutter_collection.set(gutter_decs, cx);
            overview_collection.set(overview_decs, cx);
        }
    }

    fn on_editor_observed(
        &mut self,
        path: &Path,
        editor: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) {
        let pos = editor.read(cx).cursor_position();
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        if doc.last_cursor != pos {
            doc.last_cursor = pos;
            if self.active_index == Some(ix) {
                cx.emit(EditorTabsEvent::StatusChanged);
            }
        }
        // The annotation column mirrors the editor's scroll position, so redraw it with the editor.
        if doc.annotate && self.active_index == Some(ix) {
            cx.notify();
        }
    }

    /// Shows or hides the "Annotate with Git Blame" column for the document at `path`.
    fn toggle_annotate(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let not_committed = matches!(
            self.file_git_status.get(path),
            Some(FileGitStatus::Untracked | FileGitStatus::Added)
        );
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
            return;
        };
        if !doc.annotate
            && (self.git_repo.is_none()
                || not_committed
                || matches!(doc.blame_cache, TabBlameCache::Unavailable))
        {
            window.push_notification(
                Notification::warning("This file has no committed Git history to annotate yet"),
                cx,
            );
            return;
        }
        doc.annotate = !doc.annotate;
        if doc.annotate && self.active_index != Some(ix) {
            self.activate_tab(ix, window, cx);
        }
        self.ensure_active_tab_blame(cx);
        cx.notify();
    }

    fn save_tab_by_id(
        &mut self,
        tab_id: TabId,
        close_after_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_tab_internal(tab_id, None, close_after_save, false, window, cx);
    }

    /// `auto` saves come from auto-save: failures pause auto-save for the file and show a single
    /// notification instead of a modal dialog.
    fn save_tab_internal(
        &mut self,
        tab_id: TabId,
        target_encoding: Option<TextEncoding>,
        close_after_save: bool,
        auto: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };

        let (path, text, save_options, edit_version) = {
            let TabKind::Document(doc) = &mut self.tabs[ix].kind else {
                return;
            };
            if doc.readonly || doc.saving {
                return;
            }
            let DocumentBody::Editable { editor, .. } = &doc.body else {
                return;
            };
            doc.auto_save_task = None;
            let text = editor.read(cx).value().to_string();
            let base_options = doc
                .meta
                .as_ref()
                .map(SaveOptions::from_meta)
                .unwrap_or_default();
            let save_options = match target_encoding {
                Some(enc) => base_options.with_encoding(enc),
                None => base_options,
            };
            doc.saving = true;
            (doc.path.clone(), text, save_options, doc.edit_version)
        };

        let path_for_bg = path.clone();
        let save_opts_for_bg = save_options.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    save_document(&path_for_bg, &text, &save_opts_for_bg)
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                let Some(ix) = this
                    .tabs
                    .iter()
                    .position(|t| matches!(&t.id, TabId::File(p) if p == &path))
                else {
                    return;
                };

                match result {
                    Ok(new_snapshot) => {
                        if let TabKind::Document(doc) = &mut this.tabs[ix].kind {
                            doc.saving = false;
                            if !auto {
                                doc.auto_save_paused = false;
                            }
                            if let Some(meta) = &mut doc.meta {
                                meta.apply_save(&save_options, &new_snapshot);
                            }
                            doc.snapshot = Some(new_snapshot);
                            doc.deleted_on_disk = false;
                            doc.external_conflict_open = false;
                            doc.blame_cache = TabBlameCache::Idle;
                            doc.blame_seq = doc.blame_seq.wrapping_add(1);
                            if doc.edit_version == edit_version {
                                doc.dirty = false;
                                doc.git_head_blob = None;
                            }
                        }
                        if let Some(enc) = target_encoding {
                            window.push_notification(
                                Notification::success(format!(
                                    "Saved {} as {}",
                                    file_name_str(&path),
                                    enc.display_name()
                                )),
                                cx,
                            );
                        }
                        cx.emit(EditorTabsEvent::FileSaved(path.clone()));
                        cx.emit(EditorTabsEvent::StatusChanged);
                        if this.git_repo.is_some() {
                            this.recompute_tab_gutter_now(&path, true, cx);
                            if this.active_index == Some(ix) {
                                this.ensure_active_tab_blame(cx);
                            }
                        }
                        cx.notify();

                        if close_after_save {
                            let still_clean = matches!(
                                &this.tabs[ix].kind,
                                TabKind::Document(doc) if !doc.dirty
                            );
                            if still_clean {
                                this.force_close_tab(&TabId::File(path), window, cx);
                            }
                        }
                    }
                    Err(err) if auto => {
                        if let TabKind::Document(doc) = &mut this.tabs[ix].kind {
                            doc.saving = false;
                            doc.auto_save_paused = true;
                        }
                        window.push_notification(
                            Notification::warning(format!(
                                "Auto-save paused for {}: {err}. Press ⌘S to save it manually.",
                                file_name_str(&path)
                            )),
                            cx,
                        );
                        cx.notify();
                    }
                    Err(DocumentError::UnrepresentableCharacter {
                        encoding,
                        character,
                        code_point,
                        line,
                        column,
                        ..
                    }) => {
                        if let TabKind::Document(doc) = &mut this.tabs[ix].kind {
                            doc.saving = false;
                        }
                        this.open_unrepresentable_char_dialog(
                            path,
                            encoding,
                            character,
                            code_point,
                            line,
                            column,
                            close_after_save,
                            window,
                            cx,
                        );
                        cx.notify();
                    }
                    Err(err) => {
                        if let TabKind::Document(doc) = &mut this.tabs[ix].kind {
                            doc.saving = false;
                        }
                        window.push_notification(
                            Notification::error(format!(
                                "Failed to save {}: {err}",
                                file_name_str(&path)
                            )),
                            cx,
                        );
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    #[allow(clippy::too_many_arguments)]
    fn open_unrepresentable_char_dialog(
        &mut self,
        path: PathBuf,
        encoding: TextEncoding,
        character: char,
        code_point: u32,
        line: usize,
        column: usize,
        close_after_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_name = file_name_str(&path);
        let enc_name = encoding.display_name().to_string();
        let weak = cx.entity().downgrade();
        let path_for_utf8 = path;

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let mono = cx.theme().mono_font_family.clone();
            let weak = weak.clone();
            let path_for_utf8 = path_for_utf8.clone();
            let file_name = file_name.clone();
            let enc_name = enc_name.clone();

            dialog
                .title("Character Not Representable in Encoding")
                .w(px(480.))
                .child(
                    v_flex()
                        .gap_1p5()
                        .child(format!(
                            "Cannot save \"{file_name}\" as {enc_name}."
                        ))
                        .child(
                            div()
                                .p_2()
                                .rounded(cx.theme().radius)
                                .bg(cx.theme().muted)
                                .font_family(mono)
                                .text_xs()
                                .child(format!(
                                    "Character '{character}' (U+{code_point:04X}) at line {line}, column {column} cannot be encoded in {enc_name}."
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("The file on disk was not modified. Save as UTF-8 instead, or cancel and remove the character."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("unrep-char-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("unrep-char-save-utf8")
                                .primary()
                                .label("Save as UTF-8")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak.update(cx, |this, cx| {
                                        this.save_tab_internal(
                                            TabId::File(path_for_utf8.clone()),
                                            Some(TextEncoding::Utf8),
                                            close_after_save,
                                            false,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        ),
                )
        });
    }

    fn request_close_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };

        let dirty_file = match &self.tabs[ix].kind {
            TabKind::Document(doc) if doc.dirty => Some(doc.path.clone()),
            _ => None,
        };

        let Some(path) = dirty_file else {
            self.force_close_tab(&tab_id, window, cx);
            return;
        };

        let file_name = file_name_str(&path);
        let view_save = cx.entity().downgrade();
        let view_discard = view_save.clone();
        let tab_id_save = tab_id.clone();
        let tab_id_discard = tab_id;

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let view_save = view_save.clone();
            let view_discard = view_discard.clone();
            let tab_id_save = tab_id_save.clone();
            let tab_id_discard = tab_id_discard.clone();
            let file_name = file_name.clone();

            dialog
                .title("Unsaved Changes")
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(format!(
                            "Do you want to save the changes you made to \"{file_name}\"?"
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Your changes will be lost if you don't save them."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("close-dirty-discard")
                                .danger()
                                .label("Discard")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_discard.update(cx, |this, cx| {
                                        this.force_close_tab(&tab_id_discard, window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("close-dirty-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| {
                                    window.close_dialog(cx);
                                }),
                        )
                        .child(
                            Button::new("close-dirty-save")
                                .primary()
                                .label("Save")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_save.update(cx, |this, cx| {
                                        this.save_tab_by_id(tab_id_save.clone(), true, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    /// Closes the tabs selected by `scope` relative to `anchor`. Unsaved documents are confirmed
    /// once for the whole group (Save All / Discard All / Cancel) instead of one dialog per file.
    fn request_close_tabs(
        &mut self,
        anchor: TabId,
        scope: CloseScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if scope == CloseScope::This {
            self.request_close_tab(anchor, window, cx);
            return;
        }
        let anchor_ix = self.tabs.iter().position(|t| t.id == anchor);
        let targets: Vec<TabId> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(ix, _)| match (scope, anchor_ix) {
                (CloseScope::All, _) => true,
                (CloseScope::Others, Some(a)) => *ix != a,
                (CloseScope::Left, Some(a)) => *ix < a,
                (CloseScope::Right, Some(a)) => *ix > a,
                _ => false,
            })
            .map(|(_, t)| t.id.clone())
            .collect();
        if targets.is_empty() {
            return;
        }
        let survivor = (scope != CloseScope::All).then_some(anchor);

        let dirty: Vec<(TabId, String)> = self
            .tabs
            .iter()
            .filter(|t| targets.contains(&t.id))
            .filter_map(|t| match &t.kind {
                TabKind::Document(doc) if doc.dirty => Some((t.id.clone(), file_name_str(&doc.path))),
                _ => None,
            })
            .collect();
        if dirty.is_empty() {
            self.close_tabs_now(survivor.as_ref(), &targets, window, cx);
            return;
        }

        let names = {
            let mut shown: Vec<&str> = dirty.iter().take(5).map(|(_, n)| n.as_str()).collect();
            if dirty.len() > 5 {
                shown.push("…");
            }
            shown.join(", ")
        };
        let message = if dirty.len() == 1 {
            format!("\"{names}\" has unsaved changes.")
        } else {
            format!("{} of the tabs being closed have unsaved changes: {names}", dirty.len())
        };
        let dirty_ids: Vec<TabId> = dirty.into_iter().map(|(id, _)| id).collect();
        let view = cx.entity().downgrade();

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let view_discard = view.clone();
            let view_save = view.clone();
            let targets_discard = targets.clone();
            let targets_save = targets.clone();
            let survivor_discard = survivor.clone();
            let survivor_save = survivor.clone();
            let dirty_ids = dirty_ids.clone();

            dialog
                .title("Unsaved Changes")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(message.clone())
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Your changes will be lost if you don't save them."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("close-group-discard")
                                .danger()
                                .label("Discard All")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_discard.update(cx, |this, cx| {
                                        this.close_tabs_now(
                                            survivor_discard.as_ref(),
                                            &targets_discard,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                        .child(
                            Button::new("close-group-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("close-group-save")
                                .primary()
                                .label("Save All")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_save.update(cx, |this, cx| {
                                        let clean: Vec<TabId> = targets_save
                                            .iter()
                                            .filter(|id| !dirty_ids.contains(id))
                                            .cloned()
                                            .collect();
                                        this.close_tabs_now(survivor_save.as_ref(), &clean, window, cx);
                                        for id in &dirty_ids {
                                            this.save_tab_by_id(id.clone(), true, window, cx);
                                        }
                                    });
                                }),
                        ),
                )
        });
    }

    /// Closes `targets` without prompting. The surviving tab (if any) is activated first and the
    /// currently active target is closed last, so no intermediate tab gets activated and loaded.
    fn close_tabs_now(
        &mut self,
        survivor: Option<&TabId>,
        targets: &[TabId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = survivor.and_then(|id| self.tabs.iter().position(|t| &t.id == id))
            && self.active_index != Some(ix)
        {
            self.activate_tab(ix, window, cx);
        }
        let active_id = self
            .active_index
            .and_then(|ix| self.tabs.get(ix))
            .map(|t| t.id.clone());
        let mut ordered: Vec<&TabId> = targets.iter().filter(|id| Some(*id) != active_id.as_ref()).collect();
        if let Some(active) = active_id.as_ref().filter(|id| targets.contains(id)) {
            ordered.push(active);
        }
        for id in ordered {
            self.force_close_tab(id, window, cx);
        }
    }

    fn build_tab_context_menu(
        view: &Entity<Self>,
        menu: PopupMenu,
        cx: &mut App,
    ) -> PopupMenu {
        let target = view.update(cx, |this, _| this.context_menu_tab.take());
        let (tab_count, target_ix) = {
            let this = view.read(cx);
            let ix = target
                .as_ref()
                .and_then(|id| this.tabs.iter().position(|t| &t.id == id));
            (this.tabs.len(), ix)
        };
        let item = |label: &'static str, scope: CloseScope, enabled: bool| {
            let view = view.clone();
            let anchor = target.clone();
            PopupMenuItem::new(label)
                .disabled(!enabled)
                .on_click(move |_, window, cx| {
                    let Some(anchor) = anchor.clone() else {
                        return;
                    };
                    view.update(cx, |this, cx| this.request_close_tabs(anchor, scope, window, cx));
                })
        };

        let menu = match target_ix {
            Some(ix) => menu
                .item(item("Close", CloseScope::This, true))
                .item(item("Close Others", CloseScope::Others, tab_count > 1))
                .item(item("Close Tabs to the Left", CloseScope::Left, ix > 0))
                .item(item("Close Tabs to the Right", CloseScope::Right, ix + 1 < tab_count))
                .separator(),
            None => menu,
        };
        let view_all = view.clone();
        menu.item(
            PopupMenuItem::new("Close All")
                .disabled(tab_count == 0)
                .on_click(move |_, window, cx| {
                    view_all.update(cx, |this, cx| {
                        if let Some(first) = this.tabs.first().map(|t| t.id.clone()) {
                            this.request_close_tabs(first, CloseScope::All, window, cx);
                        }
                    });
                }),
        )
    }

    /// Renders an editable document tab: source only, split source+preview, or full preview.
    fn render_editable_document(
        &self,
        doc: &DocumentTab,
        editor: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match doc.markdown_mode {
            MarkdownViewMode::Source => self.render_code_editor(doc, editor, cx),
            MarkdownViewMode::Preview => match &doc.markdown_preview {
                Some(preview) => div().size_full().child(preview.clone()).into_any_element(),
                None => self.render_code_editor(doc, editor, cx),
            },
            MarkdownViewMode::Split => match (&doc.markdown_preview, &doc.markdown_split_state) {
                (Some(preview), Some(split_state)) => {
                    let split_id =
                        SharedString::from(format!("md-split:{}", doc.path.display()));
                    h_resizable(split_id)
                        .with_state(split_state)
                        .child(
                            resizable_panel()
                                .size_range(px(200.)..Pixels::MAX)
                                .child(self.render_code_editor(doc, editor, cx)),
                        )
                        .child(
                            resizable_panel()
                                .size_range(px(200.)..Pixels::MAX)
                                .child(div().size_full().child(preview.clone())),
                        )
                        .into_any_element()
                }
                _ => self.render_code_editor(doc, editor, cx),
            },
        }
    }

    /// The code editor, a right-click target over its gutter ("Annotate with Git Blame"), and,
    /// while annotating, the blame column to the left of the gutter.
    fn render_code_editor(
        &self,
        doc: &DocumentTab,
        editor: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().downgrade();
        let mono_size = f32::from(cx.theme().mono_font_size);
        let digits = editor.read(cx).text().lines_len().max(1).to_string().len().max(3) as f32;
        // Approximates gpui-kit's gutter: left inset, change-bar strip, digits, gap, fold lane.
        let gutter_width = px(6. + 4. + digits * mono_size * 0.62 + 6. + 18.);

        let editor_el = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                Editor::new(editor)
                    .h(relative(1.))
                    .w_full()
                    .small()
                    .bordered(false)
                    .readonly(doc.readonly),
            )
            .child(
                div()
                    .id("editor-gutter-menu-target")
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(gutter_width)
                    .context_menu(gutter_menu_builder(view.clone(), doc.path.clone(), doc.annotate)),
            );

        let groups = match &doc.blame_cache {
            TabBlameCache::Loaded(groups) if doc.annotate => Some(groups),
            _ => None,
        };
        match groups {
            Some(groups) => h_flex()
                .size_full()
                .child(self.render_blame_column(doc, editor, groups, cx))
                .child(editor_el)
                .into_any_element(),
            None => editor_el.into_any_element(),
        }
    }

    /// Blame annotations aligned to the editor's visible rows (date + author on the first line
    /// of each commit group). Clicking an annotation shows its commit in the Git log.
    fn render_blame_column(
        &self,
        doc: &DocumentTab,
        editor: &Entity<EditorState>,
        groups: &[BlameGroup],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = cx.entity().downgrade();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let warning = theme.warning;
        let alt_bg = theme.muted.alpha(if theme.is_dark() { 0.22 } else { 0.38 });
        let hover_bg = theme.list_hover;
        let border = theme.border;
        let bg = theme.background;
        let mono = theme.mono_font_family.clone();

        let state = editor.read(cx);
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some(line_height) = state.line_height() {
            let lh = f32::from(line_height);
            let scroll_y = f32::from(state.scroll_offset().y);
            let display_map = state.display_map();
            let total_rows = display_map.wrap_row_count();
            let visible = state.visible_row_range().map_or(0, |r| r.len());
            let first_row = ((-scroll_y) / lh).floor().max(0.) as usize;
            let end_row = (first_row + visible + 3).min(total_rows);
            for row in first_row..end_row {
                let line = display_map.display_row_to_buffer_line(row);
                let group_ix = groups.partition_point(|g| g.line_range.end <= line);
                let Some(group) = groups.get(group_ix).filter(|g| g.line_range.contains(&line)) else {
                    continue;
                };
                let commit = &group.commit;
                let show_label = line == group.line_range.start
                    && display_map.buffer_line_to_display_row(line) == row;
                let date = format_blame_date(commit.author_time, &commit.author_tz);
                let short_oid: String = commit.oid.chars().take(8).collect();
                let tooltip: SharedString = if commit.is_uncommitted {
                    "Not committed yet".into()
                } else {
                    format!("{} · {date} · {short_oid}\n{}", commit.author, commit.summary).into()
                };
                let oid = commit.oid.clone();
                let is_uncommitted = commit.is_uncommitted;
                let view_click = view.clone();

                rows.push(
                    h_flex()
                        .id(("blame-annotation", row))
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(EDITOR_ROW_TOP_INSET + row as f32 * lh + scroll_y))
                        .h(line_height)
                        .px_2()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .when(group_ix % 2 == 1, |r| r.bg(alt_bg))
                        .hover(|r| r.bg(hover_bg))
                        .when(show_label, |r| {
                            if is_uncommitted {
                                r.child(div().text_color(warning).child("Not Committed Yet"))
                            } else {
                                r.child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(mono.clone())
                                        .text_color(muted)
                                        .child(date),
                                )
                                .child(div().min_w_0().truncate().child(commit.author.clone()))
                            }
                        })
                        .when(!is_uncommitted, |r| {
                            r.cursor_pointer().on_click(move |_, _window, cx| {
                                let _ = view_click.update(cx, |_this, cx| {
                                    cx.emit(EditorTabsEvent::OpenCommitRequested(oid.clone()));
                                });
                            })
                        })
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .into_any_element(),
                );
            }
        }

        div()
            .id("blame-annotation-column")
            .relative()
            .w(BLAME_COLUMN_WIDTH)
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(bg)
            .border_r_1()
            .border_color(border)
            .children(rows)
            .context_menu(gutter_menu_builder(view, doc.path.clone(), true))
            .into_any_element()
    }

    fn force_close_tab(&mut self, tab_id: &TabId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|t| &t.id == tab_id) else {
            return;
        };

        // Dropping the `CenterTab` immediately releases its `Entity<EditorState>` buffer.
        self.tabs.remove(ix);

        if self.tabs.is_empty() {
            self.active_index = None;
        } else if let Some(active) = self.active_index {
            if ix < active {
                self.active_index = Some(active - 1);
            } else if ix == active {
                self.active_index = Some(ix.min(self.tabs.len() - 1));
            }
        }

        let mut deferred_to_load: Option<(PathBuf, u64)> = None;
        let mut gutter_to_recompute: Option<PathBuf> = None;
        let mut focus_custom: Option<FocusHandle> = None;
        let mut focus_panel_fallback = false;
        if let Some(new_active) = self.active_index {
            match &mut self.tabs[new_active].kind {
                TabKind::Document(doc) => match &doc.body {
                    DocumentBody::Deferred => {
                        let seq = self.next_load_seq;
                        self.next_load_seq = self.next_load_seq.wrapping_add(1);
                        doc.body = DocumentBody::Loading;
                        doc.load_seq = seq;
                        deferred_to_load = Some((doc.path.clone(), seq));
                        focus_panel_fallback = true;
                    }
                    DocumentBody::Editable { editor, .. } => {
                        if doc.markdown_mode != MarkdownViewMode::Preview {
                            editor.update(cx, |state, cx| state.focus(window, cx));
                        }
                        if doc.gutter_dirty && self.git_repo.is_some() {
                            doc.gutter_dirty = false;
                            gutter_to_recompute = Some(doc.path.clone());
                        }
                    }
                    DocumentBody::LargeFile { view } => {
                        focus_custom = Some(view.focus_handle(cx));
                    }
                    _ => {
                        focus_panel_fallback = true;
                    }
                },
                TabKind::Custom(custom) => {
                    if let Some(handle) = &custom.focus_handle {
                        focus_custom = Some(handle.clone());
                    } else {
                        focus_panel_fallback = true;
                    }
                }
            }
            if self.ensure_markdown_preview_for_tab(new_active, false, window, cx)
                && let Some(TabKind::Document(doc)) = self.tabs.get(new_active).map(|t| &t.kind)
                && doc.markdown_mode == MarkdownViewMode::Preview
                && let Some(preview) = &doc.markdown_preview
            {
                focus_custom = Some(preview.focus_handle(cx));
            }
        } else {
            focus_panel_fallback = true;
        }

        if let Some(handle) = focus_custom {
            window.focus(&handle, cx);
        } else if focus_panel_fallback {
            window.focus(&self.focus_handle, cx);
        }

        if let Some((path, seq)) = deferred_to_load {
            self.spawn_load_document(path, seq, false, None, window, cx);
        }
        if let Some(path) = gutter_to_recompute {
            self.recompute_tab_gutter_now(&path, false, cx);
        }

        cx.emit(EditorTabsEvent::ActiveTabChanged(self.active_file_path()));
        cx.emit(EditorTabsEvent::StatusChanged);
        cx.emit(EditorTabsEvent::TabsChanged);
        self.ensure_active_tab_blame(cx);
        cx.notify();
    }

    fn mark_tab_deleted(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        if let TabKind::Document(doc) = &mut self.tabs[ix].kind
            && !doc.deleted_on_disk
        {
            doc.deleted_on_disk = true;
            if self.active_index == Some(ix) {
                cx.emit(EditorTabsEvent::StatusChanged);
            }
            cx.notify();
        }
    }

    fn handle_external_modification(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };

        let (is_dirty, conflict_already_open) = match &self.tabs[ix].kind {
            TabKind::Document(doc) => (doc.dirty, doc.external_conflict_open),
            TabKind::Custom(_) => return,
        };

        if !is_dirty {
            let load_seq = self.alloc_load_seq();
            if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
                doc.load_seq = load_seq;
                doc.deleted_on_disk = false;
            }
            self.spawn_load_document(path.to_path_buf(), load_seq, true, None, window, cx);
            return;
        }

        if conflict_already_open {
            return;
        }
        if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
            doc.external_conflict_open = true;
            doc.deleted_on_disk = false;
        }

        let file_name = file_name_str(path);
        let reload_path = path.to_path_buf();
        let keep_path = path.to_path_buf();
        let view_reload = cx.entity().downgrade();
        let view_keep = view_reload.clone();

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let view_reload = view_reload.clone();
            let view_keep = view_keep.clone();
            let reload_path = reload_path.clone();
            let keep_path = keep_path.clone();
            let file_name = file_name.clone();

            dialog
                .title("File Changed on Disk")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(format!(
                            "\"{file_name}\" was modified externally while you have unsaved changes."
                        ))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("Reload from disk to discard your local edits, or keep your buffer."),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("ext-change-reload")
                                .danger()
                                .label("Reload from Disk")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_reload.update(cx, |this, cx| {
                                        this.force_reload_from_disk(&reload_path, window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("ext-change-keep")
                                .primary()
                                .label("Keep My Changes")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = view_keep.update(cx, |this, cx| {
                                        this.accept_external_snapshot_keep_dirty(&keep_path, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn force_reload_from_disk(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self
            .tabs
            .iter()
            .position(|t| matches!(&t.id, TabId::File(p) if p == path))
        else {
            return;
        };
        let load_seq = self.alloc_load_seq();
        if let TabKind::Document(doc) = &mut self.tabs[ix].kind {
            doc.dirty = false;
            doc.external_conflict_open = false;
            doc.load_seq = load_seq;
        }
        self.spawn_load_document(path.to_path_buf(), load_seq, true, None, window, cx);
    }

    fn accept_external_snapshot_keep_dirty(&mut self, path: &Path, cx: &mut Context<Self>) {
        let path_owned = path.to_path_buf();
        let path_for_bg = path_owned.clone();
        cx.spawn(async move |this, cx| {
            let snap = cx
                .background_spawn(async move { FileSnapshot::capture(&path_for_bg).ok() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(ix) = this
                    .tabs
                    .iter()
                    .position(|t| matches!(&t.id, TabId::File(p) if p == &path_owned))
                    && let TabKind::Document(doc) = &mut this.tabs[ix].kind
                {
                    doc.external_conflict_open = false;
                    if let Some(snap) = snap {
                        doc.snapshot = Some(snap);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn display_rel_path(&self, abs_path: &Path) -> SharedString {
        if let Some(root) = &self.workspace_root
            && let Ok(rel) = abs_path.strip_prefix(root)
        {
            return rel.display().to_string().into();
        }
        abs_path.display().to_string().into()
    }

    /// Computes clean tab labels, adding parent directory disambiguation when two open
    /// files share the same filename.
    fn compute_tab_labels(&self) -> Vec<SharedString> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        for tab in &self.tabs {
            if let TabKind::Document(doc) = &tab.kind {
                *counts.entry(file_name_str(&doc.path)).or_insert(0) += 1;
            }
        }

        self.tabs
            .iter()
            .map(|tab| match &tab.kind {
                TabKind::Custom(custom) => custom.title.clone(),
                TabKind::Document(doc) => {
                    let base = file_name_str(&doc.path);
                    if counts.get(&base).copied().unwrap_or(0) > 1 {
                        let parent = doc
                            .path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("");
                        if !parent.is_empty() {
                            return format!("{parent}/{base}").into();
                        }
                    }
                    base.into()
                }
            })
            .collect()
    }

    fn render_empty_state(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let card_bg = theme.muted;
        let no_folder = self.workspace_root.is_none();

        let shortcut_row = |keys: &'static str, desc: &'static str| {
            h_flex()
                .justify_between()
                .gap_6()
                .w(px(280.))
                .text_xs()
                .child(div().text_color(muted).child(desc))
                .child(
                    div()
                        .px_1p5()
                        .py_0p5()
                        .rounded(px(4.))
                        .bg(card_bg)
                        .border_1()
                        .border_color(border)
                        .font_family(theme.mono_font_family.clone())
                        .child(keys),
                )
        };

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(muted)
                    .child("Vinner Editor"),
            )
            .when(no_folder, |col| {
                col.child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("Open a file or folder to browse, edit, search, and inspect Git history."),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("empty-state-open-file")
                                .small()
                                .icon(IconName::File)
                                .label("Open File…")
                                .on_click(cx.listener(|_this, _, _window, cx| {
                                    cx.emit(EditorTabsEvent::OpenFileRequested);
                                })),
                        )
                        .child(
                            Button::new("empty-state-open-folder")
                                .primary()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Open Folder…")
                                .on_click(cx.listener(|_this, _, _window, cx| {
                                    cx.emit(EditorTabsEvent::OpenFolderRequested);
                                })),
                        ),
                )
            })
            .child(
                v_flex()
                    .gap_2()
                    .mt_2()
                    .when(!no_folder, |col| {
                        col.child(shortcut_row("⌘P", "Quick Open File"))
                            .child(shortcut_row("⌘⇧F", "Search in Workspace"))
                    })
                    .child(shortcut_row("⇧⌘O", "Open File"))
                    .child(shortcut_row("⌘O", "Open Folder"))
                    .child(shortcut_row("⌘B", "Toggle Sidebar"))
                    .child(shortcut_row("⌘K ⌘T", "Select Theme"))
                    .child(shortcut_row("⌘,", "Open Settings")),
            )
    }

    fn render_placeholder_view(
        &self,
        icon: IconName,
        title: SharedString,
        detail: SharedString,
        path_text: SharedString,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .child(Icon::new(icon).large().text_color(muted))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(title),
            )
            .child(div().text_xs().text_color(muted).child(detail))
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .font_family(theme.mono_font_family.clone())
                    .child(path_text),
            )
    }
}

impl Focusable for EditorTabsPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for EditorTabsPanel {
    fn panel_name(&self) -> &'static str {
        EDITOR_TABS_PANEL_NAME
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for EditorTabsPanel {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Editor".into())
    }

    fn title_bar(&self, _cx: &App) -> bool {
        // EditorTabsPanel renders its own multi-tab bar chrome.
        false
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for EditorTabsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let tab_bar_bg = theme.tab_bar;
        let warning = theme.warning;
        let danger = theme.danger;
        let muted = theme.muted_foreground;
        let info_bg = theme.muted;

        let labels = self.compute_tab_labels();
        let active_ix = self.active_index;
        let view = cx.entity().clone();
        let show_sidebar_btn = !self.sidebar_open;

        let mut tab_bar = TabBar::new("editor-center-tabs")
            .w_full()
            .h(px(32.))
            .track_scroll(&self.tab_scroll_handle);

        if show_sidebar_btn {
            tab_bar = tab_bar.prefix(
                h_flex()
                    .h_full()
                    .items_center()
                    .px_1p5()
                    .bg(tab_bar_bg)
                    .border_b_1()
                    .border_r_1()
                    .border_color(border)
                    .child(
                        Button::new("tabs-open-sidebar")
                            .icon(IconName::PanelLeftOpen)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .tooltip("Show Sidebar (⌘B)")
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(EditorTabsEvent::ToggleSidebarRequested);
                            })),
                    ),
            );
        }

        for (ix, (tab, label)) in self.tabs.iter().zip(labels).enumerate() {
            let tab_id = tab.id.clone();
            let selected = active_ix == Some(ix);
            let icon_fallback = if selected { theme.foreground } else { muted };
            let (icon_el, is_dirty, is_deleted) = match &tab.kind {
                TabKind::Document(doc) => (
                    crate::file_icons::render_file_icon(&doc.path, px(15.), icon_fallback),
                    doc.dirty,
                    doc.deleted_on_disk,
                ),
                TabKind::Custom(custom) => (
                    custom
                        .icon
                        .map(Icon::new)
                        .unwrap_or_else(|| Icon::new(IconName::FileText))
                        .small()
                        .text_color(icon_fallback)
                        .into_any_element(),
                    false,
                    false,
                ),
            };
            let git_color = match &tab.kind {
                TabKind::Document(doc) => self.effective_git_status(doc).map(|s| s.color(cx)),
                TabKind::Custom(_) => None,
            };
            let view_select = view.clone();
            let view_close = view.clone();
            let view_context = view.clone();
            let tab_id_close = tab_id.clone();

            tab_bar = tab_bar.child(
                Tab::new()
                    .selected(selected)
                    .on_mouse_down(MouseButton::Right, move |_, _window, cx| {
                        view_context.update(cx, |this, _| {
                            this.context_menu_tab = Some(tab_id.clone());
                        });
                    })
                    .prefix(icon_el)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(div().when_some(git_color, |d, c| d.text_color(c)).child(label))
                            .when(is_dirty, |row| {
                                row.child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(warning),
                                )
                            })
                            .when(is_deleted, |row| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(danger)
                                        .child("!"),
                                )
                            }),
                    )
                    .suffix(
                        Button::new(("editor-close-tab", ix))
                            .icon(IconName::Close)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                view_close.update(cx, |this, cx| {
                                    this.request_close_tab(tab_id_close.clone(), window, cx);
                                });
                            }),
                    )
                    .on_click(move |_, window, cx| {
                        view_select.update(cx, |this, cx| {
                            this.activate_tab(ix, window, cx);
                        });
                    }),
            );
        }

        // Active editor-tab toolbar actions: Markdown mode switcher (Source / Split / Preview)
        // and Git actions (Blame & File History).
        let active_markdown_mode: Option<MarkdownViewMode> = self.active_tab().and_then(|tab| {
            let TabKind::Document(doc) = &tab.kind else {
                return None;
            };
            (is_markdown_document(doc) && matches!(doc.body, DocumentBody::Editable { .. }))
                .then_some(doc.markdown_mode)
        });
        let active_git_file: Option<PathBuf> = self.active_tab().and_then(|tab| {
            let TabKind::Document(doc) = &tab.kind else {
                return None;
            };
            let repo = self.git_repo.as_ref()?;
            repo_rel_path(repo, &doc.path).map(|_| doc.path.clone())
        });
        if active_markdown_mode.is_some() || active_git_file.is_some() {
            let has_both = active_markdown_mode.is_some() && active_git_file.is_some();
            tab_bar = tab_bar.suffix(
                h_flex()
                    .h_full()
                    .items_center()
                    .gap_0p5()
                    .px_1p5()
                    .bg(tab_bar_bg)
                    .border_b_1()
                    .border_l_1()
                    .border_color(border)
                    .when_some(active_markdown_mode, |row, mode| {
                        row.child(
                            Button::new("tabs-md-source")
                                .icon(Icon::new(assets::IconName::Code).small())
                                .small()
                                .ghost()
                                .selected(mode == MarkdownViewMode::Source)
                                .tab_stop(false)
                                .tooltip("Markdown: Source")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_active_markdown_mode(
                                        MarkdownViewMode::Source,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("tabs-md-split")
                                .icon(Icon::new(assets::IconName::Columns2).small())
                                .small()
                                .ghost()
                                .selected(mode == MarkdownViewMode::Split)
                                .tab_stop(false)
                                .tooltip("Markdown: Split Preview (⌘K V)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_active_markdown_mode(
                                        MarkdownViewMode::Split,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            Button::new("tabs-md-preview")
                                .icon(Icon::new(assets::IconName::Eye).small())
                                .small()
                                .ghost()
                                .selected(mode == MarkdownViewMode::Preview)
                                .tab_stop(false)
                                .tooltip("Markdown: Preview (⇧⌘V)")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_active_markdown_mode(
                                        MarkdownViewMode::Preview,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
                    .when(has_both, |row| {
                        row.child(div().w(px(1.)).h(px(14.)).mx_0p5().bg(border))
                    })
                    .when_some(active_git_file, |row, git_file| {
                        let path_blame = git_file.clone();
                        let path_history = git_file;
                        row.child(
                            Button::new("tabs-git-blame")
                                .icon(Icon::new(assets::IconName::GitCommitHorizontal).small())
                                .small()
                                .ghost()
                                .tab_stop(false)
                                .tooltip("Git: Blame File")
                                .on_click(cx.listener(move |_this, _, _window, cx| {
                                    cx.emit(EditorTabsEvent::OpenBlameRequested(
                                        path_blame.clone(),
                                    ));
                                })),
                        )
                        .child(
                            Button::new("tabs-git-file-history")
                                .icon(Icon::new(assets::IconName::Clock).small())
                                .small()
                                .ghost()
                                .tab_stop(false)
                                .tooltip("Git: File History")
                                .on_click(cx.listener(move |_this, _, _window, cx| {
                                    cx.emit(EditorTabsEvent::OpenFileHistoryRequested(
                                        path_history.clone(),
                                    ));
                                })),
                        )
                    }),
            );
        }

        let body_element: AnyElement = match self.active_tab() {
            None => self.render_empty_state(cx).into_any_element(),
            Some(tab) => match &tab.kind {
                TabKind::Custom(custom) => div()
                    .size_full()
                    .child(custom.view.clone())
                    .into_any_element(),
                TabKind::Document(doc) => {
                    let banner: Option<(Hsla, SharedString, bool)> = if doc.deleted_on_disk {
                        Some((
                            danger,
                            "This file was deleted on disk. Press ⌘S to recreate it.".into(),
                            false,
                        ))
                    } else if doc
                        .meta
                        .as_ref()
                        .is_some_and(|m| m.size_class == FileSizeClass::Large)
                    {
                        let size_text = format_bytes(doc.meta.as_ref().map_or(0, |m| m.size_bytes));
                        Some((
                            warning,
                            format!("Large file ({size_text}) — opened read-only without syntax highlighting.")
                                .into(),
                            false,
                        ))
                    } else {
                        doc.meta
                            .as_ref()
                            .map(|m| m.encoding)
                            .filter(|e| e.had_decoding_errors())
                            .map(|enc| {
                                (
                                    warning,
                                    format!(
                                        "Decoded as {enc} with invalid byte sequences (read-only). Reopen with another encoding to view or edit."
                                    )
                                    .into(),
                                    true,
                                )
                            })
                    };

                    let content_el: AnyElement = match &doc.body {
                        DocumentBody::Loading | DocumentBody::Deferred => self
                            .render_placeholder_view(
                                IconName::Loader,
                                "Loading file…".into(),
                                "".into(),
                                self.display_rel_path(&doc.path),
                                cx,
                            )
                            .into_any_element(),
                        DocumentBody::Binary { size_bytes } => self
                            .render_placeholder_view(
                                IconName::File,
                                "Binary file cannot be edited".into(),
                                format!("File size: {}", format_bytes(*size_bytes)).into(),
                                self.display_rel_path(&doc.path),
                                cx,
                            )
                            .into_any_element(),
                        DocumentBody::LargeFile { view } => view.clone().into_any_element(),
                        DocumentBody::TooLarge {
                            size_bytes,
                            encoding,
                        } => self
                            .render_placeholder_view(
                                IconName::TriangleAlert,
                                format!("Large {encoding} files can't be shown").into(),
                                format!(
                                    "File size: {}. The large-file viewer supports UTF-8, GBK and other ASCII-compatible encodings.",
                                    format_bytes(*size_bytes)
                                )
                                .into(),
                                self.display_rel_path(&doc.path),
                                cx,
                            )
                            .into_any_element(),
                        DocumentBody::Error { message } => self
                            .render_placeholder_view(
                                IconName::CircleX,
                                "Could not open file".into(),
                                message.clone().into(),
                                self.display_rel_path(&doc.path),
                                cx,
                            )
                            .into_any_element(),
                        DocumentBody::Editable { editor, .. } => {
                            self.render_editable_document(doc, editor, cx)
                        }
                    };

                    v_flex()
                        .size_full()
                        .when_some(banner, |col, (accent, msg, show_reopen_btn)| {
                            col.child(
                                h_flex()
                                    .w_full()
                                    .px_3()
                                    .py_1()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .bg(info_bg)
                                    .border_b_1()
                                    .border_color(border)
                                    .text_xs()
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Icon::new(IconName::Info)
                                                    .small()
                                                    .text_color(accent),
                                            )
                                            .child(div().truncate().child(msg)),
                                    )
                                    .when(show_reopen_btn, |row| {
                                        row.child(
                                            Button::new("lossy-banner-reopen-encoding")
                                                .small()
                                                .primary()
                                                .label("Reopen with Encoding…")
                                                .on_click(cx.listener(|_this, _, _window, cx| {
                                                    cx.emit(
                                                        EditorTabsEvent::ReopenWithEncodingRequested,
                                                    );
                                                })),
                                        )
                                    }),
                            )
                        })
                        .child(v_flex().flex_1().min_h_0().w_full().child(content_el))
                        .into_any_element()
                }
            },
        };

        v_flex()
            .id("vinner-editor-tabs-panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .when((!self.tabs.is_empty() || show_sidebar_btn) && !self.single_file, |col| {
                let view_menu = view.clone();
                col.child(
                    div()
                        .id("editor-tab-strip")
                        .w_full()
                        .child(tab_bar)
                        .context_menu(move |menu, _window, cx| {
                            Self::build_tab_context_menu(&view_menu, menu, cx)
                        }),
                )
            })
            .child(v_flex().flex_1().min_h_0().w_full().child(body_element))
    }
}

/// Selects and scrolls `editor` to the UTF-8 byte range specified by `jump`.
///
/// Schedules a follow-up `set_selected_range` on the next frame so freshly-opened
/// editors (whose `last_layout` is populated on first paint) also scroll into view.
fn apply_match_jump_to_editor(
    editor: &Entity<EditorState>,
    jump: MatchJumpTarget,
    window: &mut Window,
    cx: &mut App,
) {
    let range = editor.update(cx, |state, cx| {
        let range = compute_match_byte_range(
            state.text(),
            jump.line_number,
            jump.byte_start,
            jump.byte_end,
        );
        state.set_selected_range(range.clone(), cx);
        state.focus(window, cx);
        range
    });

    let weak = editor.downgrade();
    window.on_next_frame(move |_window, cx| {
        let _ = weak.update(cx, |state, cx| {
            state.set_selected_range(range, cx);
        });
    });
}

pub(crate) fn compute_match_byte_range(
    rope: &Rope,
    line_number: u64,
    byte_start: usize,
    byte_end: usize,
) -> std::ops::Range<usize> {
    let lines_len = rope.lines_len();
    if lines_len == 0 {
        return 0..0;
    }
    let line_idx = (line_number as usize)
        .saturating_sub(1)
        .min(lines_len.saturating_sub(1));
    let line_start = rope.line_start_offset(line_idx);
    let line_end = rope.line_end_offset(line_idx).min(rope.len());
    let abs_start = line_start.saturating_add(byte_start).min(line_end);
    let abs_end = line_start.saturating_add(byte_end).clamp(abs_start, line_end);
    abs_start..abs_end
}

pub(crate) fn lookup_line_blame(groups: &[BlameGroup], line_idx: usize) -> Option<LineBlameStatus> {
    let pos = groups.partition_point(|g| g.line_range.end <= line_idx);
    let group = groups.get(pos)?;
    if !group.line_range.contains(&line_idx) {
        return None;
    }
    if group.commit.is_uncommitted {
        return Some(LineBlameStatus {
            label: "You · Uncommitted".into(),
            tooltip: "Uncommitted local edits (click to open Blame view)".into(),
        });
    }
    let rel = format_relative_time(group.commit.author_time);
    let short_oid = &group.commit.oid[..group.commit.oid.len().min(7)];
    let summary = group.commit.summary.trim();
    let label = if summary.is_empty() {
        format!("{}, {}", group.commit.author, rel)
    } else {
        format!("{}, {} · {}", group.commit.author, rel, summary)
    };
    let tooltip = format!(
        "{short_oid} — {}, {}\n{summary}\n(Click to open Blame view)",
        group.commit.author, rel
    );
    Some(LineBlameStatus {
        label: label.into(),
        tooltip: tooltip.into(),
    })
}

fn canonicalize_or_keep(path: PathBuf) -> PathBuf {
    path.canonicalize().unwrap_or(path)
}

/// settings.toml is applied the moment it is saved, so saving half-typed values automatically
/// could rescale or break the UI; it is only saved with ⌘S.
fn is_settings_file(path: &Path) -> bool {
    vinner_core::default_config_dir().is_some_and(|dir| {
        let settings = vinner_core::settings_path(&dir);
        path == settings || settings.canonicalize().is_ok_and(|canon| path == canon)
    })
}

/// `Some(differs_from_head)` for a document with unsaved edits whose file exists in `HEAD`;
/// `None` when the buffer matches disk (Git status is authoritative) or there is no `HEAD` base.
fn unsaved_buffer_differs(doc: &DocumentTab) -> Option<bool> {
    (doc.dirty && matches!(doc.git_head_blob, Some(Some(_))))
        .then_some(!doc.last_gutter_markers.is_empty())
}

/// Above this size soft wrap and code folding are off: both walk every line when the document
/// loads and on each re-layout, which dominates open time and memory for big data files.
const HEAVY_DOCUMENT_BYTES: usize = 2 * 1024 * 1024;

const BLAME_COLUMN_WIDTH: Pixels = px(200.);
/// Top inset of code rows inside a `.small()` editor (gpui-kit `Size::Small.input_py()`).
const EDITOR_ROW_TOP_INSET: f32 = 2.;

/// Right-click menu of the editor gutter and of the blame annotation column.
fn gutter_menu_builder(
    view: WeakEntity<EditorTabsPanel>,
    path: PathBuf,
    annotating: bool,
) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
    move |menu, _window, _cx| {
        let view = view.clone();
        let path = path.clone();
        let label = if annotating {
            "Close Annotations"
        } else {
            "Annotate with Git Blame"
        };
        menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
            let _ = view.update(cx, |this, cx| this.toggle_annotate(&path, window, cx));
        }))
    }
}

/// `YYYY/MM/DD` in the author's own timezone (e.g. `"+0800"`), as PyCharm's annotations show.
fn format_blame_date(unix_ts: i64, tz: &str) -> String {
    let (year, month, day) = civil_from_days((unix_ts + parse_tz_offset(tz).unwrap_or(0)).div_euclid(86_400));
    format!("{year:04}/{month:02}/{day:02}")
}

fn parse_tz_offset(tz: &str) -> Option<i64> {
    let sign = match tz.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits = tz.get(1..5)?;
    let hours: i64 = digits.get(..2)?.parse().ok()?;
    let minutes: i64 = digits.get(2..)?.parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)` (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn file_name_str(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// Normalizes a Git index blob to match the UTF-8, LF-normalized, BOM-stripped text held inside
/// `EditorState` (so non-UTF-8 encodings such as GBK, CRLF, or UTF-8 BOM files don't produce
/// false whole-file gutter diffs).
fn normalize_index_blob_for_editor(
    raw: Vec<u8>,
    encoding: TextEncoding,
    line_ending: LineEnding,
    has_bom: bool,
) -> Vec<u8> {
    let utf8_bytes = if encoding.base_encoding() == TextEncoding::Utf8 {
        raw
    } else {
        decode_bytes_with_encoding(&raw, encoding).into_bytes()
    };

    let mut slice: &[u8] = &utf8_bytes;
    if has_bom && let Some(stripped) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = stripped;
    }
    if line_ending == LineEnding::Crlf || line_ending == LineEnding::Mixed {
        let mut out = Vec::with_capacity(slice.len());
        let mut i = 0;
        while i < slice.len() {
            if slice[i] == b'\r' && slice.get(i + 1) == Some(&b'\n') {
                out.push(b'\n');
                i += 2;
            } else {
                out.push(slice[i]);
                i += 1;
            }
        }
        out
    } else if slice.len() == utf8_bytes.len() {
        utf8_bytes
    } else {
        slice.to_vec()
    }
}

/// Maps 0-based line [`GutterMarker`]s into UTF-8 byte ranges for gpui-kit's
/// [`GutterDecoration`] and left-lane [`OverviewRulerDecoration`].
pub(crate) fn markers_to_decorations(
    rope: &Rope,
    markers: &[GutterMarker],
    created: Hsla,
    modified: Hsla,
    deleted: Hsla,
) -> (Vec<GutterDecoration>, Vec<OverviewRulerDecoration>) {
    let mut gutter = Vec::with_capacity(markers.len());
    let mut overview = Vec::with_capacity(markers.len());
    let lines_len = rope.lines_len();
    let total_len = rope.len();

    for marker in markers {
        match marker {
            GutterMarker::Added { lines } | GutterMarker::Modified { lines } => {
                if lines.is_empty() || lines.start >= lines_len {
                    continue;
                }
                let start = rope.line_start_offset(lines.start).min(total_len);
                let end = if lines.end < lines_len {
                    rope.line_start_offset(lines.end).min(total_len)
                } else {
                    total_len
                };
                if start >= end {
                    continue;
                }
                let color = match marker {
                    GutterMarker::Added { .. } => created,
                    GutterMarker::Modified { .. } => modified,
                    GutterMarker::Deleted { .. } => unreachable!(),
                };
                let range = start..end;
                gutter.push(GutterDecoration::new(range.clone()).with_color(color));
                overview.push(
                    OverviewRulerDecoration::new(range)
                        .with_lane(OverviewRulerLane::Left)
                        .with_color(color),
                );
            }
            GutterMarker::Deleted { boundary_index, .. } => {
                let offset = if *boundary_index < lines_len {
                    rope.line_start_offset(*boundary_index).min(total_len)
                } else {
                    total_len
                };
                let range = offset..offset;
                gutter.push(GutterDecoration::new(range.clone()).with_color(deleted));
                overview.push(
                    OverviewRulerDecoration::new(range)
                        .with_lane(OverviewRulerLane::Left)
                        .with_color(deleted),
                );
            }
        }
    }

    (gutter, overview)
}

fn is_markdown_document(doc: &DocumentTab) -> bool {
    doc.language == Some("markdown") || detect_language(&doc.path) == Some("markdown")
}

fn next_mode_for_preview_toggle(current: MarkdownViewMode) -> MarkdownViewMode {
    match current {
        MarkdownViewMode::Preview => MarkdownViewMode::Source,
        MarkdownViewMode::Source | MarkdownViewMode::Split => MarkdownViewMode::Preview,
    }
}

fn next_mode_for_split_toggle(current: MarkdownViewMode) -> MarkdownViewMode {
    match current {
        MarkdownViewMode::Split => MarkdownViewMode::Source,
        MarkdownViewMode::Source | MarkdownViewMode::Preview => MarkdownViewMode::Split,
    }
}

/// Validates that `current_slice` is a GFM task marker (`[ ]`, `[x]`, or `[X]`) and returns the
/// replacement marker for `checked`, preventing stale ranges from corrupting unrelated text.
fn task_marker_replacement(current_slice: &str, checked: bool) -> Option<&'static str> {
    match (current_slice, checked) {
        ("[ ]", true) => Some("[x]"),
        ("[x]" | "[X]", false) => Some("[ ]"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MarkdownViewMode, compute_match_byte_range, lookup_line_blame, markers_to_decorations,
        next_mode_for_preview_toggle, next_mode_for_split_toggle, normalize_index_blob_for_editor,
        task_marker_replacement,
    };
    use gpui_kit::component::input::{OverviewRulerLane, Rope};
    use vinner_core::{LineEnding, TextEncoding};
    use vinner_diff::{compute_gutter_markers, compute_gutter_markers_bytes};
    use vinner_git::{BlameCommit, BlameGroup};

    #[test]
    fn normalizes_gbk_index_blob_so_clean_gbk_files_have_no_false_gutter_markers() {
        // GBK bytes for "中文第一行\n中文第二行\n"
        let gbk_bytes: Vec<u8> = vec![
            0xD6, 0xD0, 0xCE, 0xC4, 0xB5, 0xDA, 0xD2, 0xBB, 0xD0, 0xD0, b'\n',
            0xD6, 0xD0, 0xCE, 0xC4, 0xB5, 0xDA, 0xB6, 0xFE, 0xD0, 0xD0, b'\n',
        ];
        let base = normalize_index_blob_for_editor(gbk_bytes, TextEncoding::Gbk, LineEnding::Lf, false);
        let editor_utf8 = "中文第一行\n中文第二行\n";
        assert!(compute_gutter_markers_bytes(&base, editor_utf8.as_bytes()).is_empty());

        let edited_utf8 = "中文第一行\n中文第二行（已修改）\n";
        let markers = compute_gutter_markers_bytes(&base, edited_utf8.as_bytes());
        assert_eq!(markers.len(), 1);
    }

    #[test]
    fn computes_utf8_match_byte_range_with_cjk_and_clamping() {
        let text = "line one\n你好世界 rust 编辑器\nline three\n";
        let rope = Rope::from(text);
        let line2 = "你好世界 rust 编辑器";
        let start = line2.find("编辑器").unwrap();
        let end = start + "编辑器".len();

        let range = compute_match_byte_range(&rope, 2, start, end);
        assert_eq!(&text[range], "编辑器");

        // Out-of-bounds line or column clamps safely without panicking.
        let clamped = compute_match_byte_range(&rope, 999, 500, 900);
        assert!(clamped.start <= clamped.end && clamped.end <= text.len());
    }

    #[test]
    fn formats_blame_dates_in_the_author_timezone() {
        use super::{civil_from_days, format_blame_date};
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        // 2023-11-14 22:13:20 UTC
        assert_eq!(format_blame_date(1_700_000_000, "+0800"), "2023/11/15");
        assert_eq!(format_blame_date(1_700_000_000, "-0500"), "2023/11/14");
        assert_eq!(format_blame_date(1_700_000_000, "garbage"), "2023/11/14");
    }

    #[test]
    fn looks_up_line_blame_across_committed_and_uncommitted_groups() {
        let groups = vec![
            BlameGroup {
                line_range: 0..3,
                commit: BlameCommit {
                    oid: "abcdef1234567890".into(),
                    author: "Alice".into(),
                    author_mail: "alice@example.com".into(),
                    author_time: 1_700_000_000,
                    author_tz: "+0800".into(),
                    summary: "Initial commit".into(),
                    is_uncommitted: false,
                    is_boundary: false,
                },
            },
            BlameGroup {
                line_range: 3..5,
                commit: BlameCommit {
                    oid: "0000000000000000000000000000000000000000".into(),
                    author: "Not Committed Yet".into(),
                    author_mail: "".into(),
                    author_time: 0,
                    author_tz: "".into(),
                    summary: "".into(),
                    is_uncommitted: true,
                    is_boundary: false,
                },
            },
        ];

        let line1 = lookup_line_blame(&groups, 1).unwrap();
        assert!(line1.label.contains("Alice"));
        assert!(line1.label.contains("Initial commit"));

        let line4 = lookup_line_blame(&groups, 4).unwrap();
        assert_eq!(line4.label.as_ref(), "You · Uncommitted");

        assert!(lookup_line_blame(&groups, 5).is_none());
    }

    #[test]
    fn maps_added_modified_and_deleted_markers_including_cjk_to_utf8_byte_ranges() {
        let base = "删掉顶部\n保持一\n旧内容\n保持二\n删掉中间\n保持三\n";
        let current = "保持一\n新内容A\n新内容B\n保持二\n保持三\n新增末尾\n";
        let markers = compute_gutter_markers(base, current);
        let rope = Rope::from(current);

        let (gutter, overview) =
            markers_to_decorations(&rope, &markers, gpui_kit::green(), gpui_kit::yellow(), gpui_kit::red());
        assert_eq!(gutter.len(), markers.len());
        assert_eq!(overview.len(), markers.len());

        // 1. Deleted before line 0 -> empty range at 0..0
        assert_eq!(gutter[0].range(), &(0..0));
        assert_eq!(overview[0].lane(), OverviewRulerLane::Left);

        // 2. Modified lines 1..3 ("新内容A\n新内容B\n")
        let mod_range = gutter[1].range();
        assert_eq!(&current[mod_range.clone()], "新内容A\n新内容B\n");

        // 3. Deleted between line 3 ("保持二") and line 4 ("保持三")
        let del_mid = current.find("保持三").unwrap();
        assert_eq!(gutter[2].range(), &(del_mid..del_mid));

        // 4. Added line 5 ("新增末尾\n")
        let add_range = gutter[3].range();
        assert_eq!(&current[add_range.clone()], "新增末尾\n");
    }

    #[test]
    fn maps_eof_deletion_with_and_without_trailing_newline_to_document_end() {
        let base = "one\ntwo\nthree\n";
        let current = "one\ntwo\n";
        let markers = compute_gutter_markers(base, current);
        let rope = Rope::from(current);
        let (gutter, _) = markers_to_decorations(
            &rope,
            &markers,
            gpui_kit::green(),
            gpui_kit::yellow(),
            gpui_kit::red(),
        );
        assert_eq!(gutter.len(), 1);
        assert_eq!(gutter[0].range(), &(current.len()..current.len()));

        // Boundary beyond last line of a buffer without a trailing newline clamps to `total_len..total_len`.
        let no_nl = "one\ntwo";
        let rope_no_nl = Rope::from(no_nl);
        let eof_marker = [vinner_diff::GutterMarker::Deleted {
            after_line: Some(1),
            boundary_index: 2,
            deleted_line_count: 1,
        }];
        let (gutter_no_nl, _) = markers_to_decorations(
            &rope_no_nl,
            &eof_marker,
            gpui_kit::green(),
            gpui_kit::yellow(),
            gpui_kit::red(),
        );
        assert_eq!(gutter_no_nl.len(), 1);
        assert_eq!(gutter_no_nl[0].range(), &(no_nl.len()..no_nl.len()));
    }

    #[test]
    fn markdown_mode_toggles_and_task_marker_validation() {
        assert_eq!(
            next_mode_for_preview_toggle(MarkdownViewMode::Source),
            MarkdownViewMode::Preview
        );
        assert_eq!(
            next_mode_for_preview_toggle(MarkdownViewMode::Split),
            MarkdownViewMode::Preview
        );
        assert_eq!(
            next_mode_for_preview_toggle(MarkdownViewMode::Preview),
            MarkdownViewMode::Source
        );

        assert_eq!(
            next_mode_for_split_toggle(MarkdownViewMode::Source),
            MarkdownViewMode::Split
        );
        assert_eq!(
            next_mode_for_split_toggle(MarkdownViewMode::Preview),
            MarkdownViewMode::Split
        );
        assert_eq!(
            next_mode_for_split_toggle(MarkdownViewMode::Split),
            MarkdownViewMode::Source
        );

        assert_eq!(task_marker_replacement("[ ]", true), Some("[x]"));
        assert_eq!(task_marker_replacement("[x]", false), Some("[ ]"));
        assert_eq!(task_marker_replacement("[X]", false), Some("[ ]"));
        assert_eq!(task_marker_replacement("[x]", true), None);
        assert_eq!(task_marker_replacement("abc", true), None);
    }
}
