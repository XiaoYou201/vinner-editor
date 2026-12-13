use std::ops::Range;
use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_diff::{
    CollapsedId, CollapsedRegion, DiffLayout, DiffLayoutConfig, DiffLine, DiffLineKind,
    HunkHeader, SideBySideRow, UnifiedRow,
};
use vinner_git::{CommitDetail, CommitFileChange, FileDiffBlobs, GitError};

use crate::panels::editor_tabs::format_bytes;
use crate::git_state::{
    DiffViewMode, GitController, GitEvent, abs_path_from_repo_rel, format_git_error_verbatim,
    open_git_output_dialog, repo_rel_path, split_repo_path,
};

const PARTIAL_EXPAND_LINES: usize = 20;
const TAB_WIDTH: usize = 4;

/// Which pair of versions a [`DiffView`] tab displays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffSource {
    /// Working tree vs Git index (`git diff <path>`). Supports Stage/Discard hunk.
    Unstaged { path: String },
    /// Git index vs `HEAD` (`git diff --cached <path>`). Supports Unstage hunk.
    Staged {
        path: String,
        orig_path: Option<String>,
    },
    /// Read-only diff of a single file inside a commit (parent vs commit).
    Commit {
        detail: Box<CommitDetail>,
        file: CommitFileChange,
    },
}

impl DiffSource {
    pub fn path(&self) -> &str {
        match self {
            DiffSource::Unstaged { path } => path,
            DiffSource::Staged { path, .. } => path,
            DiffSource::Commit { file, .. } => &file.path,
        }
    }

    pub fn orig_path(&self) -> Option<&str> {
        match self {
            DiffSource::Unstaged { .. } => None,
            DiffSource::Staged { orig_path, .. } => orig_path.as_deref(),
            DiffSource::Commit { file, .. } => file.orig_path.as_deref(),
        }
    }

    pub fn tab_id(&self) -> SharedString {
        match self {
            DiffSource::Unstaged { path } => format!("diff:unstaged:{path}").into(),
            DiffSource::Staged { path, .. } => format!("diff:staged:{path}").into(),
            DiffSource::Commit { detail, file } => {
                format!("diff:commit:{}:{}", detail.summary.short_oid, file.path).into()
            }
        }
    }

    pub fn tab_title(&self) -> SharedString {
        let (name, _) = split_repo_path(self.path());
        match self {
            DiffSource::Unstaged { .. } => format!("{name} (Diff)").into(),
            DiffSource::Staged { .. } => format!("{name} (Staged)").into(),
            DiffSource::Commit { detail, .. } => {
                format!("{name} ({})", detail.summary.short_oid).into()
            }
        }
    }

    pub fn mode_badge(&self) -> SharedString {
        match self {
            DiffSource::Unstaged { .. } => "Working Tree ↔ Index".into(),
            DiffSource::Staged { .. } => "Index ↔ HEAD".into(),
            DiffSource::Commit { detail, .. } => {
                format!("Commit {}", detail.summary.short_oid).into()
            }
        }
    }
}

/// Events emitted by [`DiffView`] toward `WorkspaceView`.
pub enum DiffViewEvent {
    OpenFile(PathBuf),
}

enum DiffBodyState {
    Loading,
    Binary {
        old_size: Option<usize>,
        new_size: Option<usize>,
    },
    TooLarge {
        size: u64,
        limit: u64,
    },
    Error(String),
    Ready {
        layout: Box<DiffLayout>,
        old_exists: bool,
        added_lines: usize,
        removed_lines: usize,
        sbs_rows: Vec<SideBySideRow>,
        unified_rows: Vec<UnifiedRow>,
    },
}

/// Virtualized diff tab supporting Side-by-Side and Unified views, intra-line word highlights,
/// filler cells, expandable collapsed unchanged regions, binary placeholders, auto-refresh,
/// and per-hunk Stage / Unstage / Discard actions.
pub struct DiffView {
    git: Entity<GitController>,
    source: DiffSource,
    mode: DiffViewMode,
    wrap_lines: bool,
    state: DiffBodyState,
    load_seq: u64,
    op_in_flight: bool,
    scroll_handle: UniformListScrollHandle,
    wrap_list_state: ListState,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DiffViewEvent> for DiffView {}

impl DiffView {
    pub fn new(
        git: Entity<GitController>,
        source: DiffSource,
        cx: &mut Context<Self>,
    ) -> Self {
        let mode = git.read(cx).diff_mode();
        let wrap_lines = git.read(cx).diff_wrap_lines();
        let git_sub = cx.subscribe(&git, |this, _git, event: &GitEvent, cx| match event {
            GitEvent::DiffModeChanged(new_mode) => {
                if this.mode != *new_mode {
                    this.mode = *new_mode;
                    this.rebuild_cached_rows();
                    cx.notify();
                }
            }
            GitEvent::IndexOrHeadChanged => {
                if !matches!(this.source, DiffSource::Commit { .. }) {
                    this.reload(cx);
                }
            }
            GitEvent::WorktreeChanged(abs_paths) => {
                if let DiffSource::Unstaged { path } = &this.source
                    && let Some(repo) = this.git.read(cx).repo()
                    && abs_paths
                        .iter()
                        .any(|p| repo_rel_path(repo, p).as_deref() == Some(path.as_str()))
                {
                    this.reload(cx);
                }
            }
            _ => {}
        });

        let mut view = Self {
            git,
            source,
            mode,
            wrap_lines,
            state: DiffBodyState::Loading,
            load_seq: 0,
            op_in_flight: false,
            scroll_handle: UniformListScrollHandle::new(),
            wrap_list_state: ListState::new(0, ListAlignment::Top, px(240.)),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![git_sub],
        };
        view.reload(cx);
        view
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            self.state = DiffBodyState::Error("No active Git repository".to_string());
            cx.notify();
            return;
        };

        self.load_seq = self.load_seq.wrapping_add(1);
        let seq = self.load_seq;
        let source = self.source.clone();
        let mode = self.mode;

        cx.spawn(async move |this, cx| {
            let computed = cx
                .background_spawn(async move {
                    let blobs: FileDiffBlobs = match &source {
                        DiffSource::Unstaged { path } => repo.worktree_vs_index_blobs(path)?,
                        DiffSource::Staged { path, orig_path } => match orig_path {
                            Some(orig) => repo.index_vs_head_rename_blobs(orig, path)?,
                            None => repo.index_vs_head_blobs(path)?,
                        },
                        DiffSource::Commit { detail, file } => {
                            repo.commit_file_blobs(detail, file)?
                        }
                    };

                    if blobs.is_binary() {
                        return Ok(DiffBodyState::Binary {
                            old_size: blobs.old.as_ref().map(Vec::len),
                            new_size: blobs.new.as_ref().map(Vec::len),
                        });
                    }

                    let old_exists = blobs.old.is_some();
                    let layout = blobs.into_layout(DiffLayoutConfig::default());
                    let (added_lines, removed_lines) = count_diff_stats(&layout);
                    let (sbs_rows, unified_rows) = match mode {
                        DiffViewMode::SideBySide => (layout.side_by_side_rows(), Vec::new()),
                        DiffViewMode::Unified => (Vec::new(), layout.unified_rows()),
                    };
                    // `blobs` is dropped right here so raw byte buffers are not retained in memory.
                    Ok::<_, vinner_git::GitError>(DiffBodyState::Ready {
                        layout: Box::new(layout),
                        old_exists,
                        added_lines,
                        removed_lines,
                        sbs_rows,
                        unified_rows,
                    })
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.load_seq != seq {
                    return;
                }
                match computed {
                    Ok(mut body) => {
                        // Mode may have changed while loading; sync row cache if needed.
                        if let DiffBodyState::Ready {
                            layout,
                            sbs_rows,
                            unified_rows,
                            ..
                        } = &mut body
                        {
                            match this.mode {
                                DiffViewMode::SideBySide if sbs_rows.is_empty() => {
                                    *sbs_rows = layout.side_by_side_rows();
                                    unified_rows.clear();
                                }
                                DiffViewMode::Unified if unified_rows.is_empty() => {
                                    *unified_rows = layout.unified_rows();
                                    sbs_rows.clear();
                                }
                                _ => {}
                            }
                        }
                        this.state = body;
                        this.sync_wrap_list_count();
                    }
                    Err(GitError::FileTooLarge { size, limit, .. }) => {
                        this.state = DiffBodyState::TooLarge { size, limit };
                        this.wrap_list_state.reset(0);
                    }
                    Err(err) => {
                        this.state = DiffBodyState::Error(format_git_error_verbatim(&err));
                        this.wrap_list_state.reset(0);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn set_mode(&mut self, mode: DiffViewMode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.rebuild_cached_rows();
            self.git.update(cx, |g, cx| g.set_diff_mode(mode, cx));
            cx.notify();
        }
    }

    fn toggle_wrap_lines(&mut self, cx: &mut Context<Self>) {
        self.wrap_lines = !self.wrap_lines;
        self.sync_wrap_list_count();
        self.git
            .update(cx, |g, cx| g.set_diff_wrap_lines(self.wrap_lines, cx));
        cx.notify();
    }

    fn current_row_count(&self) -> usize {
        match &self.state {
            DiffBodyState::Ready {
                sbs_rows,
                unified_rows,
                ..
            } => match self.mode {
                DiffViewMode::SideBySide => sbs_rows.len(),
                DiffViewMode::Unified => unified_rows.len(),
            },
            _ => 0,
        }
    }

    fn sync_wrap_list_count(&self) {
        let count = self.current_row_count();
        self.wrap_list_state.reset(count);
    }

    fn rebuild_cached_rows(&mut self) {
        if let DiffBodyState::Ready {
            layout,
            sbs_rows,
            unified_rows,
            ..
        } = &mut self.state
        {
            match self.mode {
                DiffViewMode::SideBySide => {
                    *sbs_rows = layout.side_by_side_rows();
                    unified_rows.clear();
                }
                DiffViewMode::Unified => {
                    *unified_rows = layout.unified_rows();
                    sbs_rows.clear();
                }
            }
        }
        self.sync_wrap_list_count();
    }

    fn expand_collapsed(&mut self, id: CollapsedId, cx: &mut Context<Self>) {
        if let DiffBodyState::Ready { layout, .. } = &mut self.state
            && layout.expand_collapsed(id)
        {
            self.rebuild_cached_rows();
            cx.notify();
        }
    }

    fn expand_collapsed_top(&mut self, id: CollapsedId, lines: usize, cx: &mut Context<Self>) {
        if let DiffBodyState::Ready { layout, .. } = &mut self.state
            && layout.expand_collapsed_top(id, lines)
        {
            self.rebuild_cached_rows();
            cx.notify();
        }
    }

    fn expand_collapsed_bottom(&mut self, id: CollapsedId, lines: usize, cx: &mut Context<Self>) {
        if let DiffBodyState::Ready { layout, .. } = &mut self.state
            && layout.expand_collapsed_bottom(id, lines)
        {
            self.rebuild_cached_rows();
            cx.notify();
        }
    }

    fn toggle_expand_all(&mut self, cx: &mut Context<Self>) {
        if let DiffBodyState::Ready { layout, .. } = &mut self.state {
            if layout.collapsed_regions().is_empty() {
                layout.collapse_all();
            } else {
                layout.expand_all();
            }
            self.rebuild_cached_rows();
            cx.notify();
        }
    }

    /// Stages a single hunk by 0-based index (used by the Hunk Header "Stage Hunk" button
    /// and verification paths).
    pub fn stage_hunk(&mut self, hunk_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let DiffSource::Unstaged { path } = &self.source else {
            return;
        };
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let context_lines = self.context_lines();
        let path = path.clone();
        self.run_hunk_op(
            "Stage Hunk",
            move || repo.stage_hunk(&path, hunk_index, context_lines),
            window,
            cx,
        );
    }

    /// Unstages a single hunk by 0-based index (used by the Hunk Header "Unstage Hunk" button).
    pub fn unstage_hunk(&mut self, hunk_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let DiffSource::Staged { path, .. } = &self.source else {
            return;
        };
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let context_lines = self.context_lines();
        let path = path.clone();
        self.run_hunk_op(
            "Unstage Hunk",
            move || repo.unstage_hunk(&path, hunk_index, context_lines),
            window,
            cx,
        );
    }

    fn confirm_discard_hunk(
        &mut self,
        hunk_index: usize,
        header_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DiffSource::Unstaged { path } = &self.source else {
            return;
        };
        let path_display = path.clone();
        let weak = cx.entity().downgrade();

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let mono = cx.theme().mono_font_family.clone();
            let weak = weak.clone();
            let path_display = path_display.clone();
            let header_text = header_text.clone();

            dialog
                .title("Discard Hunk?")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_1p5()
                        .child(format!(
                            "Discard hunk in \"{path_display}\"? This cannot be undone."
                        ))
                        .child(
                            div()
                                .text_xs()
                                .font_family(mono)
                                .text_color(muted)
                                .child(header_text),
                        ),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("diff-discard-hunk-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("diff-discard-hunk-confirm")
                                .danger()
                                .label("Discard Hunk")
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak.update(cx, |this, cx| {
                                        this.execute_discard_hunk(hunk_index, window, cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn execute_discard_hunk(
        &mut self,
        hunk_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let DiffSource::Unstaged { path } = &self.source else {
            return;
        };
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let context_lines = self.context_lines();
        let path = path.clone();
        self.run_hunk_op(
            "Discard Hunk",
            move || repo.discard_hunk(&path, hunk_index, context_lines),
            window,
            cx,
        );
    }

    fn stage_or_unstage_whole_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        match &self.source {
            DiffSource::Unstaged { path } => {
                let path = path.clone();
                self.run_hunk_op("Stage File", move || repo.stage_file(&path), window, cx);
            }
            DiffSource::Staged { path, .. } => {
                let path = path.clone();
                self.run_hunk_op("Unstage File", move || repo.unstage_file(&path), window, cx);
            }
            DiffSource::Commit { .. } => {}
        }
    }

    fn run_hunk_op<F>(
        &mut self,
        op_name: &'static str,
        op: F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce() -> Result<(), vinner_git::GitError> + Send + 'static,
    {
        if self.op_in_flight {
            return;
        }
        self.op_in_flight = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx.background_spawn(async move { op() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.op_in_flight = false;
                this.reload(cx);
                this.git.update(cx, |g, cx| g.notify_repo_mutated(cx));
                if let Err(err) = res {
                    let body = format!(
                        "{}\n\nTip: if a hunk patch cannot be applied cleanly, try staging or discarding the whole file.",
                        format_git_error_verbatim(&err)
                    );
                    open_git_output_dialog(&format!("{op_name} Failed"), &body, true, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn context_lines(&self) -> usize {
        match &self.state {
            DiffBodyState::Ready { layout, .. } => layout.config().context_lines,
            _ => DiffLayoutConfig::default().context_lines,
        }
    }

    fn open_worktree_file(&self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo() else {
            return;
        };
        let abs = abs_path_from_repo_rel(repo, self.source.path());
        cx.emit(DiffViewEvent::OpenFile(abs));
    }
}

impl Focusable for DiffView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DiffView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let muted_bg = theme.muted;
        let mono_font = theme.mono_font_family.clone();
        let status_colors = &theme.highlight_theme.style.status;
        let created = status_colors.created(cx);
        let deleted = status_colors.deleted(cx);

        let path_display: SharedString = match self.source.orig_path() {
            Some(orig) => format!("{orig} → {}", self.source.path()).into(),
            None => self.source.path().to_string().into(),
        };
        let badge = self.source.mode_badge();
        let is_readonly = matches!(self.source, DiffSource::Commit { .. });
        let is_staged = matches!(self.source, DiffSource::Staged { .. });
        let mode = self.mode;

        let (stats, has_collapsed, can_expand_toggle) = match &self.state {
            DiffBodyState::Ready {
                layout,
                added_lines,
                removed_lines,
                ..
            } => (
                Some((*added_lines, *removed_lines)),
                !layout.collapsed_regions().is_empty(),
                !layout.hunks().is_empty(),
            ),
            _ => (None, false, false),
        };

        let toolbar = h_flex()
            .h(px(34.))
            .w_full()
            .px_3()
            .items_center()
            .justify_between()
            .gap_2()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono_font.clone())
                            .child(path_display),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_1p5()
                            .py_0p5()
                            .rounded(px(4.))
                            .bg(muted_bg)
                            .text_xs()
                            .text_color(muted_fg)
                            .child(badge),
                    )
                    .when_some(stats, |row, (added, removed)| {
                        row.child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .text_xs()
                                .font_family(mono_font.clone())
                                .when(added > 0, |s| {
                                    s.child(div().text_color(created).child(format!("+{added}")))
                                })
                                .when(removed > 0, |s| {
                                    s.child(div().text_color(deleted).child(format!("-{removed}")))
                                }),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("diff-mode-sbs")
                            .small()
                            .icon(Icon::new(assets::IconName::Columns2).small())
                            .label("Split")
                            .when(mode == DiffViewMode::SideBySide, |b| b.primary())
                            .when(mode != DiffViewMode::SideBySide, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.set_mode(DiffViewMode::SideBySide, cx);
                            })),
                    )
                    .child(
                        Button::new("diff-mode-unified")
                            .small()
                            .icon(Icon::new(assets::IconName::Rows2).small())
                            .label("Unified")
                            .when(mode == DiffViewMode::Unified, |b| b.primary())
                            .when(mode != DiffViewMode::Unified, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.set_mode(DiffViewMode::Unified, cx);
                            })),
                    )
                    .child(
                        Button::new("diff-toggle-wrap")
                            .small()
                            .icon(Icon::new(assets::IconName::TextWrap).small())
                            .label("Wrap")
                            .tooltip("Toggle Wrap Long Lines")
                            .when(self.wrap_lines, |b| b.primary())
                            .when(!self.wrap_lines, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.toggle_wrap_lines(cx);
                            })),
                    )
                    .when(can_expand_toggle, |row| {
                        row.child(
                            Button::new("diff-toggle-expand-all")
                                .small()
                                .ghost()
                                .icon(IconName::ChevronsUpDown)
                                .label(if has_collapsed { "Expand All" } else { "Collapse" })
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    this.toggle_expand_all(cx);
                                })),
                        )
                    })
                    .when(!is_readonly, |row| {
                        row.child(
                            Button::new("diff-stage-file-btn")
                                .small()
                                .ghost()
                                .disabled(self.op_in_flight)
                                .icon(if is_staged {
                                    IconName::Minus
                                } else {
                                    IconName::Plus
                                })
                                .label(if is_staged { "Unstage File" } else { "Stage File" })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.stage_or_unstage_whole_file(window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("diff-open-file-btn")
                            .small()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .tooltip("Open File in Editor")
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.open_worktree_file(cx);
                            })),
                    ),
            );

        let body: AnyElement = match &self.state {
            DiffBodyState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::Loader).large().text_color(muted_fg))
                .child(div().text_xs().text_color(muted_fg).child("Computing diff…"))
                .into_any_element(),
            DiffBodyState::Error(msg) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(Icon::new(IconName::CircleX).large().text_color(theme.danger))
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("Could not load diff"))
                .child(
                    div()
                        .text_xs()
                        .font_family(mono_font)
                        .text_color(muted_fg)
                        .child(msg.clone()),
                )
                .into_any_element(),
            DiffBodyState::Binary { old_size, new_size } => {
                let detail = match (old_size, new_size) {
                    (Some(a), Some(b)) => format!("Binary file changed ({a} B → {b} B)"),
                    (None, Some(b)) => format!("Binary file added ({b} B)"),
                    (Some(a), None) => format!("Binary file deleted ({a} B)"),
                    (None, None) => "Binary file".to_string(),
                };
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .px_6()
                    .child(Icon::new(IconName::File).large().text_color(muted_fg))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Binary file diff is not displayed"),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(detail))
                    .into_any_element()
            }
            DiffBodyState::TooLarge { size, limit } => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(Icon::new(IconName::File).large().text_color(muted_fg))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("File is too large to diff"),
                )
                .child(div().text_xs().text_color(muted_fg).child(format!(
                    "{} (limit {})",
                    format_bytes(*size),
                    format_bytes(*limit)
                )))
                .into_any_element(),
            DiffBodyState::Ready {
                layout,
                sbs_rows,
                unified_rows,
                ..
            } => {
                let row_count = match mode {
                    DiffViewMode::SideBySide => sbs_rows.len(),
                    DiffViewMode::Unified => unified_rows.len(),
                };
                if row_count == 0 || (layout.hunks().is_empty() && layout.collapsed_regions().len() <= 1 && row_count <= 1) {
                    let has_hidden_same = !layout.collapsed_regions().is_empty();
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .large()
                                .text_color(created),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child("No differences"),
                        )
                        .when(has_hidden_same, |col| {
                            col.child(
                                Button::new("diff-show-identical-file")
                                    .small()
                                    .label("Show Unchanged Content")
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.toggle_expand_all(cx);
                                    })),
                            )
                        })
                        .into_any_element()
                } else if self.wrap_lines {
                    let view_handle = cx.entity().clone();
                    div()
                        .relative()
                        .size_full()
                        .child(
                            list(self.wrap_list_state.clone(), move |ix, _window, cx| {
                                let this = view_handle.read(cx);
                                let DiffBodyState::Ready {
                                    old_exists,
                                    sbs_rows,
                                    unified_rows,
                                    ..
                                } = &this.state
                                else {
                                    return div().into_any_element();
                                };
                                let palette = DiffPalette::from_theme(cx);
                                let can_discard_hunk = matches!(
                                    this.source,
                                    DiffSource::Unstaged { .. }
                                ) && *old_exists;
                                let is_unstaged =
                                    matches!(this.source, DiffSource::Unstaged { .. });
                                let is_staged = matches!(this.source, DiffSource::Staged { .. });
                                let op_busy = this.op_in_flight;

                                match this.mode {
                                    DiffViewMode::SideBySide => match &sbs_rows[ix] {
                                        SideBySideRow::HunkHeader(h) => render_hunk_header(
                                            ix,
                                            h,
                                            is_unstaged,
                                            is_staged,
                                            can_discard_hunk,
                                            op_busy,
                                            &palette,
                                            view_handle.clone(),
                                        ),
                                        SideBySideRow::Collapsed(region) => render_collapsed_row(
                                            ix,
                                            region,
                                            &palette,
                                            view_handle.clone(),
                                        ),
                                        SideBySideRow::Line(row) => render_sbs_line_row(
                                            row.left.as_ref(),
                                            row.right.as_ref(),
                                            true,
                                            &palette,
                                        ),
                                    },
                                    DiffViewMode::Unified => match &unified_rows[ix] {
                                        UnifiedRow::HunkHeader(h) => render_hunk_header(
                                            ix,
                                            h,
                                            is_unstaged,
                                            is_staged,
                                            can_discard_hunk,
                                            op_busy,
                                            &palette,
                                            view_handle.clone(),
                                        ),
                                        UnifiedRow::Collapsed(region) => render_collapsed_row(
                                            ix,
                                            region,
                                            &palette,
                                            view_handle.clone(),
                                        ),
                                        UnifiedRow::Line(row) => {
                                            render_unified_line_row(row, true, &palette)
                                        }
                                    },
                                }
                            })
                            .size_full(),
                        )
                        .child(Scrollbar::vertical(&self.wrap_list_state))
                        .into_any_element()
                } else {
                    let view_handle = cx.entity().clone();
                    div()
                        .relative()
                        .size_full()
                        .child(
                            uniform_list(
                                "diff-rows-list",
                                row_count,
                                move |range, _window, cx| {
                                    let this = view_handle.read(cx);
                                    let DiffBodyState::Ready {
                                        old_exists,
                                        sbs_rows,
                                        unified_rows,
                                        ..
                                    } = &this.state
                                    else {
                                        return Vec::new();
                                    };
                                    let palette = DiffPalette::from_theme(cx);
                                    let can_discard_hunk = matches!(
                                        this.source,
                                        DiffSource::Unstaged { .. }
                                    ) && *old_exists;
                                    let is_unstaged =
                                        matches!(this.source, DiffSource::Unstaged { .. });
                                    let is_staged =
                                        matches!(this.source, DiffSource::Staged { .. });
                                    let op_busy = this.op_in_flight;

                                    range
                                        .map(|ix| match this.mode {
                                            DiffViewMode::SideBySide => match &sbs_rows[ix] {
                                                SideBySideRow::HunkHeader(h) => render_hunk_header(
                                                    ix,
                                                    h,
                                                    is_unstaged,
                                                    is_staged,
                                                    can_discard_hunk,
                                                    op_busy,
                                                    &palette,
                                                    view_handle.clone(),
                                                ),
                                                SideBySideRow::Collapsed(region) => {
                                                    render_collapsed_row(
                                                        ix,
                                                        region,
                                                        &palette,
                                                        view_handle.clone(),
                                                    )
                                                }
                                                SideBySideRow::Line(row) => render_sbs_line_row(
                                                    row.left.as_ref(),
                                                    row.right.as_ref(),
                                                    false,
                                                    &palette,
                                                ),
                                            },
                                            DiffViewMode::Unified => match &unified_rows[ix] {
                                                UnifiedRow::HunkHeader(h) => render_hunk_header(
                                                    ix,
                                                    h,
                                                    is_unstaged,
                                                    is_staged,
                                                    can_discard_hunk,
                                                    op_busy,
                                                    &palette,
                                                    view_handle.clone(),
                                                ),
                                                UnifiedRow::Collapsed(region) => {
                                                    render_collapsed_row(
                                                        ix,
                                                        region,
                                                        &palette,
                                                        view_handle.clone(),
                                                    )
                                                }
                                                UnifiedRow::Line(row) => {
                                                    render_unified_line_row(row, false, &palette)
                                                }
                                            },
                                        })
                                        .collect()
                                },
                            )
                            .size_full()
                            .track_scroll(&self.scroll_handle),
                        )
                        .child(Scrollbar::vertical(&self.scroll_handle))
                        .into_any_element()
                }
            }
        };

        v_flex()
            .id("vinner-diff-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .child(toolbar)
            .child(div().flex_1().min_h_0().w_full().child(body))
    }
}

struct DiffPalette {
    fg: Hsla,
    muted_fg: Hsla,
    border: Hsla,
    hunk_bg: Hsla,
    collapsed_bg: Hsla,
    collapsed_hover: Hsla,
    filler_bg: Hsla,
    added_bg: Hsla,
    added_word_bg: Hsla,
    added_gutter: Hsla,
    removed_bg: Hsla,
    removed_word_bg: Hsla,
    removed_gutter: Hsla,
    mono_font: SharedString,
    mono_size: Pixels,
    row_height: Pixels,
}

impl DiffPalette {
    fn from_theme(cx: &App) -> Self {
        let theme = cx.theme();
        let status = &theme.highlight_theme.style.status;
        let created = status.created(cx);
        let deleted = status.deleted(cx);
        let is_dark = theme.is_dark();

        let line_alpha = if is_dark { 0.14 } else { 0.16 };
        let word_alpha = if is_dark { 0.36 } else { 0.34 };
        let mono_size = f32::from(theme.mono_font_size).clamp(11.0, 15.0);

        Self {
            fg: theme.foreground,
            muted_fg: theme.muted_foreground,
            border: theme.border,
            hunk_bg: theme.muted.alpha(0.75),
            collapsed_bg: theme.muted.alpha(0.45),
            collapsed_hover: theme.accent,
            filler_bg: theme.muted.alpha(if is_dark { 0.38 } else { 0.55 }),
            added_bg: created.alpha(line_alpha),
            added_word_bg: created.alpha(word_alpha),
            added_gutter: created,
            removed_bg: deleted.alpha(line_alpha),
            removed_word_bg: deleted.alpha(word_alpha),
            removed_gutter: deleted,
            mono_font: theme.mono_font_family.clone(),
            mono_size: px(mono_size),
            row_height: px((mono_size * 1.7).round().max(24.)),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_hunk_header(
    ix: usize,
    header: &HunkHeader,
    is_unstaged: bool,
    is_staged: bool,
    can_discard_hunk: bool,
    op_busy: bool,
    p: &DiffPalette,
    view: Entity<DiffView>,
) -> AnyElement {
    let hunk_index = header.hunk_index;
    let header_text = header.header_text.clone();
    let header_for_discard = header_text.clone();
    let view_stage = view.clone();
    let view_unstage = view.clone();
    let view_discard = view;

    h_flex()
        .w_full()
        .h(p.row_height)
        .pl_2()
        .pr_5()
        .items_center()
        .justify_between()
        .gap_2()
        .bg(p.hunk_bg)
        .border_y_1()
        .border_color(p.border)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .font_family(p.mono_font.clone())
                .text_xs()
                .text_color(p.muted_fg)
                .child(header_text),
        )
        .child(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap_1()
                .when(is_unstaged, |row| {
                    row.child(
                        Button::new(("diff-stage-hunk", ix))
                            .small()
                            .ghost()
                            .disabled(op_busy)
                            .icon(IconName::Plus)
                            .label("Stage Hunk")
                            .on_click(move |_, window, cx| {
                                view_stage.update(cx, |this, cx| {
                                    this.stage_hunk(hunk_index, window, cx);
                                });
                            }),
                    )
                    .when(can_discard_hunk, |r| {
                        let header_for_discard = header_for_discard.clone();
                        r.child(
                            Button::new(("diff-discard-hunk", ix))
                                .small()
                                .ghost()
                                .disabled(op_busy)
                                .icon(IconName::Undo2)
                                .label("Discard")
                                .on_click(move |_, window, cx| {
                                    view_discard.update(cx, |this, cx| {
                                        this.confirm_discard_hunk(
                                            hunk_index,
                                            header_for_discard.clone(),
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        )
                    })
                })
                .when(is_staged, |row| {
                    row.child(
                        Button::new(("diff-unstage-hunk", ix))
                            .small()
                            .ghost()
                            .disabled(op_busy)
                            .icon(IconName::Minus)
                            .label("Unstage Hunk")
                            .on_click(move |_, window, cx| {
                                view_unstage.update(cx, |this, cx| {
                                    this.unstage_hunk(hunk_index, window, cx);
                                });
                            }),
                    )
                }),
        )
        .into_any_element()
}

fn render_collapsed_row(
    ix: usize,
    region: &CollapsedRegion,
    p: &DiffPalette,
    view: Entity<DiffView>,
) -> AnyElement {
    let id = region.id;
    let count = region.line_count();
    let label = if count == 1 {
        "Expand 1 unchanged line".to_string()
    } else {
        format!("Expand {count} unchanged lines")
    };
    let view_all = view.clone();
    let view_top = view.clone();
    let view_bottom = view;

    h_flex()
        .id(("diff-collapsed", ix))
        .w_full()
        .h(p.row_height)
        .pl_2()
        .pr_5()
        .items_center()
        .justify_between()
        .gap_2()
        .bg(p.collapsed_bg)
        .border_y_1()
        .border_color(p.border.alpha(0.6))
        .text_xs()
        .text_color(p.muted_fg)
        .cursor_pointer()
        .hover(|s| s.bg(p.collapsed_hover))
        .on_click(move |_, _window, cx| {
            view_all.update(cx, |this, cx| this.expand_collapsed(id, cx));
        })
        .child(
            h_flex()
                .items_center()
                .gap_1p5()
                .child(Icon::new(IconName::ChevronsUpDown).small())
                .child(label),
        )
        .when(count > PARTIAL_EXPAND_LINES, |row| {
            row.child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(("diff-expand-top", ix))
                            .small()
                            .ghost()
                            .label(format!("↓ {PARTIAL_EXPAND_LINES}"))
                            .tooltip("Expand 20 lines below")
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                view_top.update(cx, |this, cx| {
                                    this.expand_collapsed_top(id, PARTIAL_EXPAND_LINES, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new(("diff-expand-bottom", ix))
                            .small()
                            .ghost()
                            .label(format!("↑ {PARTIAL_EXPAND_LINES}"))
                            .tooltip("Expand 20 lines above")
                            .on_click(move |_, _window, cx| {
                                cx.stop_propagation();
                                view_bottom.update(cx, |this, cx| {
                                    this.expand_collapsed_bottom(id, PARTIAL_EXPAND_LINES, cx);
                                });
                            }),
                    ),
            )
        })
        .into_any_element()
}

fn render_sbs_line_row(
    left: Option<&DiffLine>,
    right: Option<&DiffLine>,
    wrap_lines: bool,
    p: &DiffPalette,
) -> AnyElement {
    h_flex()
        .w_full()
        .when(!wrap_lines, |r| r.h(p.row_height))
        .when(wrap_lines, |r| r.min_h(p.row_height).items_stretch())
        .font_family(p.mono_font.clone())
        .text_size(p.mono_size)
        .child(
            render_sbs_half(left, true, wrap_lines, p)
                .w_1_2()
                .border_r_1()
                .border_color(p.border),
        )
        .child(render_sbs_half(right, false, wrap_lines, p).w_1_2())
        .into_any_element()
}

fn render_sbs_half(line: Option<&DiffLine>, is_left: bool, wrap_lines: bool, p: &DiffPalette) -> Div {
    let Some(line) = line else {
        // Filler cell (aligned opposite pure additions or pure deletions).
        return h_flex()
            .when(!wrap_lines, |r| r.h_full())
            .when(wrap_lines, |r| r.min_h(p.row_height))
            .min_w_0()
            .overflow_hidden()
            .bg(p.filler_bg)
            .child(
                div()
                    .w(px(46.))
                    .flex_shrink_0()
                    .h_full()
                    .border_r_1()
                    .border_color(p.border.alpha(0.4)),
            )
            .child(div().flex_1().h_full());
    };

    let (row_bg, word_bg, sign, sign_color) = match (line.kind, is_left) {
        (DiffLineKind::Context, _) => (None, None, " ", p.muted_fg),
        (DiffLineKind::Removed, _) | (DiffLineKind::Modified, true) => {
            (Some(p.removed_bg), Some(p.removed_word_bg), "-", p.removed_gutter)
        }
        (DiffLineKind::Added, _) | (DiffLineKind::Modified, false) => {
            (Some(p.added_bg), Some(p.added_word_bg), "+", p.added_gutter)
        }
    };

    let code_el = render_diff_code_text(&line.text, &line.word_ranges, word_bg);

    h_flex()
        .when(!wrap_lines, |r| r.h_full().items_center().overflow_hidden())
        .when(wrap_lines, |r| r.min_h(p.row_height).items_start().py_0p5())
        .min_w_0()
        .when_some(row_bg, |row, bg| row.bg(bg))
        .child(
            div()
                .w(px(46.))
                .flex_shrink_0()
                .pr_2()
                .text_right()
                .text_xs()
                .text_color(p.muted_fg)
                .child(format!("{}", line.line_no)),
        )
        .child(
            div()
                .w(px(16.))
                .flex_shrink_0()
                .text_center()
                .text_color(sign_color)
                .child(sign),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .when(!wrap_lines, |d| d.overflow_hidden().whitespace_nowrap())
                .when(wrap_lines, |d| {
                    d.whitespace_normal()
                        .pr(if is_left { px(8.) } else { px(20.) })
                })
                .text_color(p.fg)
                .child(code_el),
        )
        .when(line.missing_newline, |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .text_xs()
                    .text_color(p.muted_fg)
                    .child("∅"),
            )
        })
}

fn render_unified_line_row(
    row: &vinner_diff::UnifiedLineRow,
    wrap_lines: bool,
    p: &DiffPalette,
) -> AnyElement {
    let (row_bg, word_bg, sign, sign_color) = match row.kind {
        DiffLineKind::Context => (None, None, " ", p.muted_fg),
        DiffLineKind::Added => (Some(p.added_bg), Some(p.added_word_bg), "+", p.added_gutter),
        DiffLineKind::Removed | DiffLineKind::Modified => {
            (Some(p.removed_bg), Some(p.removed_word_bg), "-", p.removed_gutter)
        }
    };

    let old_no = row
        .old_line_no
        .map(|n| format!("{n}"))
        .unwrap_or_default();
    let new_no = row
        .new_line_no
        .map(|n| format!("{n}"))
        .unwrap_or_default();
    let code_el = render_diff_code_text(&row.text, &row.word_ranges, word_bg);

    h_flex()
        .w_full()
        .when(!wrap_lines, |r| r.h(p.row_height).items_center())
        .when(wrap_lines, |r| r.min_h(p.row_height).items_start().py_0p5())
        .font_family(p.mono_font.clone())
        .text_size(p.mono_size)
        .when_some(row_bg, |r, bg| r.bg(bg))
        .child(
            div()
                .w(px(46.))
                .flex_shrink_0()
                .pr_2()
                .text_right()
                .text_xs()
                .text_color(p.muted_fg)
                .child(old_no),
        )
        .child(
            div()
                .w(px(46.))
                .flex_shrink_0()
                .pr_2()
                .text_right()
                .text_xs()
                .text_color(p.muted_fg)
                .border_r_1()
                .border_color(p.border.alpha(0.5))
                .child(new_no),
        )
        .child(
            div()
                .w(px(18.))
                .flex_shrink_0()
                .text_center()
                .text_color(sign_color)
                .child(sign),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .when(!wrap_lines, |d| d.overflow_hidden().whitespace_nowrap())
                .when(wrap_lines, |d| d.whitespace_normal().pr_5())
                .text_color(p.fg)
                .child(code_el),
        )
        .when(row.missing_newline, |r| {
            r.child(
                div()
                    .flex_shrink_0()
                    .px_1p5()
                    .text_xs()
                    .text_color(p.muted_fg)
                    .child("No newline at EOF"),
            )
        })
        .into_any_element()
}

fn render_diff_code_text(
    text: &str,
    word_ranges: &[Range<usize>],
    word_bg: Option<Hsla>,
) -> StyledText {
    let (expanded, remapped) = expand_tabs_with_ranges(text, word_ranges, TAB_WIDTH);
    let Some(bg) = word_bg else {
        return StyledText::new(expanded);
    };
    if remapped.is_empty() {
        return StyledText::new(expanded);
    }
    let style = HighlightStyle {
        background_color: Some(bg),
        ..Default::default()
    };
    let highlights: Vec<(Range<usize>, HighlightStyle)> =
        remapped.into_iter().map(|r| (r, style)).collect();
    StyledText::new(expanded).with_highlights(highlights)
}

/// Expands `\t` into spaces (aligned to `tab_width` columns) while accurately remapping
/// UTF-8 byte ranges (such as `word_ranges`) to the expanded string's byte coordinates.
pub(crate) fn expand_tabs_with_ranges(
    text: &str,
    ranges: &[Range<usize>],
    tab_width: usize,
) -> (String, Vec<Range<usize>>) {
    if !text.contains('\t') {
        let clamped: Vec<Range<usize>> = ranges
            .iter()
            .filter_map(|r| {
                let start = r.start.min(text.len());
                let end = r.end.min(text.len());
                (start < end && text.is_char_boundary(start) && text.is_char_boundary(end))
                    .then_some(start..end)
            })
            .collect();
        return (text.to_string(), clamped);
    }

    let tab_width = tab_width.max(1);
    let mut out = String::with_capacity(text.len() + 16);
    // `byte_map[old_byte]` gives the new byte offset in `out` for every char boundary (and len).
    let mut byte_map = vec![0usize; text.len() + 1];
    let mut col = 0usize;

    for (old_byte, ch) in text.char_indices() {
        byte_map[old_byte] = out.len();
        if ch == '\t' {
            let spaces = tab_width - (col % tab_width);
            for _ in 0..spaces {
                out.push(' ');
            }
            col += spaces;
        } else {
            out.push(ch);
            col += 1;
        }
    }
    byte_map[text.len()] = out.len();

    let remapped = ranges
        .iter()
        .filter_map(|r| {
            let old_s = r.start.min(text.len());
            let old_e = r.end.min(text.len());
            if old_s >= old_e || !text.is_char_boundary(old_s) || !text.is_char_boundary(old_e) {
                return None;
            }
            let new_s = byte_map[old_s];
            let new_e = byte_map[old_e];
            (new_s < new_e).then_some(new_s..new_e)
        })
        .collect();

    (out, remapped)
}

fn count_diff_stats(layout: &DiffLayout) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for hunk in layout.hunks() {
        for change in &hunk.changes {
            removed += change.old_range.len();
            added += change.new_range.len();
        }
    }
    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::expand_tabs_with_ranges;

    #[test]
    fn expands_tabs_and_remaps_cjk_word_ranges() {
        let text = "\tlet msg = \"你好世界\";";
        let start = text.find("世界").unwrap();
        let end = start + "世界".len();
        let input_range = start..end;
        let (expanded, ranges) =
            expand_tabs_with_ranges(text, std::slice::from_ref(&input_range), 4);
        assert!(expanded.starts_with("    let msg"));
        assert_eq!(ranges.len(), 1);
        assert_eq!(&expanded[ranges[0].clone()], "世界");
    }
}
