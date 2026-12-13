use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    dialog::DialogFooter,
    h_flex,
    notification::Notification,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{GitMetaKind, WatchBatch};
use vinner_git::{
    BranchInfo, CancelHandle, FetchOptions, FileChangeKind, GitError, GitRepo, PushOptions,
    RepoStatus, SyncOutput, check_git_available,
};

use crate::status_bar::GitBranchStatus;

const WORKTREE_STATUS_DEBOUNCE: Duration = Duration::from_millis(150);
const GIT_META_STATUS_DEBOUNCE: Duration = Duration::from_millis(60);

/// Display layout mode for Diff views (remembered in memory across diff tabs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffViewMode {
    #[default]
    SideBySide,
    Unified,
}

/// High-level Git availability / discovery state for the current workspace root.
#[derive(Clone)]
pub enum GitRepoState {
    Checking,
    GitNotInstalled,
    NotARepository,
    Ready { repo: GitRepo, status: RepoStatus },
    Error(String),
}

/// Active remote sync operation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncOp {
    Fetch,
    Pull,
    Push,
}

impl SyncOp {
    pub fn label(self) -> &'static str {
        match self {
            SyncOp::Fetch => "Fetch",
            SyncOp::Pull => "Pull",
            SyncOp::Push => "Push",
        }
    }

    pub fn verb_ing(self) -> &'static str {
        match self {
            SyncOp::Fetch => "Fetching…",
            SyncOp::Pull => "Pulling…",
            SyncOp::Push => "Pushing…",
        }
    }
}

/// Live state of an in-flight fetch/pull/push operation.
#[derive(Clone)]
pub struct SyncState {
    pub op: SyncOp,
    pub cancel: CancelHandle,
    pub latest_line: String,
}

/// Events broadcast by [`GitController`] to workspace views, file tree, editors, diff, and log tabs.
pub enum GitEvent {
    StatusUpdated,
    IndexOrHeadChanged,
    WorktreeChanged(Vec<PathBuf>),
    SyncStateChanged,
    DiffModeChanged(DiffViewMode),
}

/// Unique notification type marker for the in-flight sync progress toast.
struct GitSyncProgressToastId;

/// Live entity rendered inside the persistent sync progress notification so streaming stderr
/// updates smoothly in place without re-animating the toast.
struct SyncProgressContent {
    op: SyncOp,
    lines: Vec<String>,
    cancel: CancelHandle,
}

impl SyncProgressContent {
    fn new(op: SyncOp, cancel: CancelHandle) -> Self {
        Self {
            op,
            lines: Vec::new(),
            cancel,
        }
    }

    fn push_line(&mut self, line: String, cx: &mut Context<Self>) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        // Keep the latest 4 non-empty progress lines so the toast stays compact.
        if self.lines.len() >= 4 {
            self.lines.remove(0);
        }
        self.lines.push(trimmed.to_string());
        cx.notify();
    }
}

impl Render for SyncProgressContent {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let mono = theme.mono_font_family.clone();
        let cancel = self.cancel.clone();
        let cancelling = cancel.is_cancelled();

        v_flex()
            .w_full()
            .gap_1p5()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(Icon::new(IconName::LoaderCircle).small())
                            .child(if cancelling {
                                format!("Cancelling {}…", self.op.label())
                            } else {
                                format!("Git {}", self.op.verb_ing())
                            }),
                    )
                    .child(
                        Button::new("git-sync-toast-cancel")
                            .small()
                            .danger()
                            .disabled(cancelling)
                            .label("Cancel")
                            .on_click(move |_, _window, _cx| {
                                cancel.cancel();
                            }),
                    ),
            )
            .child(if self.lines.is_empty() {
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Connecting to remote…")
                    .into_any_element()
            } else {
                v_flex()
                    .gap_0p5()
                    .children(self.lines.iter().map(|line| {
                        div()
                            .text_xs()
                            .font_family(mono.clone())
                            .text_color(muted)
                            .truncate()
                            .child(line.clone())
                    }))
                    .into_any_element()
            })
    }
}

/// Central workspace-scoped Git state & background task coordinator.
///
/// Guarantees:
/// - All `vinner-git` calls run via `cx.background_spawn`.
/// - Status refreshes are coalesced (at most one `git status` running at a time;
///   additional triggers while in flight schedule exactly one follow-up refresh).
/// - Stale async results after switching workspace root are discarded via `generation`.
pub struct GitController {
    workspace_root: Option<PathBuf>,
    state: GitRepoState,
    generation: u64,

    refresh_in_flight: bool,
    refresh_pending: bool,
    debounce_task: Option<Task<()>>,

    sync_state: Option<SyncState>,
    diff_mode: DiffViewMode,
    diff_wrap_lines: bool,
}

impl EventEmitter<GitEvent> for GitController {}

impl GitController {
    pub fn new(
        workspace_root: Option<PathBuf>,
        initial_diff_mode: DiffViewMode,
        initial_diff_wrap: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_state = if workspace_root.is_some() {
            GitRepoState::Checking
        } else {
            GitRepoState::NotARepository
        };
        let mut controller = Self {
            workspace_root,
            state: initial_state,
            generation: 1,
            refresh_in_flight: false,
            refresh_pending: false,
            debounce_task: None,
            sync_state: None,
            diff_mode: initial_diff_mode,
            diff_wrap_lines: initial_diff_wrap,
        };
        if controller.workspace_root.is_some() {
            controller.discover_and_refresh(cx);
        }
        controller
    }

    pub fn set_root(&mut self, new_root: Option<PathBuf>, cx: &mut Context<Self>) {
        if let Some(sync) = self.sync_state.take() {
            sync.cancel.cancel();
            cx.emit(GitEvent::SyncStateChanged);
        }
        self.workspace_root = new_root;
        self.generation = self.generation.wrapping_add(1);
        self.refresh_in_flight = false;
        self.refresh_pending = false;
        self.debounce_task = None;
        self.state = if self.workspace_root.is_some() {
            GitRepoState::Checking
        } else {
            GitRepoState::NotARepository
        };
        cx.emit(GitEvent::StatusUpdated);
        cx.emit(GitEvent::IndexOrHeadChanged);
        cx.notify();
        if self.workspace_root.is_some() {
            self.discover_and_refresh(cx);
        }
    }

    pub fn repo_state(&self) -> &GitRepoState {
        &self.state
    }

    pub fn repo(&self) -> Option<&GitRepo> {
        match &self.state {
            GitRepoState::Ready { repo, .. } => Some(repo),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<&RepoStatus> {
        match &self.state {
            GitRepoState::Ready { status, .. } => Some(status),
            _ => None,
        }
    }

    pub fn branch_status(&self) -> Option<GitBranchStatus> {
        self.status().map(|s| format_branch_status(&s.branch))
    }

    pub fn is_syncing(&self) -> bool {
        self.sync_state.is_some()
    }

    pub fn sync_state(&self) -> Option<&SyncState> {
        self.sync_state.as_ref()
    }

    pub fn cancel_sync(&self) {
        if let Some(sync) = &self.sync_state {
            sync.cancel.cancel();
        }
    }

    pub fn diff_mode(&self) -> DiffViewMode {
        self.diff_mode
    }

    pub fn set_diff_mode(&mut self, mode: DiffViewMode, cx: &mut Context<Self>) {
        if self.diff_mode != mode {
            self.diff_mode = mode;
            cx.emit(GitEvent::DiffModeChanged(mode));
            cx.notify();
        }
    }

    pub fn diff_wrap_lines(&self) -> bool {
        self.diff_wrap_lines
    }

    pub fn set_diff_wrap_lines(&mut self, wrap: bool, cx: &mut Context<Self>) {
        if self.diff_wrap_lines != wrap {
            self.diff_wrap_lines = wrap;
            cx.notify();
        }
    }

    /// Processes a debounced [`WatchBatch`] from `WorkspaceWatcher`.
    pub fn handle_watch_batch(&mut self, batch: &WatchBatch, cx: &mut Context<Self>) {
        if batch.is_empty() {
            return;
        }

        let git_index_or_head_changed = batch.needs_rescan
            || batch.git_meta.iter().any(|m| {
                matches!(
                    m.kind,
                    GitMetaKind::Head
                        | GitMetaKind::Index
                        | GitMetaKind::Refs
                        | GitMetaKind::OperationState
                )
            });

        if git_index_or_head_changed {
            match &self.state {
                GitRepoState::Ready { .. } => {
                    self.schedule_debounced_refresh(GIT_META_STATUS_DEBOUNCE, cx);
                    cx.emit(GitEvent::IndexOrHeadChanged);
                }
                GitRepoState::NotARepository | GitRepoState::Error(_) => {
                    // User may have run `git init` in the open workspace.
                    self.discover_and_refresh(cx);
                }
                GitRepoState::Checking | GitRepoState::GitNotInstalled => {}
            }
        }

        if !batch.worktree.is_empty()
            && matches!(self.state, GitRepoState::Ready { .. })
        {
            self.schedule_debounced_refresh(WORKTREE_STATUS_DEBOUNCE, cx);
            let paths: Vec<PathBuf> = batch
                .worktree
                .iter()
                .map(|c| c.abs_path.clone())
                .collect();
            cx.emit(GitEvent::WorktreeChanged(paths));
        }
    }

    /// Called immediately after any Git write operation (stage/unstage/discard/commit/branch/sync).
    pub fn notify_repo_mutated(&mut self, cx: &mut Context<Self>) {
        cx.emit(GitEvent::IndexOrHeadChanged);
        self.refresh_now(cx);
    }

    /// Triggers an immediate coalesced status refresh (or re-discovery if not currently Ready).
    pub fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.debounce_task = None;

        let repo = match &self.state {
            GitRepoState::Ready { repo, .. } => repo.clone(),
            GitRepoState::Checking => {
                self.refresh_pending = true;
                return;
            }
            GitRepoState::NotARepository
            | GitRepoState::GitNotInstalled
            | GitRepoState::Error(_) => {
                self.discover_and_refresh(cx);
                return;
            }
        };

        if self.refresh_in_flight {
            self.refresh_pending = true;
            return;
        }

        self.refresh_in_flight = true;
        self.refresh_pending = false;
        let generation = self.generation;

        cx.spawn(async move |this, cx| {
            let result = cx.background_spawn(async move { repo.status() }).await;

            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.refresh_in_flight = false;

                match result {
                    Ok(status) => {
                        if let GitRepoState::Ready {
                            status: cur_status, ..
                        } = &mut this.state
                        {
                            *cur_status = status;
                        }
                        cx.emit(GitEvent::StatusUpdated);
                        cx.notify();
                    }
                    Err(GitError::NotARepository { .. }) => {
                        this.state = GitRepoState::NotARepository;
                        cx.emit(GitEvent::StatusUpdated);
                        cx.emit(GitEvent::IndexOrHeadChanged);
                        cx.notify();
                    }
                    Err(GitError::GitNotFound) => {
                        this.state = GitRepoState::GitNotInstalled;
                        cx.emit(GitEvent::StatusUpdated);
                        cx.notify();
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "git status refresh failed");
                    }
                }

                if this.refresh_pending {
                    this.refresh_pending = false;
                    this.refresh_now(cx);
                }
            });
        })
        .detach();
    }

    fn schedule_debounced_refresh(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let generation = self.generation;
        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.debounce_task = None;
                this.refresh_now(cx);
            });
        }));
    }

    fn discover_and_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.workspace_root.clone() else {
            self.state = GitRepoState::NotARepository;
            cx.emit(GitEvent::StatusUpdated);
            cx.notify();
            return;
        };
        if self.refresh_in_flight {
            self.refresh_pending = true;
            return;
        }
        self.refresh_in_flight = true;
        self.refresh_pending = false;
        let generation = self.generation;

        cx.spawn(async move |this, cx| {
            let discovered = cx
                .background_spawn(async move {
                    if let Err(GitError::GitNotFound) = check_git_available() {
                        return GitRepoState::GitNotInstalled;
                    }
                    match GitRepo::open(&root) {
                        Ok(repo) => match repo.status() {
                            Ok(status) => GitRepoState::Ready { repo, status },
                            Err(GitError::NotARepository { .. }) => GitRepoState::NotARepository,
                            Err(GitError::GitNotFound) => GitRepoState::GitNotInstalled,
                            Err(err) => GitRepoState::Error(err.to_string()),
                        },
                        Err(GitError::NotARepository { .. }) => GitRepoState::NotARepository,
                        Err(GitError::GitNotFound) => GitRepoState::GitNotInstalled,
                        Err(err) => GitRepoState::Error(err.to_string()),
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.refresh_in_flight = false;
                let was_ready = matches!(this.state, GitRepoState::Ready { .. });
                let is_ready = matches!(discovered, GitRepoState::Ready { .. });
                this.state = discovered;
                cx.emit(GitEvent::StatusUpdated);
                if is_ready || was_ready {
                    cx.emit(GitEvent::IndexOrHeadChanged);
                }
                cx.notify();

                if this.refresh_pending {
                    this.refresh_pending = false;
                    this.refresh_now(cx);
                }
            });
        })
        .detach();
    }

    /// Runs `fetch`, `pull`, or `push` in the background with streaming stderr progress
    /// notifications, cancellation via [`CancelHandle`], and verbatim output reporting.
    pub fn start_sync(
        &mut self,
        op: SyncOp,
        push_options: Option<PushOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sync_state.is_some() {
            return;
        }
        let Some(repo) = self.repo().cloned() else {
            window.push_notification(
                Notification::warning("Current folder is not a Git repository"),
                cx,
            );
            return;
        };

        // Proactive push-without-upstream flow: inspect configured remotes in the background
        // (0 -> clear error, 1 -> use that remote, multiple -> let user pick).
        if op == SyncOp::Push
            && push_options.is_none()
            && let Some(status) = self.status()
            && status.branch.upstream.is_none()
            && !status.branch.detached
            && let Some(branch_name) = status.branch.head.clone()
        {
            let generation = self.generation;
            let repo_for_bg = repo.clone();
            cx.spawn_in(window, async move |this, cx| {
                let remotes_res = cx
                    .background_spawn(async move { repo_for_bg.list_remotes() })
                    .await;
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.generation != generation {
                        return;
                    }
                    match remotes_res {
                        Ok(remotes) => {
                            this.open_push_upstream_dialog(branch_name, remotes, window, cx);
                        }
                        Err(err) => {
                            let body = format_git_error_verbatim(&err);
                            open_git_output_dialog(
                                "Failed to Query Git Remotes",
                                &body,
                                true,
                                window,
                                cx,
                            );
                        }
                    }
                });
            })
            .detach();
            return;
        }

        let cancel = CancelHandle::new();
        self.sync_state = Some(SyncState {
            op,
            cancel: cancel.clone(),
            latest_line: "Connecting…".to_string(),
        });
        cx.emit(GitEvent::SyncStateChanged);
        cx.notify();

        let toast_content = cx.new(|_| SyncProgressContent::new(op, cancel.clone()));
        let toast_content_for_render = toast_content.clone();
        window.push_notification(
            Notification::new()
                .id::<GitSyncProgressToastId>()
                .autohide(false)
                .content(move |_, _, _| toast_content_for_render.clone().into_any_element()),
            cx,
        );

        let (progress_tx, progress_rx) = async_channel::bounded::<String>(128);
        let generation = self.generation;
        let cancel_for_bg = cancel.clone();
        let toast_for_stream = toast_content.clone();

        // Stream stderr progress lines onto the UI thread while sync runs.
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(line) = progress_rx.recv().await {
                let line_for_state = line.clone();
                toast_for_stream.update(cx, |view, cx| view.push_line(line, cx));
                let _ = this.update(cx, |this, cx| {
                    if let Some(sync) = &mut this.sync_state {
                        sync.latest_line = line_for_state;
                        cx.emit(GitEvent::SyncStateChanged);
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        cx.spawn_in(window, async move |this, cx| {
            let result: Result<SyncOutput, GitError> = cx
                .background_spawn(async move {
                    let mut on_progress = |line: &str| {
                        let _ = progress_tx.try_send(line.to_string());
                    };
                    match op {
                        SyncOp::Fetch => {
                            repo.fetch(FetchOptions::default(), Some(&cancel_for_bg), &mut on_progress)
                        }
                        SyncOp::Pull => repo.pull(Some(&cancel_for_bg), &mut on_progress),
                        SyncOp::Push => repo.push(
                            push_options.unwrap_or_default(),
                            Some(&cancel_for_bg),
                            &mut on_progress,
                        ),
                    }
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                window.remove_notification::<GitSyncProgressToastId>(cx);

                if this.generation != generation {
                    return;
                }
                this.sync_state = None;
                cx.emit(GitEvent::SyncStateChanged);
                this.notify_repo_mutated(cx);
                cx.notify();

                match result {
                    Ok(output) => {
                        let combined = combine_git_output(&output.stdout, &output.stderr);
                        if combined.is_empty() {
                            window.push_notification(
                                Notification::success(format!("Git {} completed", op.label())),
                                cx,
                            );
                        } else {
                            let summary = first_meaningful_line(&combined)
                                .unwrap_or("Completed")
                                .to_string();
                            let full_output = combined.clone();
                            let title_str = format!("Git {} Output", op.label());
                            window.push_notification(
                                Notification::success(format!(
                                    "Git {} completed: {summary}",
                                    op.label()
                                ))
                                .action(move |_, _, _| {
                                    let full_output = full_output.clone();
                                    let title_str = title_str.clone();
                                    Button::new("git-sync-view-output")
                                        .small()
                                        .label("Details")
                                        .on_click(move |_, window, cx| {
                                            open_git_output_dialog(
                                                &title_str,
                                                &full_output,
                                                false,
                                                window,
                                                cx,
                                            );
                                        })
                                }),
                                cx,
                            );
                        }
                    }
                    Err(GitError::Cancelled { .. }) => {
                        window.push_notification(
                            Notification::info(format!("Git {} cancelled", op.label())),
                            cx,
                        );
                    }
                    Err(err) => {
                        let body = format_git_error_verbatim(&err);
                        open_git_output_dialog(
                            &format!("Git {} Failed", op.label()),
                            &body,
                            true,
                            window,
                            cx,
                        );
                    }
                }
            });
        })
        .detach();
    }

    fn open_push_upstream_dialog(
        &mut self,
        branch_name: String,
        remotes: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if remotes.is_empty() {
            open_git_output_dialog(
                "No Git Remote Configured",
                &format!(
                    "Cannot push branch \"{branch_name}\" because this repository has no configured remotes.\n\n\
                     Add a remote first, for example:\n  git remote add origin <url>"
                ),
                true,
                window,
                cx,
            );
            return;
        }

        let weak = cx.entity().downgrade();
        if remotes.len() == 1 {
            let remote = remotes[0].clone();
            let branch_for_upstream = branch_name.clone();
            let remote_for_upstream = remote.clone();
            let weak_anyway = weak.clone();
            window.open_dialog(cx, move |dialog, _window, cx| {
                let muted = cx.theme().muted_foreground;
                let weak = weak.clone();
                let weak_anyway = weak_anyway.clone();
                let branch_for_upstream = branch_for_upstream.clone();
                let remote_for_upstream = remote_for_upstream.clone();
                let branch_label = branch_name.clone();
                let remote_label = remote.clone();
                dialog
                    .title("No Upstream Branch")
                    .w(px(460.))
                    .child(
                        v_flex()
                            .gap_1p5()
                            .child(format!(
                                "Branch \"{branch_label}\" has no configured upstream branch."
                            ))
                            .child(div().text_xs().text_color(muted).child(format!(
                                "Push with `--set-upstream {remote_label} {branch_label}` to publish and track this branch?"
                            ))),
                    )
                    .footer(
                        DialogFooter::new()
                            .child(
                                Button::new("push-upstream-cancel")
                                    .label("Cancel")
                                    .on_click(|_, window, cx| window.close_dialog(cx)),
                            )
                            .child(
                                Button::new("push-upstream-default")
                                    .label("Push Anyway")
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        let _ = weak_anyway.update(cx, |this, cx| {
                                            this.start_sync(
                                                SyncOp::Push,
                                                Some(PushOptions::default()),
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            )
                            .child(
                                Button::new("push-upstream-set")
                                    .primary()
                                    .label(format!("Set Upstream ({remote_label}/{branch_label})"))
                                    .on_click(move |_, window, cx| {
                                        window.close_dialog(cx);
                                        let opts = PushOptions {
                                            remote: Some(remote_for_upstream.clone()),
                                            refspec: Some(branch_for_upstream.clone()),
                                            set_upstream: true,
                                            force_with_lease: false,
                                        };
                                        let _ = weak.update(cx, |this, cx| {
                                            this.start_sync(
                                                SyncOp::Push,
                                                Some(opts),
                                                window,
                                                cx,
                                            );
                                        });
                                    }),
                            ),
                    )
            });
            return;
        }

        // Multiple configured remotes: let the user select which remote to push to.
        let default_ix = remotes
            .iter()
            .position(|r| r == "origin")
            .unwrap_or(0);
        let picker = cx.new(|_| RemotePickerState {
            remotes,
            selected_ix: default_ix,
        });
        let picker_for_submit = picker.clone();
        let branch_for_submit = branch_name.clone();

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let weak = weak.clone();
            let picker_view = picker.clone();
            let picker_for_submit = picker_for_submit.clone();
            let branch_label = branch_name.clone();
            let branch_for_submit = branch_for_submit.clone();
            let selected_remote = picker.read(cx).selected_remote().to_string();

            dialog
                .title("Select Remote to Push")
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_2()
                        .child(format!(
                            "Branch \"{branch_label}\" has no upstream branch. Choose a remote:"
                        ))
                        .child(picker_view)
                        .child(div().text_xs().text_color(muted).child(format!(
                            "Will run `git push --set-upstream {selected_remote} {branch_label}`."
                        ))),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("push-remote-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("push-remote-confirm")
                                .primary()
                                .label(format!("Push ({selected_remote}/{branch_label})"))
                                .on_click(move |_, window, cx| {
                                    let chosen_remote =
                                        picker_for_submit.read(cx).selected_remote().to_string();
                                    window.close_dialog(cx);
                                    let opts = PushOptions {
                                        remote: Some(chosen_remote),
                                        refspec: Some(branch_for_submit.clone()),
                                        set_upstream: true,
                                        force_with_lease: false,
                                    };
                                    let _ = weak.update(cx, |this, cx| {
                                        this.start_sync(SyncOp::Push, Some(opts), window, cx);
                                    });
                                }),
                        ),
                )
        });
    }
}

struct RemotePickerState {
    remotes: Vec<String>,
    selected_ix: usize,
}

impl RemotePickerState {
    fn selected_remote(&self) -> &str {
        self.remotes
            .get(self.selected_ix)
            .map(String::as_str)
            .unwrap_or("origin")
    }
}

impl Render for RemotePickerState {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let border = theme.border;
        let active_bg = theme.list_active;
        let hover_bg = theme.list_hover;
        let primary = theme.primary;
        let selected_ix = self.selected_ix;

        v_flex()
            .w_full()
            .rounded(theme.radius)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .children(self.remotes.iter().enumerate().map(|(ix, remote)| {
                let is_selected = ix == selected_ix;
                h_flex()
                    .id(("push-remote-option", ix))
                    .w_full()
                    .h(px(30.))
                    .px_2p5()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .text_sm()
                    .cursor_pointer()
                    .when(is_selected, |row| row.bg(active_bg))
                    .when(!is_selected, |row| row.hover(|s| s.bg(hover_bg)))
                    .when(ix > 0, |row| row.border_t_1().border_color(border.alpha(0.5)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_ix = ix;
                        cx.notify();
                        window.refresh();
                    }))
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(Icon::new(assets::IconName::CloudDownload).small())
                            .child(remote.clone()),
                    )
                    .when(is_selected, |row| {
                        row.child(Icon::new(IconName::Check).small().text_color(primary))
                    })
            }))
    }
}

/// Formats a [`BranchInfo`] into the status bar's [`GitBranchStatus`].
pub fn format_branch_status(branch: &BranchInfo) -> GitBranchStatus {
    let branch_name: SharedString = if let Some(head) = &branch.head {
        head.clone().into()
    } else if branch.detached {
        let short = branch
            .oid
            .as_deref()
            .map(|o| &o[..o.len().min(7)])
            .unwrap_or("HEAD");
        format!("@{short}").into()
    } else {
        "HEAD".into()
    };

    let detail = match (branch.ahead, branch.behind) {
        (0, 0) => None,
        (a, 0) => Some(format!("↑{a}").into()),
        (0, b) => Some(format!("↓{b}").into()),
        (a, b) => Some(format!("↑{a} ↓{b}").into()),
    };

    GitBranchStatus {
        branch_name,
        detail,
    }
}

/// Converts an absolute path to a forward-slash repo-relative path for `GitRepo`.
pub fn repo_rel_path(repo: &GitRepo, abs_path: &Path) -> Option<String> {
    let root = repo.worktree_root();
    let rel = if let Ok(r) = abs_path.strip_prefix(root) {
        r.to_path_buf()
    } else {
        let canon_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let canon_path = abs_path
            .canonicalize()
            .unwrap_or_else(|_| abs_path.to_path_buf());
        canon_path.strip_prefix(&canon_root).ok()?.to_path_buf()
    };

    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            parts.push(seg.to_string_lossy());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// Resolves a forward-slash repo-relative path to an absolute filesystem path under `repo`.
pub fn abs_path_from_repo_rel(repo: &GitRepo, repo_rel: &str) -> PathBuf {
    let joined = repo.worktree_root().join(repo_rel);
    joined.canonicalize().unwrap_or(joined)
}

/// Splits a forward-slash repo-relative path into `(filename, optional_parent_dir)`.
pub fn split_repo_path(path: &str) -> (&str, Option<&str>) {
    match path.rfind('/') {
        Some(idx) => (&path[idx + 1..], Some(&path[..idx])),
        None => (path, None),
    }
}

/// Single-letter status badge for [`FileChangeKind`].
pub fn change_kind_letter(kind: FileChangeKind) -> &'static str {
    match kind {
        FileChangeKind::Added => "A",
        FileChangeKind::Modified => "M",
        FileChangeKind::Deleted => "D",
        FileChangeKind::Renamed => "R",
        FileChangeKind::Copied => "C",
        FileChangeKind::TypeChanged => "T",
    }
}

/// Theme status color for [`FileChangeKind`].
pub fn change_kind_color(kind: FileChangeKind, cx: &App) -> Hsla {
    let (created, modified, deleted) = change_bar_colors(cx);
    match kind {
        FileChangeKind::Added => created,
        FileChangeKind::Deleted => deleted,
        FileChangeKind::Modified
        | FileChangeKind::Renamed
        | FileChangeKind::Copied
        | FileChangeKind::TypeChanged => modified,
    }
}

/// `(added, modified, deleted)` colors shared by editor change bars, file names and status
/// letters. Modified is the theme's blue, matching PyCharm's convention.
pub fn change_bar_colors(cx: &App) -> (Hsla, Hsla, Hsla) {
    let theme = cx.theme();
    let status = &theme.highlight_theme.style.status;
    (status.created(cx), theme.blue, status.deleted(cx))
}

/// Formats a [`GitError`] preserving verbatim `stderr` and `stdout` (including hook output).
pub fn format_git_error_verbatim(err: &GitError) -> String {
    match err {
        GitError::CommandFailed {
            command,
            exit_code,
            stdout,
            stderr,
        } => {
            let mut out = String::new();
            let combined = combine_git_output(stdout, stderr);
            if !combined.is_empty() {
                out.push_str(&combined);
            } else {
                out.push_str(&format!(
                    "`{command}` exited with status {}",
                    exit_code.map_or_else(|| "unknown".into(), |c| c.to_string())
                ));
            }
            out
        }
        other => other.to_string(),
    }
}

/// Combines non-empty `stdout` and `stderr` verbatim.
pub fn combine_git_output(stdout: &str, stderr: &str) -> String {
    let out_trim = stdout.trim();
    let err_trim = stderr.trim();
    match (out_trim.is_empty(), err_trim.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out_trim.to_string(),
        (true, false) => err_trim.to_string(),
        (false, false) => format!("{err_trim}\n\n{out_trim}"),
    }
}

pub fn first_meaningful_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|l| !l.is_empty())
}

/// Opens a scrollable monospace dialog displaying verbatim Git/hook output or error diagnostics.
pub fn open_git_output_dialog(
    title: &str,
    body: &str,
    is_error: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let title: SharedString = title.to_string().into();
    let body = body.to_string();
    window.open_dialog(cx, move |dialog, _window, cx| {
        let theme = cx.theme();
        let border = theme.border;
        let muted_bg = theme.muted;
        let mono = theme.mono_font_family.clone();
        let accent = if is_error { theme.danger } else { theme.info };

        dialog
            .title(title.clone())
            .w(px(560.))
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        div()
                            .id("git-output-scroll")
                            .w_full()
                            .max_h(px(340.))
                            .overflow_y_scroll()
                            .p_2p5()
                            .rounded(theme.radius)
                            .bg(muted_bg)
                            .border_1()
                            .border_color(border)
                            .font_family(mono)
                            .text_xs()
                            .when(is_error, |d| d.border_color(accent.alpha(0.5)))
                            .child(body.clone()),
                    ),
            )
            .footer(
                DialogFooter::new().child(
                    Button::new("git-output-dialog-close")
                        .primary()
                        .label("Close")
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    });
}

/// Formats a Unix epoch timestamp (seconds) into a compact human-readable relative date string.
pub fn format_relative_time(unix_ts: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_relative_time_from(unix_ts, now)
}

pub fn format_relative_time_from(unix_ts: i64, now_ts: i64) -> String {
    let delta = now_ts.saturating_sub(unix_ts);
    if delta < 0 {
        return "in the future".to_string();
    }
    const MIN: i64 = 60;
    const HOUR: i64 = 60 * MIN;
    const DAY: i64 = 24 * HOUR;
    const WEEK: i64 = 7 * DAY;
    const MONTH: i64 = 30 * DAY;
    const YEAR: i64 = 365 * DAY;

    if delta < 45 {
        "just now".to_string()
    } else if delta < HOUR {
        format!("{}m ago", (delta / MIN).max(1))
    } else if delta < DAY {
        format!("{}h ago", delta / HOUR)
    } else if delta < WEEK {
        format!("{}d ago", delta / DAY)
    } else if delta < MONTH {
        format!("{}w ago", delta / WEEK)
    } else if delta < YEAR {
        format!("{}mo ago", (delta / MONTH).max(1))
    } else {
        format!("{}y ago", delta / YEAR)
    }
}

#[cfg(test)]
mod tests {
    use super::{format_branch_status, format_relative_time_from};
    use vinner_git::BranchInfo;

    #[test]
    fn formats_branch_status_for_normal_detached_and_ahead_behind() {
        let normal = BranchInfo {
            oid: Some("0123456789abcdef".into()),
            head: Some("main".into()),
            detached: false,
            upstream: Some("origin/main".into()),
            ahead: 2,
            behind: 1,
        };
        let status = format_branch_status(&normal);
        assert_eq!(status.branch_name.as_ref(), "main");
        assert_eq!(status.detail.as_deref(), Some("↑2 ↓1"));

        let detached = BranchInfo {
            oid: Some("abcdef1234567890".into()),
            head: None,
            detached: true,
            upstream: None,
            ahead: 0,
            behind: 0,
        };
        let status = format_branch_status(&detached);
        assert_eq!(status.branch_name.as_ref(), "@abcdef1");
        assert_eq!(status.detail, None);
    }

    #[test]
    fn formats_relative_times_cleanly() {
        let now = 1_700_000_000;
        assert_eq!(format_relative_time_from(now - 10, now), "just now");
        assert_eq!(format_relative_time_from(now - 300, now), "5m ago");
        assert_eq!(format_relative_time_from(now - 7200, now), "2h ago");
        assert_eq!(format_relative_time_from(now - 3 * 86400, now), "3d ago");
        assert_eq!(format_relative_time_from(now - 14 * 86400, now), "2w ago");
        assert_eq!(format_relative_time_from(now - 65 * 86400, now), "2mo ago");
        assert_eq!(format_relative_time_from(now - 400 * 86400, now), "1y ago");
    }
}
