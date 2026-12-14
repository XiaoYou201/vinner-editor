use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel, PanelControl, PanelEvent},
    h_flex,
    list::ListItem,
    menu::PopupMenuItem,
    tree::{TreeEvent, TreeItem, TreeState, tree},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{FsTree, FsTreeEntry, FsTreeOptions, Settings, WatchBatch};
use vinner_git::{FileChangeKind, RepoStatus, StatusEntry};

/// Stable dock panel name used in `DockAreaState` persistence.
pub const FILE_TREE_PANEL_NAME: &str = "FileTreePanel";

const PLACEHOLDER_PREFIX: &str = "__vinner_placeholder__:";

/// Git status classification shown on file tree rows and aggregated onto ancestor folders.
///
/// Ordered by visual priority when multiple descendants in a directory have different states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileGitStatus {
    Untracked,
    Added,
    Renamed,
    Modified,
    Deleted,
    Conflicted,
}

impl FileGitStatus {
    pub(crate) fn from_entry(entry: &StatusEntry) -> Option<Self> {
        if entry.is_conflicted() {
            return Some(Self::Conflicted);
        }
        if entry.is_untracked() {
            return Some(Self::Untracked);
        }
        let map_kind = |kind: FileChangeKind| match kind {
            FileChangeKind::Added => Self::Added,
            FileChangeKind::Deleted => Self::Deleted,
            FileChangeKind::Renamed | FileChangeKind::Copied => Self::Renamed,
            FileChangeKind::Modified | FileChangeKind::TypeChanged => Self::Modified,
        };
        match (entry.staged.map(map_kind), entry.unstaged.map(map_kind)) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn badge(self) -> &'static str {
        match self {
            Self::Untracked => "U",
            Self::Added => "A",
            Self::Renamed => "R",
            Self::Modified => "M",
            Self::Deleted => "D",
            Self::Conflicted => "!",
        }
    }

    /// PyCharm palette: modified blue (same as the editor change bars), added green,
    /// unversioned (not yet `git add`-ed) red.
    pub(crate) fn color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        let status = &theme.highlight_theme.style.status;
        match self {
            Self::Untracked => theme.red,
            Self::Added => status.created(cx),
            Self::Modified | Self::Renamed => theme.blue,
            Self::Deleted => status.deleted(cx),
            Self::Conflicted => theme.danger,
        }
    }
}

/// Git status per absolute path; a path listed twice keeps its highest-priority state.
pub(crate) fn git_status_by_abs_path(
    repo_root: &Path,
    status: &RepoStatus,
) -> HashMap<PathBuf, FileGitStatus> {
    let canon_repo = repo_root
        .canonicalize()
        .unwrap_or_else(|_| repo_root.to_path_buf());
    let mut by_path: HashMap<PathBuf, FileGitStatus> = HashMap::new();
    for entry in &status.entries {
        let Some(file_status) = FileGitStatus::from_entry(entry) else {
            continue;
        };
        by_path
            .entry(canon_repo.join(&entry.path))
            .and_modify(|cur| *cur = (*cur).max(file_status))
            .or_insert(file_status);
    }
    by_path
}

/// Status of a file whose open buffer has unsaved edits, given whether the buffer differs from
/// `HEAD`. Only the modified/clean distinction follows the buffer; added, untracked, renamed,
/// deleted and conflicted states come from Git.
pub(crate) fn apply_buffer_override(
    git: Option<FileGitStatus>,
    buffer_differs_from_head: bool,
) -> Option<FileGitStatus> {
    match git {
        None | Some(FileGitStatus::Modified) => {
            buffer_differs_from_head.then_some(FileGitStatus::Modified)
        }
        other => other,
    }
}

pub(crate) fn apply_unsaved_buffers(
    by_path: &mut HashMap<PathBuf, FileGitStatus>,
    unsaved: &HashMap<PathBuf, bool>,
) {
    for (path, &differs) in unsaved {
        match apply_buffer_override(by_path.get(path).copied(), differs) {
            Some(status) => {
                by_path.insert(path.clone(), status);
            }
            None => {
                by_path.remove(path);
            }
        }
    }
}

/// Events emitted by [`FileTreePanel`] toward `WorkspaceView`.
#[allow(clippy::enum_variant_names)]
pub enum FileTreeEvent {
    OpenFile(PathBuf),
    OpenFileHistory(PathBuf),
    OpenBlameFile(PathBuf),
    OpenFileRequested,
    OpenFolderRequested,
}

#[derive(Clone)]
struct NodeMeta {
    abs_path: PathBuf,
    rel_path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    is_ignored: bool,
}

/// Lazy, gitignore-aware file explorer docked in the left dock.
///
/// All directory reads run via `cx.background_spawn` on [`vinner_core::FsTree`].
/// Refreshing from [`WatchBatch`] only re-reads directories that are currently
/// loaded/expanded.
pub struct FileTreePanel {
    root: Option<PathBuf>,
    fs_tree: Option<Arc<FsTree>>,
    entries_by_dir: HashMap<PathBuf, Vec<FsTreeEntry>>,
    expanded_dirs: HashSet<PathBuf>,
    loading_dirs: HashSet<PathBuf>,
    meta_by_id: HashMap<SharedString, NodeMeta>,
    file_git_status: HashMap<SharedString, FileGitStatus>,
    dir_git_status: HashMap<SharedString, FileGitStatus>,
    has_git_repo: bool,
    tree_state: Entity<TreeState>,
    active_file: Option<PathBuf>,
    pending_reveal: Option<PathBuf>,
    focus_handle: FocusHandle,
    generation: u64,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for FileTreePanel {}
impl EventEmitter<FileTreeEvent> for FileTreePanel {}

impl FileTreePanel {
    pub fn new(root: Option<PathBuf>, settings: &Settings, cx: &mut Context<Self>) -> Self {
        let options = FsTreeOptions::from_settings(settings);
        let (canonical_root, fs_tree, initial_items) = match root {
            Some(r) => {
                let ft = Arc::new(FsTree::new(&r, options));
                let canon = ft.root().to_path_buf();
                let items = vec![
                    TreeItem::new(format!("{PLACEHOLDER_PREFIX}root_loading"), "Loading…")
                        .disabled(true),
                ];
                (Some(canon), Some(ft), items)
            }
            None => (None, None, Vec::new()),
        };

        let tree_state = cx.new(|cx| TreeState::new(cx).items(initial_items));

        let tree_sub = cx.subscribe(&tree_state, |this, _tree_state, event: &TreeEvent, cx| {
            match event {
                TreeEvent::Expanded(id) => this.on_dir_expanded(id, cx),
                TreeEvent::Collapsed(id) => this.on_dir_collapsed(id),
            }
        });

        let mut panel = Self {
            root: canonical_root,
            fs_tree,
            entries_by_dir: HashMap::new(),
            expanded_dirs: HashSet::new(),
            loading_dirs: HashSet::new(),
            meta_by_id: HashMap::new(),
            file_git_status: HashMap::new(),
            dir_git_status: HashMap::new(),
            has_git_repo: false,
            tree_state,
            active_file: None,
            pending_reveal: None,
            focus_handle: cx.focus_handle(),
            generation: 1,
            _subscriptions: vec![tree_sub],
        };

        if panel.fs_tree.is_some() {
            panel.load_dir_async(PathBuf::new(), cx);
        }
        panel
    }

    #[allow(dead_code)]
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Updates file-level and aggregated folder-level Git status decorations without
    /// rebuilding `TreeState` items (preserving current selection and scroll position).
    ///
    /// `unsaved` maps open documents with unsaved edits to whether their buffer differs from
    /// `HEAD`, so names change color while typing (PyCharm compares editor content, not disk).
    pub fn set_git_status(
        &mut self,
        repo_root: Option<&Path>,
        status: Option<&RepoStatus>,
        unsaved: &HashMap<PathBuf, bool>,
        cx: &mut Context<Self>,
    ) {
        let mut new_file_status: HashMap<SharedString, FileGitStatus> = HashMap::new();
        let mut new_dir_status: HashMap<SharedString, FileGitStatus> = HashMap::new();
        let new_has_git_repo = repo_root.is_some();

        if let (Some(repo_root), Some(status)) = (repo_root, status) {
            let mut by_path = git_status_by_abs_path(repo_root, status);
            apply_unsaved_buffers(&mut by_path, unsaved);
            for (abs, file_status) in by_path {
                let Some(rel) = self.rel_path_within_root(&abs) else {
                    continue;
                };
                new_file_status.insert(path_to_id(&rel), file_status);

                // Propagate aggregated status up every ancestor directory inside the workspace.
                let mut parent = rel.parent();
                while let Some(dir) = parent {
                    if dir.as_os_str().is_empty() {
                        break;
                    }
                    let dir_id = path_to_id(dir);
                    new_dir_status
                        .entry(dir_id)
                        .and_modify(|cur| {
                            if file_status > *cur {
                                *cur = file_status;
                            }
                        })
                        .or_insert(file_status);
                    parent = dir.parent();
                }
            }
        }

        if self.has_git_repo == new_has_git_repo
            && self.file_git_status == new_file_status
            && self.dir_git_status == new_dir_status
        {
            return;
        }
        self.has_git_repo = new_has_git_repo;
        self.file_git_status = new_file_status;
        self.dir_git_status = new_dir_status;

        cx.notify();
    }

    /// Switches the explorer to a new workspace root directory (non-blocking).
    pub fn set_root(&mut self, new_root: PathBuf, settings: &Settings, cx: &mut Context<Self>) {
        let options = FsTreeOptions::from_settings(settings);
        let ft = Arc::new(FsTree::new(&new_root, options));
        self.root = Some(ft.root().to_path_buf());
        self.fs_tree = Some(ft);
        self.entries_by_dir.clear();
        self.expanded_dirs.clear();
        self.loading_dirs.clear();
        self.meta_by_id.clear();
        self.file_git_status.clear();
        self.dir_git_status.clear();
        self.has_git_repo = false;
        self.active_file = None;
        self.pending_reveal = None;
        self.generation = self.generation.wrapping_add(1);

        let placeholder = vec![
            TreeItem::new(format!("{PLACEHOLDER_PREFIX}root_loading"), "Loading…").disabled(true),
        ];
        self.tree_state
            .update(cx, |state, cx| state.set_items(placeholder, cx));
        self.load_dir_async(PathBuf::new(), cx);
        cx.notify();
    }

    /// Updates filtering options from updated [`Settings`] and refreshes loaded directories.
    pub fn apply_settings(&mut self, settings: &Settings, cx: &mut Context<Self>) {
        let (Some(root), Some(fs_tree)) = (self.root.as_ref(), self.fs_tree.as_ref()) else {
            return;
        };
        let new_opts = FsTreeOptions::from_settings(settings);
        if fs_tree.options() == &new_opts {
            return;
        }
        self.fs_tree = Some(Arc::new(FsTree::new(root, new_opts)));
        self.generation = self.generation.wrapping_add(1);
        self.reload_loaded_dirs(false, cx);
    }

    /// Incrementally refreshes affected directories from a watcher batch without
    /// touching collapsed/unloaded subdirectories.
    pub fn apply_watch_batch(&mut self, batch: &WatchBatch, cx: &mut Context<Self>) {
        if batch.worktree.is_empty() && batch.git_meta.is_empty() && !batch.needs_rescan {
            return;
        }

        let ignore_changed = batch.worktree.iter().any(|c| {
            matches!(
                c.rel_path.file_name().and_then(|n| n.to_str()),
                Some(".gitignore" | ".ignore")
            )
        }) || batch
            .git_meta
            .iter()
            .any(|g| g.rel_path == Path::new(".git/info/exclude"));

        if batch.needs_rescan || ignore_changed {
            self.reload_loaded_dirs(ignore_changed, cx);
            return;
        }

        let mut dirs_to_refresh: BTreeSet<PathBuf> = BTreeSet::new();
        for change in &batch.worktree {
            let parent = change
                .rel_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            if parent.as_os_str().is_empty()
                || self.entries_by_dir.contains_key(&parent)
                || self.expanded_dirs.contains(&parent)
            {
                dirs_to_refresh.insert(parent);
            }
            if self.entries_by_dir.contains_key(&change.rel_path) {
                dirs_to_refresh.insert(change.rel_path.clone());
            }
        }

        if dirs_to_refresh.is_empty() {
            return;
        }

        self.refresh_dirs_async(dirs_to_refresh.into_iter().collect(), false, cx);
    }

    /// Highlights and reveals the given active file in the tree, lazily loading any
    /// unloaded ancestor directories in the background.
    pub fn reveal_file(&mut self, abs_path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.active_file = abs_path.clone();
        self.pending_reveal = None;
        let Some(path) = abs_path else {
            cx.notify();
            return;
        };

        let Some(rel_path) = self.rel_path_within_root(&path) else {
            cx.notify();
            return;
        };

        let target_id = path_to_id(&rel_path);
        let mut ancestors: Vec<PathBuf> = vec![PathBuf::new()];
        let mut cur = PathBuf::new();
        if let Some(parent) = rel_path.parent() {
            for comp in parent.components() {
                if let std::path::Component::Normal(seg) = comp {
                    cur.push(seg);
                    ancestors.push(cur.clone());
                }
            }
        }

        // If any required ancestor is already being loaded (e.g. initial root scan on startup),
        // defer revealing until that load completes instead of running a duplicate directory read.
        if ancestors.iter().any(|dir| self.loading_dirs.contains(dir)) {
            self.pending_reveal = Some(path);
            return;
        }

        let missing: Vec<PathBuf> = ancestors
            .iter()
            .filter(|dir| !self.entries_by_dir.contains_key(*dir))
            .cloned()
            .collect();

        if missing.is_empty() {
            for dir in &ancestors {
                if !dir.as_os_str().is_empty() {
                    self.expanded_dirs.insert(dir.clone());
                }
            }
            self.rebuild_tree_items(Some(target_id.clone()), cx);
            self.scroll_to_id(&target_id, cx);
            return;
        }

        let Some(fs_tree) = self.fs_tree.clone() else {
            return;
        };
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let loaded: Vec<(PathBuf, Option<Vec<FsTreeEntry>>)> = cx
                .background_spawn(async move {
                    missing
                        .into_iter()
                        .map(|dir| {
                            let res = fs_tree.list_dir(&dir).ok();
                            (dir, res)
                        })
                        .collect()
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                for (dir, entries) in loaded {
                    if let Some(entries) = entries {
                        this.entries_by_dir.insert(dir, entries);
                    }
                }
                for dir in &ancestors {
                    if !dir.as_os_str().is_empty() && this.entries_by_dir.contains_key(dir) {
                        this.expanded_dirs.insert(dir.clone());
                    }
                }
                this.rebuild_tree_items(Some(target_id.clone()), cx);
                this.scroll_to_id(&target_id, cx);
            });
        })
        .detach();
    }

    pub fn focus_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tree_state
            .update(cx, |state, cx| state.focus(window, cx));
    }

    fn collapse_all(&mut self, cx: &mut Context<Self>) {
        self.expanded_dirs.clear();
        self.rebuild_tree_items(None, cx);
    }

    fn reload_loaded_dirs(&mut self, reload_ignore: bool, cx: &mut Context<Self>) {
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        dirs.insert(PathBuf::new());
        for dir in &self.expanded_dirs {
            dirs.insert(dir.clone());
        }
        self.refresh_dirs_async(dirs.into_iter().collect(), reload_ignore, cx);
    }

    fn on_dir_expanded(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        let Some(meta) = self.meta_by_id.get(id).cloned() else {
            return;
        };
        if !meta.is_dir {
            return;
        }
        self.expanded_dirs.insert(meta.rel_path.clone());
        if !self.entries_by_dir.contains_key(&meta.rel_path) {
            self.load_dir_async(meta.rel_path, cx);
        }
    }

    fn on_dir_collapsed(&mut self, id: &SharedString) {
        if let Some(meta) = self.meta_by_id.get(id) {
            self.expanded_dirs.remove(&meta.rel_path);
        }
    }

    fn load_dir_async(&mut self, rel_dir: PathBuf, cx: &mut Context<Self>) {
        let Some(fs_tree) = self.fs_tree.clone() else {
            return;
        };
        if !self.loading_dirs.insert(rel_dir.clone()) {
            return;
        }
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let dir_for_bg = rel_dir.clone();
            let result = cx
                .background_spawn(async move { fs_tree.list_dir(&dir_for_bg) })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.loading_dirs.remove(&rel_dir);
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(entries) => {
                        this.entries_by_dir.insert(rel_dir.clone(), entries);
                        if let Some(pending) = this.pending_reveal.take() {
                            this.reveal_file(Some(pending), cx);
                        } else {
                            let preferred = if rel_dir.as_os_str().is_empty() {
                                None
                            } else {
                                Some(path_to_id(&rel_dir))
                            };
                            this.rebuild_tree_items(preferred, cx);
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            dir = %rel_dir.display(),
                            error = %err,
                            "failed to list directory in FileTreePanel"
                        );
                        this.entries_by_dir.remove(&rel_dir);
                        this.expanded_dirs.remove(&rel_dir);
                        this.rebuild_tree_items(None, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn refresh_dirs_async(
        &mut self,
        dirs: Vec<PathBuf>,
        reload_ignore: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(fs_tree) = self.fs_tree.clone() else {
            return;
        };
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let updates: Vec<(PathBuf, Result<Vec<FsTreeEntry>, String>)> = cx
                .background_spawn(async move {
                    if reload_ignore {
                        fs_tree.reload_ignore_rules();
                    }
                    dirs.into_iter()
                        .map(|dir| {
                            let res = fs_tree.list_dir(&dir).map_err(|e| e.to_string());
                            (dir, res)
                        })
                        .collect()
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                for (dir, res) in updates {
                    match res {
                        Ok(entries) => {
                            this.entries_by_dir.insert(dir, entries);
                        }
                        Err(_) => {
                            if !dir.as_os_str().is_empty() {
                                this.entries_by_dir
                                    .retain(|k, _| k != &dir && !k.starts_with(&dir));
                                this.expanded_dirs
                                    .retain(|k| k != &dir && !k.starts_with(&dir));
                            }
                        }
                    }
                }
                this.rebuild_tree_items(None, cx);
            });
        })
        .detach();
    }

    fn rebuild_tree_items(
        &mut self,
        preferred_select_id: Option<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let previous_selected = self
            .tree_state
            .read(cx)
            .selected_item()
            .map(|item| item.id.clone());
        let select_id = preferred_select_id.or(previous_selected);

        self.meta_by_id.clear();
        let items = self.build_items_for_dir(Path::new(""));

        self.tree_state.update(cx, |state, cx| {
            state.set_items(items, cx);
            if let Some(id) = select_id
                && let Some(ix) = state.index_of(&id)
            {
                state.set_selected_index(Some(ix), cx);
            }
        });
        cx.notify();
    }

    fn build_items_for_dir(&mut self, rel_dir: &Path) -> Vec<TreeItem> {
        let Some(entries) = self.entries_by_dir.get(rel_dir).cloned() else {
            return Vec::new();
        };

        entries
            .into_iter()
            .map(|entry| {
                let id = path_to_id(&entry.rel_path);
                let label: SharedString = entry.name.into();
                self.meta_by_id.insert(
                    id.clone(),
                    NodeMeta {
                        abs_path: entry.abs_path,
                        rel_path: entry.rel_path.clone(),
                        is_dir: entry.is_dir,
                        is_symlink: entry.is_symlink,
                        is_ignored: entry.is_ignored,
                    },
                );

                if entry.is_dir {
                    let is_expanded = self.expanded_dirs.contains(&entry.rel_path);
                    let children = if let Some(loaded) = self.entries_by_dir.get(&entry.rel_path) {
                        if loaded.is_empty() {
                            vec![
                                TreeItem::new(format!("{PLACEHOLDER_PREFIX}empty:{id}"), "(empty)")
                                    .disabled(true),
                            ]
                        } else {
                            self.build_items_for_dir(&entry.rel_path)
                        }
                    } else {
                        vec![
                            TreeItem::new(format!("{PLACEHOLDER_PREFIX}load:{id}"), "Loading…")
                                .disabled(true),
                        ]
                    };

                    TreeItem::new(id, label)
                        .children(children)
                        .expanded(is_expanded)
                } else {
                    TreeItem::new(id, label)
                }
            })
            .collect()
    }

    fn scroll_to_id(&mut self, id: &SharedString, cx: &mut Context<Self>) {
        self.tree_state.update(cx, |state, cx| {
            if let Some(ix) = state.index_of(id) {
                state.set_selected_index(Some(ix), cx);
                state.scroll_to_item(ix, ScrollStrategy::Center);
            }
        });
    }

    fn rel_path_within_root(&self, abs_path: &Path) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        if let Ok(rel) = abs_path.strip_prefix(root) {
            return Some(rel.to_path_buf());
        }
        if let Ok(canonical) = abs_path.canonicalize()
            && let Ok(rel) = canonical.strip_prefix(root)
        {
            return Some(rel.to_path_buf());
        }
        None
    }

    fn root_display_name(&self) -> SharedString {
        match &self.root {
            Some(root) => root
                .file_name()
                .and_then(|n| n.to_str())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| root.display().to_string())
                .into(),
            None => "No Folder Open".into(),
        }
    }
}

impl Focusable for FileTreePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for FileTreePanel {
    fn panel_name(&self) -> &'static str {
        FILE_TREE_PANEL_NAME
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for FileTreePanel {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Files".into())
    }

    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .items_center()
            .gap_1p5()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .child(Icon::new(IconName::Folder).small())
            .child("Files")
    }

    fn toolbar_buttons(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Vec<Button>> {
        let view = cx.entity().downgrade();
        let view_reveal = view.clone();
        let view_collapse = view.clone();
        Some(vec![
            Button::new("file-tree-reveal")
                .icon(IconName::Map)
                .tooltip("Reveal Active File (⌘⇧R)")
                .on_click(move |_, _, cx| {
                    let _ = view_reveal.update(cx, |this, cx| {
                        let active = this.active_file.clone();
                        this.reveal_file(active, cx);
                    });
                }),
            Button::new("file-tree-refresh")
                .icon(IconName::RefreshCw)
                .tooltip("Refresh Explorer")
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.reload_loaded_dirs(true, cx);
                    });
                }),
            Button::new("file-tree-collapse")
                .icon(IconName::FolderClosed)
                .tooltip("Collapse All Folders")
                .on_click(move |_, _, cx| {
                    let _ = view_collapse.update(cx, |this, cx| {
                        this.collapse_all(cx);
                    });
                }),
        ])
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for FileTreePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_fg = theme.sidebar_foreground;
        let muted_fg = theme.muted_foreground;
        let border_color = theme.sidebar_border;
        let primary = theme.primary;

        let root_name = self.root_display_name();
        let view_handle = cx.entity().clone();
        let active_id = self
            .active_file
            .as_ref()
            .and_then(|p| self.rel_path_within_root(p))
            .map(|r| path_to_id(&r));

        let view_for_ctx = view_handle.clone();
        let body: AnyElement = if self.root.is_none() {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_3()
                .px_4()
                .child(Icon::new(IconName::FolderOpen).large().text_color(muted_fg))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .text_center()
                        .child("You have not yet opened a folder."),
                )
                .child(
                    v_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("file-tree-empty-open-folder")
                                .primary()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("Open Folder")
                                .on_click(cx.listener(|_this, _, _window, cx| {
                                    cx.emit(FileTreeEvent::OpenFolderRequested);
                                })),
                        )
                        .child(
                            Button::new("file-tree-empty-open-file")
                                .small()
                                .icon(IconName::File)
                                .label("Open File")
                                .on_click(cx.listener(|_this, _, _window, cx| {
                                    cx.emit(FileTreeEvent::OpenFileRequested);
                                })),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    tree(
                        &self.tree_state,
                        move |ix, entry, selected, _window, cx| {
                            let item = entry.item();
                            let id = item.id.clone();
                            let label = item.label.clone();
                            let depth = entry.depth();
                            let is_expanded = entry.is_expanded();
                            let is_placeholder = id.as_ref().starts_with(PLACEHOLDER_PREFIX);

                            let meta = view_handle.read(cx).meta_by_id.get(&id).cloned();
                            let is_dir = meta.as_ref().is_some_and(|m| m.is_dir);
                            let is_ignored = meta.as_ref().is_some_and(|m| m.is_ignored);
                            let is_symlink = meta.as_ref().is_some_and(|m| m.is_symlink);
                            let is_active = active_id.as_ref().is_some_and(|aid| aid == &id);
                            let git_status = if is_ignored || is_placeholder {
                                None
                            } else if is_dir {
                                view_handle.read(cx).dir_git_status.get(&id).copied()
                            } else {
                                view_handle.read(cx).file_git_status.get(&id).copied()
                            };
                            let git_color = git_status.map(|s| s.color(cx));
                            let mono_font = cx.theme().mono_font_family.clone();

                            let row_indent = px(14.) * depth as f32 + px(8.);
                            let list_item = ListItem::new(ix)
                                .selected(selected)
                                .py_0p5()
                                .pl(row_indent)
                                .pr_2()
                                .text_sm()
                                .accessibility_label(label.clone())
                                .child(
                                    h_flex()
                                        .w_full()
                                        .gap_1p5()
                                        .items_center()
                                        .overflow_hidden()
                                        .when(is_ignored || is_placeholder, |row| {
                                            row.text_color(muted_fg).opacity(0.6)
                                        })
                                        .when_some(git_color, |row, color| row.text_color(color))
                                        .when(is_active && !is_ignored, |row| {
                                            row.font_weight(FontWeight::MEDIUM)
                                        })
                                        .when(is_dir, |row| {
                                            row.child(
                                                Icon::new(if is_expanded {
                                                    IconName::ChevronDown
                                                } else {
                                                    IconName::ChevronRight
                                                })
                                                .small()
                                                .text_color(muted_fg),
                                            )
                                            .child(
                                                Icon::new(if is_expanded {
                                                    IconName::FolderOpen
                                                } else {
                                                    IconName::Folder
                                                })
                                                .small()
                                                .when_some(git_color, |ic, color| {
                                                    ic.text_color(color)
                                                }),
                                            )
                                        })
                                        .when(!is_dir && !is_placeholder, |row| {
                                            let fallback_color = if let Some(color) = git_color {
                                                color
                                            } else if is_active {
                                                primary
                                            } else {
                                                muted_fg
                                            };
                                            let icon_el = match &meta {
                                                Some(m) => crate::file_icons::render_file_icon(
                                                    &m.abs_path,
                                                    px(15.),
                                                    fallback_color,
                                                ),
                                                None => Icon::new(IconName::File)
                                                    .small()
                                                    .text_color(fallback_color)
                                                    .into_any_element(),
                                            };
                                            row.pl(px(16.)).child(icon_el)
                                        })
                                        .child(div().flex_1().min_w_0().truncate().child(label))
                                        .when(is_symlink, |row| {
                                            row.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_xs()
                                                    .text_color(muted_fg)
                                                    .child("↗"),
                                            )
                                        })
                                        .when_some(git_status, |row, status| {
                                            let color = status.color(cx);
                                            if is_dir {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .w(px(6.))
                                                        .h(px(6.))
                                                        .rounded_full()
                                                        .bg(color),
                                                )
                                            } else {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .font_family(mono_font.clone())
                                                        .text_color(color)
                                                        .child(status.badge()),
                                                )
                                            }
                                        }),
                                );

                            if let Some(meta) = meta
                                && !meta.is_dir
                            {
                                let view = view_handle.clone();
                                let file_path = meta.abs_path;
                                list_item.on_click(move |_, _window, cx| {
                                    view.update(cx, |_this, cx| {
                                        cx.emit(FileTreeEvent::OpenFile(file_path.clone()));
                                    });
                                })
                            } else {
                                list_item
                            }
                        },
                    )
                    .context_menu(move |_ix, entry, mut menu, _window, cx| {
                        let id = entry.item().id.clone();
                        let (meta, has_git) = {
                            let panel = view_for_ctx.read(cx);
                            (panel.meta_by_id.get(&id).cloned(), panel.has_git_repo)
                        };
                        let Some(meta) = meta else {
                            return menu;
                        };
                        if !meta.is_dir {
                            let view_open = view_for_ctx.clone();
                            let path_open = meta.abs_path.clone();
                            menu = menu.item(
                                PopupMenuItem::new("Open File")
                                    .icon(IconName::File)
                                    .on_click(move |_, _window, cx| {
                                        view_open.update(cx, |_this, cx| {
                                            cx.emit(FileTreeEvent::OpenFile(path_open.clone()));
                                        });
                                    }),
                            );
                        }
                        if has_git {
                            if !meta.is_dir {
                                menu = menu.separator();
                            }
                            let view_hist = view_for_ctx.clone();
                            let path_hist = meta.abs_path.clone();
                            menu = menu.item(
                                PopupMenuItem::new("Git: File History")
                                    .icon(Icon::new(assets::IconName::Clock))
                                    .on_click(move |_, _window, cx| {
                                        view_hist.update(cx, |_this, cx| {
                                            cx.emit(FileTreeEvent::OpenFileHistory(
                                                path_hist.clone(),
                                            ));
                                        });
                                    }),
                            );
                            if !meta.is_dir {
                                let view_blame = view_for_ctx.clone();
                                let path_blame = meta.abs_path.clone();
                                menu = menu.item(
                                    PopupMenuItem::new("Git: Blame File")
                                        .icon(Icon::new(assets::IconName::GitCommitHorizontal))
                                        .on_click(move |_, _window, cx| {
                                            view_blame.update(cx, |_this, cx| {
                                                cx.emit(FileTreeEvent::OpenBlameFile(
                                                    path_blame.clone(),
                                                ));
                                            });
                                        }),
                                );
                            }
                        }
                        menu
                    }),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(sidebar_bg)
            .text_color(sidebar_fg)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.key == "enter"
                    && let Some(item) = this.tree_state.read(cx).selected_item()
                    && let Some(meta) = this.meta_by_id.get(&item.id)
                    && !meta.is_dir
                {
                    cx.emit(FileTreeEvent::OpenFile(meta.abs_path.clone()));
                }
            }))
            .child(
                h_flex()
                    .h(px(28.))
                    .px_2()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .border_b_1()
                    .border_color(border_color)
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted_fg)
                            .child(root_name),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                Button::new("file-tree-open-file")
                                    .icon(IconName::File)
                                    .small()
                                    .ghost()
                                    .tab_stop(false)
                                    .tooltip("Open File (⇧⌘O)")
                                    .on_click(cx.listener(|_this, _, _window, cx| {
                                        cx.emit(FileTreeEvent::OpenFileRequested);
                                    })),
                            )
                            .child(
                                Button::new("file-tree-open-folder")
                                    .icon(IconName::FolderOpen)
                                    .small()
                                    .ghost()
                                    .tab_stop(false)
                                    .tooltip("Open Folder (⌘O)")
                                    .on_click(cx.listener(|_this, _, _window, cx| {
                                        cx.emit(FileTreeEvent::OpenFolderRequested);
                                    })),
                            ),
                    ),
            )
            .child(body)
    }
}

fn path_to_id(rel_path: &Path) -> SharedString {
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        if let std::path::Component::Normal(seg) = comp {
            parts.push(seg.to_string_lossy());
        }
    }
    parts.join("/").into()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::{FileGitStatus, apply_buffer_override, apply_unsaved_buffers};

    #[test]
    fn unsaved_buffers_drive_only_the_modified_state() {
        // Unsaved edits on a clean committed file mark it modified; undoing them clears it.
        assert_eq!(apply_buffer_override(None, true), Some(FileGitStatus::Modified));
        assert_eq!(apply_buffer_override(None, false), None);
        assert_eq!(apply_buffer_override(Some(FileGitStatus::Modified), false), None);
        // States that do not depend on buffer content stay as Git reports them.
        for state in [
            FileGitStatus::Untracked,
            FileGitStatus::Added,
            FileGitStatus::Renamed,
            FileGitStatus::Deleted,
            FileGitStatus::Conflicted,
        ] {
            assert_eq!(apply_buffer_override(Some(state), false), Some(state));
            assert_eq!(apply_buffer_override(Some(state), true), Some(state));
        }
    }

    #[test]
    fn applies_unsaved_buffers_onto_git_status_map() {
        let edited = PathBuf::from("/repo/edited.py");
        let reverted = PathBuf::from("/repo/reverted.py");
        let untracked = PathBuf::from("/repo/new.txt");
        let mut by_path = HashMap::from([
            (reverted.clone(), FileGitStatus::Modified),
            (untracked.clone(), FileGitStatus::Untracked),
        ]);
        let unsaved = HashMap::from([(edited.clone(), true), (reverted.clone(), false)]);
        apply_unsaved_buffers(&mut by_path, &unsaved);
        assert_eq!(by_path.get(&edited), Some(&FileGitStatus::Modified));
        assert_eq!(by_path.get(&reverted), None);
        assert_eq!(by_path.get(&untracked), Some(&FileGitStatus::Untracked));
    }
}
