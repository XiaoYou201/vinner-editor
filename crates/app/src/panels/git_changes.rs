use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::DialogFooter,
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    list::ListItem,
    notification::Notification,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_git::{CommitOptions, FileChangeKind, StatusEntry};

use crate::git_state::{
    GitController, GitEvent, GitRepoState, abs_path_from_repo_rel, change_kind_color,
    change_kind_letter, combine_git_output, first_meaningful_line, format_git_error_verbatim,
    open_git_output_dialog, split_repo_path,
};

const LIST_ROW_HEIGHT: Rems = rems(1.75);

/// Events emitted by [`GitChangesPanel`] toward `WorkspaceView`.
pub enum GitPanelEvent {
    OpenDiff {
        path: String,
        staged: bool,
        orig_path: Option<String>,
    },
    OpenFile(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Conflicts,
    Staged,
    Changes,
    Untracked,
}

impl SectionKind {
    fn title(self) -> &'static str {
        match self {
            SectionKind::Conflicts => "CONFLICTS",
            SectionKind::Staged => "STAGED",
            SectionKind::Changes => "CHANGES",
            SectionKind::Untracked => "UNTRACKED",
        }
    }
}

#[derive(Clone)]
enum GitListRow {
    SectionHeader {
        section: SectionKind,
        count: usize,
        collapsed: bool,
    },
    File {
        section: SectionKind,
        entry: StatusEntry,
    },
}

/// "Changes" tab of the bottom Git tool window: grouped changes list (Conflicts / Staged /
/// Changes / Untracked) with per-file and bulk stage/unstage/discard operations on the left, and
/// the multi-line Commit box with Amend + Cmd+Enter on the right.
pub struct GitChangesPanel {
    git: Entity<GitController>,
    rows: Vec<GitListRow>,
    conflicts_count: usize,
    staged_count: usize,
    changes_count: usize,
    untracked_count: usize,

    collapsed_conflicts: bool,
    collapsed_staged: bool,
    collapsed_changes: bool,
    collapsed_untracked: bool,

    selected_ix: Option<usize>,
    scroll_handle: UniformListScrollHandle,

    /// Lazily constructed on first render/focus so startup without the Git panel
    /// pays zero Textarea/list-row allocation cost.
    commit_input: Option<Entity<TextareaState>>,
    _input_sub: Option<Subscription>,
    initialized: bool,
    amend: bool,
    last_prefilled_amend_msg: Option<String>,
    committing: bool,
    busy_op: bool,

    focus_handle: FocusHandle,
    _git_sub: Subscription,
}

impl EventEmitter<GitPanelEvent> for GitChangesPanel {}

impl GitChangesPanel {
    pub fn new(git: Entity<GitController>, cx: &mut Context<Self>) -> Self {
        let git_sub = cx.subscribe(&git, |this, _git, event: &GitEvent, cx| match event {
            GitEvent::StatusUpdated | GitEvent::SyncStateChanged => {
                if this.initialized {
                    this.rebuild_rows(cx);
                    cx.notify();
                } else {
                    let prev_total = this.total_changes();
                    this.refresh_counts_only(cx);
                    if this.total_changes() != prev_total {
                        cx.notify();
                    }
                }
            }
            _ => {}
        });

        let mut panel = Self {
            git,
            rows: Vec::new(),
            conflicts_count: 0,
            staged_count: 0,
            changes_count: 0,
            untracked_count: 0,
            collapsed_conflicts: false,
            collapsed_staged: false,
            collapsed_changes: false,
            collapsed_untracked: false,
            selected_ix: None,
            scroll_handle: UniformListScrollHandle::new(),
            commit_input: None,
            _input_sub: None,
            initialized: false,
            amend: false,
            last_prefilled_amend_msg: None,
            committing: false,
            busy_op: false,
            focus_handle: cx.focus_handle(),
            _git_sub: git_sub,
        };
        panel.refresh_counts_only(cx);
        panel
    }

    fn total_changes(&self) -> usize {
        self.conflicts_count + self.staged_count + self.changes_count + self.untracked_count
    }

    fn refresh_counts_only(&mut self, cx: &App) {
        let Some(status) = self.git.read(cx).status() else {
            self.conflicts_count = 0;
            self.staged_count = 0;
            self.changes_count = 0;
            self.untracked_count = 0;
            return;
        };
        self.conflicts_count = status.conflicted_entries().count();
        self.staged_count = status.staged_entries().count();
        self.changes_count = status
            .entries
            .iter()
            .filter(|e| e.unstaged.is_some() && !e.is_conflicted())
            .count();
        self.untracked_count = status.untracked_entries().count();
    }

    fn ensure_initialized(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TextareaState> {
        if let Some(input) = &self.commit_input {
            return input.clone();
        }
        let commit_input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(3, 6)
                .placeholder("Commit message (⌘↵ to commit)…")
        });
        let input_sub = cx.subscribe(&commit_input, |_this, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        self.commit_input = Some(commit_input.clone());
        self._input_sub = Some(input_sub);
        self.initialized = true;
        self.rebuild_rows(cx);
        commit_input
    }

    pub fn focus_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_initialized(window, cx);
        window.focus(&self.focus_handle, cx);
    }

    pub fn focus_commit_box(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let commit_input = self.ensure_initialized(window, cx);
        commit_input.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Programmatic commit helper exercising the exact same UI commit code path (used by
    /// verification flags and tests).
    pub fn set_commit_message_and_submit(
        &mut self,
        message: String,
        amend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let commit_input = self.ensure_initialized(window, cx);
        self.amend = amend;
        commit_input.update(cx, |state, cx| state.set_value(message, window, cx));
        self.submit_commit(window, cx);
    }

    pub fn stage_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        if self.busy_op {
            return;
        }
        self.busy_op = true;
        cx.notify();
        self.run_write_op(
            "Stage All",
            move || repo.stage_all(),
            window,
            cx,
        );
    }

    pub fn unstage_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        if self.busy_op {
            return;
        }
        self.busy_op = true;
        cx.notify();
        self.run_write_op(
            "Unstage All",
            move || repo.unstage_all(),
            window,
            cx,
        );
    }

    fn rebuild_rows(&mut self, cx: &App) {
        self.rows.clear();
        self.conflicts_count = 0;
        self.staged_count = 0;
        self.changes_count = 0;
        self.untracked_count = 0;

        let Some(status) = self.git.read(cx).status() else {
            self.selected_ix = None;
            return;
        };

        let conflicts: Vec<StatusEntry> = status.conflicted_entries().cloned().collect();
        let staged: Vec<StatusEntry> = status.staged_entries().cloned().collect();
        let changes: Vec<StatusEntry> = status
            .entries
            .iter()
            .filter(|e| e.unstaged.is_some() && !e.is_conflicted())
            .cloned()
            .collect();
        let untracked: Vec<StatusEntry> = status.untracked_entries().cloned().collect();

        self.conflicts_count = conflicts.len();
        self.staged_count = staged.len();
        self.changes_count = changes.len();
        self.untracked_count = untracked.len();

        self.push_section(SectionKind::Conflicts, conflicts, self.collapsed_conflicts);
        self.push_section(SectionKind::Staged, staged, self.collapsed_staged);
        self.push_section(SectionKind::Changes, changes, self.collapsed_changes);
        self.push_section(SectionKind::Untracked, untracked, self.collapsed_untracked);

        if let Some(sel) = self.selected_ix
            && sel >= self.rows.len()
        {
            self.selected_ix = None;
        }
    }

    fn push_section(&mut self, section: SectionKind, entries: Vec<StatusEntry>, collapsed: bool) {
        if entries.is_empty() {
            return;
        }
        self.rows.push(GitListRow::SectionHeader {
            section,
            count: entries.len(),
            collapsed,
        });
        if !collapsed {
            for entry in entries {
                self.rows.push(GitListRow::File { section, entry });
            }
        }
    }

    fn toggle_section(&mut self, section: SectionKind, cx: &mut Context<Self>) {
        match section {
            SectionKind::Conflicts => self.collapsed_conflicts = !self.collapsed_conflicts,
            SectionKind::Staged => self.collapsed_staged = !self.collapsed_staged,
            SectionKind::Changes => self.collapsed_changes = !self.collapsed_changes,
            SectionKind::Untracked => self.collapsed_untracked = !self.collapsed_untracked,
        }
        self.rebuild_rows(cx);
        cx.notify();
    }

    fn stage_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        self.run_write_op("Stage File", move || repo.stage_file(&path), window, cx);
    }

    fn unstage_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        self.run_write_op("Unstage File", move || repo.unstage_file(&path), window, cx);
    }

    fn stage_section_files(
        &mut self,
        section: SectionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let Some(status) = self.git.read(cx).status() else {
            return;
        };
        let paths: Vec<String> = match section {
            SectionKind::Changes => status
                .entries
                .iter()
                .filter(|e| e.unstaged.is_some() && !e.is_conflicted())
                .map(|e| e.path.clone())
                .collect(),
            SectionKind::Untracked => status.untracked_entries().map(|e| e.path.clone()).collect(),
            SectionKind::Conflicts => status.conflicted_entries().map(|e| e.path.clone()).collect(),
            SectionKind::Staged => return,
        };
        if paths.is_empty() {
            return;
        }
        self.run_write_op("Stage Files", move || repo.stage_files(&paths), window, cx);
    }

    fn confirm_discard_file(
        &mut self,
        path: String,
        is_untracked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let weak = cx.entity().downgrade();
        let path_for_exec = path.clone();

        window.open_dialog(cx, move |dialog, _window, cx| {
            let muted = cx.theme().muted_foreground;
            let weak = weak.clone();
            let path_for_exec = path_for_exec.clone();
            let display_path = path.clone();

            let (title, lead, detail, confirm_label) = if is_untracked {
                (
                    "Delete Untracked File?",
                    format!("Permanently delete untracked file \"{display_path}\"?"),
                    "This file is not tracked by Git and will be permanently removed from disk.",
                    "Delete File",
                )
            } else {
                (
                    "Discard Changes?",
                    format!("Discard all unstaged changes in \"{display_path}\"?"),
                    "Your working tree modifications will be reverted to the Git index. This cannot be undone.",
                    "Discard Changes",
                )
            };

            dialog
                .title(title)
                .w(px(460.))
                .child(
                    v_flex()
                        .gap_1()
                        .child(lead)
                        .child(div().text_xs().text_color(muted).child(detail)),
                )
                .footer(
                    DialogFooter::new()
                        .child(
                            Button::new("git-discard-cancel")
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("git-discard-confirm")
                                .danger()
                                .label(confirm_label)
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    let _ = weak.update(cx, |this, cx| {
                                        this.execute_discard_file(
                                            path_for_exec.clone(),
                                            is_untracked,
                                            window,
                                            cx,
                                        );
                                    });
                                }),
                        ),
                )
        });
    }

    fn execute_discard_file(
        &mut self,
        path: String,
        is_untracked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let label = if is_untracked {
            "Delete Untracked File"
        } else {
            "Discard Changes"
        };
        self.run_write_op(
            label,
            move || repo.discard_file(&path, is_untracked),
            window,
            cx,
        );
    }

    fn run_write_op<F>(
        &mut self,
        op_name: &'static str,
        op: F,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) where
        F: FnOnce() -> Result<(), vinner_git::GitError> + Send + 'static,
    {
        self.busy_op = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx.background_spawn(async move { op() }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy_op = false;
                this.git.update(cx, |git, cx| git.notify_repo_mutated(cx));
                if let Err(err) = res {
                    let body = format_git_error_verbatim(&err);
                    open_git_output_dialog(&format!("{op_name} Failed"), &body, true, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_amend(&mut self, checked: bool, window: &mut Window, cx: &mut Context<Self>) {
        let commit_input = self.ensure_initialized(window, cx);
        self.amend = checked;
        if !checked {
            // Clear only if the box still contains our untouched prefilled amend message.
            let current = commit_input.read(cx).value().to_string();
            if self.last_prefilled_amend_msg.as_deref() == Some(current.as_str()) {
                commit_input.update(cx, |state, cx| state.set_value("", window, cx));
            }
            self.last_prefilled_amend_msg = None;
            cx.notify();
            return;
        }

        let Some(repo) = self.git.read(cx).repo().cloned() else {
            cx.notify();
            return;
        };
        let is_empty = commit_input.read(cx).value().trim().is_empty();
        if !is_empty {
            cx.notify();
            return;
        }

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_spawn(async move { repo.last_commit_message() })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.amend {
                    return;
                }
                match res {
                    Ok(msg) => {
                        if let Some(input) = &this.commit_input
                            && input.read(cx).value().trim().is_empty()
                        {
                            this.last_prefilled_amend_msg = Some(msg.clone());
                            input.update(cx, |state, cx| state.set_value(msg, window, cx));
                        }
                    }
                    Err(err) => {
                        this.amend = false;
                        window.push_notification(
                            Notification::warning(format!(
                                "Cannot amend: {}",
                                format_git_error_verbatim(&err)
                            )),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn can_commit(&self, cx: &App) -> bool {
        if self.committing || self.conflicts_count > 0 {
            return false;
        }
        if !self.amend && self.staged_count == 0 {
            return false;
        }
        self.commit_input
            .as_ref()
            .is_some_and(|input| !input.read(cx).value().trim().is_empty())
    }

    fn submit_commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_commit(cx) {
            return;
        }
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let Some(message) = self
            .commit_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
        else {
            return;
        };
        let amend = self.amend;

        self.committing = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let res = cx
                .background_spawn(async move {
                    repo.commit(
                        &message,
                        CommitOptions {
                            amend,
                            allow_empty: false,
                        },
                    )
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.committing = false;
                this.git.update(cx, |git, cx| git.notify_repo_mutated(cx));

                match res {
                    Ok(result) => {
                        if let Some(input) = &this.commit_input {
                            input.update(cx, |state, cx| state.set_value("", window, cx));
                        }
                        this.amend = false;
                        this.last_prefilled_amend_msg = None;

                        let short_oid = &result.oid[..result.oid.len().min(7)];
                        let verb = if amend { "Amended" } else { "Committed" };
                        let hook_output = combine_git_output(&result.stdout, &result.stderr);
                        if hook_output.is_empty() {
                            window.push_notification(
                                Notification::success(format!("{verb} {short_oid}")),
                                cx,
                            );
                        } else {
                            let first = first_meaningful_line(&hook_output)
                                .unwrap_or(short_oid)
                                .to_string();
                            let output_full = hook_output.clone();
                            window.push_notification(
                                Notification::success(format!("{verb} {short_oid}: {first}"))
                                    .action(move |_, _, _| {
                                        let output_full = output_full.clone();
                                        Button::new("git-commit-view-output")
                                            .small()
                                            .label("Output")
                                            .on_click(move |_, window, cx| {
                                                open_git_output_dialog(
                                                    "Git Commit Output",
                                                    &output_full,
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
                    Err(err) => {
                        let body = format_git_error_verbatim(&err);
                        open_git_output_dialog("Git Commit Failed", &body, true, window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_file_in_editor(&self, repo_rel: &str, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo() else {
            return;
        };
        let abs = abs_path_from_repo_rel(repo, repo_rel);
        cx.emit(GitPanelEvent::OpenFile(abs));
    }

    fn render_empty_or_status_state(
        &self,
        icon: IconName,
        title: &'static str,
        detail: String,
        show_retry: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let git = self.git.clone();

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .px_4()
            .child(Icon::new(icon).large().text_color(muted))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_center()
                    .child(title),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .text_center()
                    .child(detail),
            )
            .when(show_retry, |col| {
                col.child(
                    Button::new("git-panel-retry")
                        .small()
                        .label("Refresh")
                        .on_click(move |_, _window, cx| {
                            git.update(cx, |g, cx| g.refresh_now(cx));
                        }),
                )
            })
    }
}

impl Focusable for GitChangesPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GitChangesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let commit_input = self.ensure_initialized(window, cx);
        let theme = cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_fg = theme.sidebar_foreground;
        let muted_fg = theme.muted_foreground;
        let border_color = theme.sidebar_border;
        let muted_bg = theme.muted;
        let danger = theme.danger;
        let mono_font = theme.mono_font_family.clone();

        let repo_state = self.git.read(cx).repo_state().clone();
        let sync_state = self.git.read(cx).sync_state().cloned();

        let content: AnyElement = match repo_state {
            GitRepoState::Checking => self
                .render_empty_or_status_state(
                    IconName::Loader,
                    "Checking Git repository…",
                    "Inspecting workspace status.".to_string(),
                    false,
                    cx,
                )
                .into_any_element(),
            GitRepoState::GitNotInstalled => self
                .render_empty_or_status_state(
                    IconName::TriangleAlert,
                    "Git is not installed",
                    "Install Git and ensure the `git` binary is on your PATH.".to_string(),
                    true,
                    cx,
                )
                .into_any_element(),
            GitRepoState::NotARepository => self
                .render_empty_or_status_state(
                    IconName::Info,
                    "Not a Git repository",
                    "Open a folder containing a Git repository to inspect changes and history."
                        .to_string(),
                    true,
                    cx,
                )
                .into_any_element(),
            GitRepoState::Error(msg) => self
                .render_empty_or_status_state(IconName::CircleX, "Git error", msg, true, cx)
                .into_any_element(),
            GitRepoState::Ready { .. } => {
                let git_cancel = self.git.clone();

                let sync_banner = sync_state.map(|sync| {
                    h_flex()
                        .w_full()
                        .px_2()
                        .py_1()
                        .items_center()
                        .justify_between()
                        .gap_1p5()
                        .bg(muted_bg)
                        .border_b_1()
                        .border_color(border_color)
                        .text_xs()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_1()
                                .child(Icon::new(IconName::LoaderCircle).small())
                                .child(div().truncate().text_color(muted_fg).child(format!(
                                    "{} {}",
                                    sync.op.verb_ing(),
                                    sync.latest_line
                                ))),
                        )
                        .child(
                            Button::new("git-inline-sync-cancel")
                                .small()
                                .ghost()
                                .label("Cancel")
                                .on_click(move |_, _window, cx| {
                                    git_cancel.read(cx).cancel_sync();
                                }),
                        )
                });

                let row_count = self.rows.len();
                let selected_ix = self.selected_ix;
                let view_handle = cx.entity().clone();

                let list_area: AnyElement = if row_count == 0 {
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .items_center()
                        .justify_center()
                        .gap_1p5()
                        .px_4()
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .large()
                                .text_color(cx.theme().highlight_theme.style.status.created(cx)),
                        )
                        .child(div().text_xs().text_color(muted_fg).child("Working tree clean"))
                        .into_any_element()
                } else {
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(
                            uniform_list(
                                "git-changes-list",
                                row_count,
                                move |range, _window, cx| {
                                    let panel = view_handle.read(cx);
                                    let theme = cx.theme();
                                    let muted = theme.muted_foreground;
                                    let created = theme.highlight_theme.style.status.created(cx);
                                    let danger_c = theme.danger;

                                    range
                                        .map(|ix| {
                                            let row = &panel.rows[ix];
                                            let is_selected = selected_ix == Some(ix);
                                            let view_click = view_handle.clone();

                                            match row {
                                                GitListRow::SectionHeader {
                                                    section,
                                                    count,
                                                    collapsed,
                                                } => {
                                                    let section = *section;
                                                    let count = *count;
                                                    let collapsed = *collapsed;
                                                    let view_action = view_handle.clone();
                                                    let header_color =
                                                        if section == SectionKind::Conflicts {
                                                            danger_c
                                                        } else {
                                                            muted
                                                        };

                                                    h_flex()
                                                        .id(("git-section", ix))
                                                        .w_full()
                                                        .h(LIST_ROW_HEIGHT)
                                                        .pl_2()
                                                        .pr_5()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_1()
                                                        .cursor_pointer()
                                                        .hover(|s| s.bg(theme.list_hover))
                                                        .on_click(move |_, _window, cx| {
                                                            view_click.update(cx, |this, cx| {
                                                                this.toggle_section(section, cx);
                                                            });
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .text_xs()
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(header_color)
                                                                .child(
                                                                    Icon::new(if collapsed {
                                                                        IconName::ChevronRight
                                                                    } else {
                                                                        IconName::ChevronDown
                                                                    })
                                                                    .small(),
                                                                )
                                                                .child(section.title())
                                                                .child(
                                                                    div()
                                                                        .px_1()
                                                                        .rounded(px(8.))
                                                                        .bg(theme.muted)
                                                                        .text_xs()
                                                                        .child(format!("{count}")),
                                                                ),
                                                        )
                                                        .child(match section {
                                                            SectionKind::Staged => {
                                                                Button::new(("git-unstage-all", ix))
                                                                    .icon(IconName::Minus)
                                                                    .small()
                                                                    .ghost()
                                                                    .tab_stop(false)
                                                                    .tooltip("Unstage All")
                                                                    .on_click(move |_, window, cx| {
                                                                        cx.stop_propagation();
                                                                        view_action.update(cx, |this, cx| {
                                                                            this.unstage_all(window, cx);
                                                                        });
                                                                    })
                                                                    .into_any_element()
                                                            }
                                                            SectionKind::Changes => {
                                                                Button::new(("git-stage-changes", ix))
                                                                    .icon(IconName::Plus)
                                                                    .small()
                                                                    .ghost()
                                                                    .tab_stop(false)
                                                                    .tooltip("Stage All Changes")
                                                                    .on_click(move |_, window, cx| {
                                                                        cx.stop_propagation();
                                                                        view_action.update(cx, |this, cx| {
                                                                            this.stage_section_files(
                                                                                SectionKind::Changes,
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        });
                                                                    })
                                                                    .into_any_element()
                                                            }
                                                            SectionKind::Untracked => {
                                                                Button::new(("git-stage-untracked", ix))
                                                                    .icon(IconName::Plus)
                                                                    .small()
                                                                    .ghost()
                                                                    .tab_stop(false)
                                                                    .tooltip("Stage All Untracked")
                                                                    .on_click(move |_, window, cx| {
                                                                        cx.stop_propagation();
                                                                        view_action.update(cx, |this, cx| {
                                                                            this.stage_section_files(
                                                                                SectionKind::Untracked,
                                                                                window,
                                                                                cx,
                                                                            );
                                                                        });
                                                                    })
                                                                    .into_any_element()
                                                            }
                                                            SectionKind::Conflicts => {
                                                                div().into_any_element()
                                                            }
                                                        })
                                                        .into_any_element()
                                                }
                                                GitListRow::File { section, entry } => {
                                                    let section = *section;
                                                    let path = entry.path.clone();
                                                    let orig_path = entry.orig_path.clone();
                                                    let (name, parent_dir) = split_repo_path(&path);
                                                    let name = name.to_string();
                                                    let subtitle = if let Some(orig) = &orig_path {
                                                        Some(format!("← {orig}"))
                                                    } else {
                                                        parent_dir.map(ToString::to_string)
                                                    };

                                                    let (badge, badge_color) = match section {
                                                        SectionKind::Conflicts => ("!", danger_c),
                                                        SectionKind::Untracked => ("U", created),
                                                        SectionKind::Staged => {
                                                            let kind = entry
                                                                .staged
                                                                .unwrap_or(FileChangeKind::Modified);
                                                            (
                                                                change_kind_letter(kind),
                                                                change_kind_color(kind, cx),
                                                            )
                                                        }
                                                        SectionKind::Changes => {
                                                            let kind = entry
                                                                .unstaged
                                                                .unwrap_or(FileChangeKind::Modified);
                                                            (
                                                                change_kind_letter(kind),
                                                                change_kind_color(kind, cx),
                                                            )
                                                        }
                                                    };

                                                    let is_deleted = match section {
                                                        SectionKind::Staged => {
                                                            entry.staged == Some(FileChangeKind::Deleted)
                                                        }
                                                        SectionKind::Changes => {
                                                            entry.unstaged == Some(FileChangeKind::Deleted)
                                                        }
                                                        _ => false,
                                                    };

                                                    let path_diff = path.clone();
                                                    let orig_diff = orig_path.clone();
                                                    let path_open = path.clone();
                                                    let path_act = path.clone();
                                                    let path_discard = path.clone();
                                                    let view_open = view_handle.clone();
                                                    let view_act = view_handle.clone();
                                                    let view_discard = view_handle.clone();

                                                    ListItem::new(ix)
                                                        .w_full()
                                                        .h(LIST_ROW_HEIGHT)
                                                        .selected(is_selected)
                                                        .pl(px(16.))
                                                        .pr_5()
                                                        .text_sm()
                                                        .on_click(move |_, _window, cx| {
                                                            view_click.update(cx, |this, cx| {
                                                                this.selected_ix = Some(ix);
                                                                cx.emit(GitPanelEvent::OpenDiff {
                                                                    path: path_diff.clone(),
                                                                    staged: section == SectionKind::Staged,
                                                                    orig_path: orig_diff.clone(),
                                                                });
                                                                cx.notify();
                                                            });
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .gap_1()
                                                                .overflow_hidden()
                                                                .child(
                                                                    h_flex()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .items_center()
                                                                        .gap_1p5()
                                                                        .overflow_hidden()
                                                                        .child(
                                                                            div()
                                                                                .flex_shrink_0()
                                                                                .text_sm()
                                                                                .text_color(badge_color)
                                                                                .child(name),
                                                                        )
                                                                        .when_some(subtitle, |row, sub| {
                                                                            row.child(
                                                                                div()
                                                                                    .flex_1()
                                                                                    .min_w_0()
                                                                                    .truncate()
                                                                                    .text_xs()
                                                                                    .text_color(muted)
                                                                                    .child(sub),
                                                                            )
                                                                        }),
                                                                )
                                                                .child(
                                                                    h_flex()
                                                                        .flex_shrink_0()
                                                                        .items_center()
                                                                        .gap_0p5()
                                                                        .when(!is_deleted, |row| {
                                                                            row.child(
                                                                                Button::new(("git-open-file", ix))
                                                                                    .icon(IconName::ExternalLink)
                                                                                    .small()
                                                                                    .ghost()
                                                                                    .tab_stop(false)
                                                                                    .tooltip("Open File")
                                                                                    .on_click(move |_, _window, cx| {
                                                                                        cx.stop_propagation();
                                                                                        view_open.update(cx, |this, cx| {
                                                                                            this.open_file_in_editor(&path_open, cx);
                                                                                        });
                                                                                    }),
                                                                            )
                                                                        })
                                                                        .when(
                                                                            matches!(
                                                                                section,
                                                                                SectionKind::Changes
                                                                                    | SectionKind::Untracked
                                                                            ),
                                                                            |row| {
                                                                                let is_untracked = section
                                                                                    == SectionKind::Untracked;
                                                                                row.child(
                                                                                    Button::new(("git-discard-file", ix))
                                                                                        .icon(IconName::Undo2)
                                                                                        .small()
                                                                                        .ghost()
                                                                                        .tab_stop(false)
                                                                                        .tooltip(if is_untracked {
                                                                                            "Delete Untracked File"
                                                                                        } else {
                                                                                            "Discard Changes"
                                                                                        })
                                                                                        .on_click(move |_, window, cx| {
                                                                                            cx.stop_propagation();
                                                                                            view_discard.update(cx, |this, cx| {
                                                                                                this.confirm_discard_file(
                                                                                                    path_discard.clone(),
                                                                                                    is_untracked,
                                                                                                    window,
                                                                                                    cx,
                                                                                                );
                                                                                            });
                                                                                        }),
                                                                                )
                                                                            },
                                                                        )
                                                                        .child(if section == SectionKind::Staged {
                                                                            Button::new(("git-unstage-file", ix))
                                                                                .icon(IconName::Minus)
                                                                                .small()
                                                                                .ghost()
                                                                                .tab_stop(false)
                                                                                .tooltip("Unstage File")
                                                                                .on_click(move |_, window, cx| {
                                                                                    cx.stop_propagation();
                                                                                    view_act.update(cx, |this, cx| {
                                                                                        this.unstage_file(
                                                                                            path_act.clone(),
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    });
                                                                                })
                                                                        } else {
                                                                            Button::new(("git-stage-file", ix))
                                                                                .icon(IconName::Plus)
                                                                                .small()
                                                                                .ghost()
                                                                                .tab_stop(false)
                                                                                .tooltip("Stage File")
                                                                                .on_click(move |_, window, cx| {
                                                                                    cx.stop_propagation();
                                                                                    view_act.update(cx, |this, cx| {
                                                                                        this.stage_file(
                                                                                            path_act.clone(),
                                                                                            window,
                                                                                            cx,
                                                                                        );
                                                                                    });
                                                                                })
                                                                        })
                                                                        .child(
                                                                            div()
                                                                                .w(px(14.))
                                                                                .text_right()
                                                                                .text_xs()
                                                                                .font_weight(FontWeight::BOLD)
                                                                                .font_family(mono_font.clone())
                                                                                .text_color(badge_color)
                                                                                .child(badge),
                                                                        ),
                                                                ),
                                                        )
                                                        .into_any_element()
                                                }
                                            }
                                        })
                                        .collect()
                                },
                            )
                            .size_full()
                            .track_scroll(&self.scroll_handle),
                        )
                        .child(Scrollbar::vertical(&self.scroll_handle))
                        .into_any_element()
                };

                let can_commit = self.can_commit(cx);
                let commit_btn_label = if self.committing {
                    "Committing…"
                } else if self.amend {
                    "Amend"
                } else {
                    "Commit"
                };
                let commit_hint = if self.conflicts_count > 0 {
                    Some(("Resolve conflicts before committing", danger))
                } else if !self.amend && self.staged_count == 0 {
                    Some(("Stage changes to commit", muted_fg))
                } else {
                    None
                };

                let view_amend = cx.entity().clone();
                let commit_box = v_flex()
                    .w(px(380.))
                    .flex_shrink_0()
                    .h_full()
                    .p_2()
                    .gap_1p5()
                    .border_l_1()
                    .border_color(border_color)
                    .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        let key = event.keystroke.key.as_str();
                        let mods = &event.keystroke.modifiers;
                        if key == "enter" && (mods.platform || mods.control) {
                            window.prevent_default();
                            cx.stop_propagation();
                            this.submit_commit(window, cx);
                        }
                    }))
                    .child(
                        Textarea::new(&commit_input)
                            .small()
                            .w_full()
                            .disabled(self.committing),
                    )
                    .when_some(commit_hint, |col, (hint, color)| {
                        col.child(div().text_xs().text_color(color).child(hint))
                    })
                    .child(div().flex_1())
                    .child(
                        h_flex()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                Checkbox::new("git-commit-amend")
                                    .small()
                                    .checked(self.amend)
                                    .label("Amend")
                                    .on_click(move |checked, window, cx| {
                                        let checked = *checked;
                                        view_amend.update(cx, |this, cx| {
                                            this.toggle_amend(checked, window, cx);
                                        });
                                    }),
                            )
                            .child(
                                Button::new("git-commit-submit")
                                    .primary()
                                    .small()
                                    .disabled(!can_commit)
                                    .icon(Icon::new(IconName::Check).small())
                                    .label(commit_btn_label)
                                    .tooltip("Commit staged changes (⌘↵)")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_commit(window, cx);
                                    })),
                            ),
                    );

                v_flex()
                    .size_full()
                    .children(sync_banner)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .h_full()
                                    .child(list_area),
                            )
                            .child(commit_box),
                    )
                    .into_any_element()
            }
        };

        v_flex()
            .id("git-changes-panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(sidebar_bg)
            .text_color(sidebar_fg)
            .child(content)
    }
}
