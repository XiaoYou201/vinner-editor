use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel, PanelControl, PanelEvent},
    h_flex,
    list::ListItem,
    notification::Notification,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_git::{BranchEntry, BranchKind};

use crate::git_state::{
    GitController, GitEvent, GitRepoState, SyncOp, format_git_error_verbatim,
    open_git_output_dialog,
};
use crate::panels::GitChangesPanel;
use crate::views::LogView;

/// Stable dock panel name used in `DockAreaState` persistence.
pub const GIT_TOOL_WINDOW_PANEL_NAME: &str = "GitToolWindow";

const HEADER_HEIGHT: Rems = rems(2.25);
const BRANCH_ROW_HEIGHT: Rems = rems(1.75);
const BRANCHES_WIDTH: Pixels = px(240.);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitToolTab {
    Changes,
    Log,
}

/// Events emitted by [`GitToolWindow`] toward `WorkspaceView`.
pub enum GitToolWindowEvent {
    OpenBranchPicker,
    HideRequested,
}

/// PyCharm-style horizontal Git tool window docked at the bottom of the workspace.
///
/// - **Changes**: changes list on the left, commit box on the right.
/// - **Log**: branches on the left, commit history in the middle, selected commit details on the
///   right. Selecting a branch filters the history; double-clicking checks it out.
pub struct GitToolWindow {
    git: Entity<GitController>,
    changes: Entity<GitChangesPanel>,
    branches: Entity<GitBranchesView>,
    log: Entity<LogView>,
    active_tab: GitToolTab,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for GitToolWindow {}
impl EventEmitter<GitToolWindowEvent> for GitToolWindow {}

impl GitToolWindow {
    pub fn new(
        git: Entity<GitController>,
        changes: Entity<GitChangesPanel>,
        log: Entity<LogView>,
        active_tab: GitToolTab,
        cx: &mut Context<Self>,
    ) -> Self {
        let branches = cx.new(|cx| GitBranchesView::new(git.clone(), cx));
        let log_for_branches = log.clone();
        let branches_sub = cx.subscribe(&branches, move |_this, _branches, event, cx| {
            match event {
                GitBranchesEvent::RevSelected(rev) => {
                    let rev = rev.clone();
                    log_for_branches.update(cx, |log, cx| log.set_rev(rev, cx));
                }
                GitBranchesEvent::NewBranchRequested => {
                    cx.emit(GitToolWindowEvent::OpenBranchPicker);
                }
            }
        });
        let git_sub = cx.subscribe(&git, |_this, _git, event: &GitEvent, cx| {
            if matches!(event, GitEvent::StatusUpdated | GitEvent::SyncStateChanged) {
                cx.notify();
            }
        });
        Self {
            git,
            changes,
            branches,
            log,
            active_tab,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![branches_sub, git_sub],
        }
    }

    pub fn active_tab(&self) -> GitToolTab {
        self.active_tab
    }

    pub fn show_tab(&mut self, tab: GitToolTab, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab = tab;
        match tab {
            GitToolTab::Changes => {
                self.changes
                    .update(cx, |panel, cx| panel.focus_panel(window, cx));
            }
            GitToolTab::Log => {
                self.branches.update(cx, |b, cx| b.reload(cx));
                let log_focus = self.log.read(cx).focus_handle(cx);
                window.focus(&log_focus, cx);
            }
        }
        cx.notify();
    }

    fn change_count(&self, cx: &App) -> usize {
        self.git
            .read(cx)
            .status()
            .map(|s| s.entries.len())
            .unwrap_or(0)
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let has_repo = matches!(self.git.read(cx).repo_state(), GitRepoState::Ready { .. });
        let sync_disabled = !has_repo || self.git.read(cx).is_syncing();
        let change_count = self.change_count(cx);
        let changes_label = if change_count > 0 {
            format!("Changes ({change_count})")
        } else {
            "Changes".to_string()
        };

        let git_fetch = self.git.clone();
        let git_pull = self.git.clone();
        let git_push = self.git.clone();
        let git_refresh = self.git.clone();
        let log_refresh = self.log.clone();
        let branches_refresh = self.branches.clone();

        h_flex()
            .h(HEADER_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .px_2()
            .items_center()
            .justify_between()
            .gap_2()
            .bg(theme.tab_bar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(Icon::new(assets::IconName::GitBranch).small().text_color(muted))
                    .child(
                        div()
                            .pr_1()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Git:"),
                    )
                    .child(
                        Button::new("git-tw-tab-changes")
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .selected(self.active_tab == GitToolTab::Changes)
                            .label(changes_label)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_tab(GitToolTab::Changes, window, cx);
                            })),
                    )
                    .child(
                        Button::new("git-tw-tab-log")
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .selected(self.active_tab == GitToolTab::Log)
                            .label("Log")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_tab(GitToolTab::Log, window, cx);
                            })),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .child(
                        Button::new("git-tw-fetch")
                            .icon(Icon::new(assets::IconName::CloudDownload).small())
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .disabled(sync_disabled)
                            .tooltip("Fetch")
                            .on_click(move |_, window, cx| {
                                git_fetch.update(cx, |g, cx| {
                                    g.start_sync(SyncOp::Fetch, None, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("git-tw-pull")
                            .icon(IconName::ArrowDown)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .disabled(sync_disabled)
                            .tooltip("Pull")
                            .on_click(move |_, window, cx| {
                                git_pull.update(cx, |g, cx| {
                                    g.start_sync(SyncOp::Pull, None, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("git-tw-push")
                            .icon(IconName::ArrowUp)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .disabled(sync_disabled)
                            .tooltip("Push")
                            .on_click(move |_, window, cx| {
                                git_push.update(cx, |g, cx| {
                                    g.start_sync(SyncOp::Push, None, window, cx);
                                });
                            }),
                    )
                    .child(
                        Button::new("git-tw-refresh")
                            .icon(IconName::RefreshCw)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .disabled(!has_repo)
                            .tooltip("Refresh")
                            .on_click(move |_, _window, cx| {
                                git_refresh.update(cx, |g, cx| g.refresh_now(cx));
                                log_refresh.update(cx, |log, cx| log.reload(cx));
                                branches_refresh.update(cx, |b, cx| b.reload(cx));
                            }),
                    )
                    .child(
                        Button::new("git-tw-hide")
                            .icon(IconName::Minus)
                            .small()
                            .ghost()
                            .tab_stop(false)
                            .tooltip("Hide (⌘9)")
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(GitToolWindowEvent::HideRequested);
                            })),
                    ),
            )
    }
}

impl Focusable for GitToolWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for GitToolWindow {
    fn panel_name(&self) -> &'static str {
        GIT_TOOL_WINDOW_PANEL_NAME
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for GitToolWindow {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Git".into())
    }

    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "Git"
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }

    fn zoom_control(&self, _cx: &App) -> Option<PanelControl> {
        None
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }
}

impl Render for GitToolWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let content: AnyElement = match self.active_tab {
            GitToolTab::Changes => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(self.changes.clone())
                .into_any_element(),
            GitToolTab::Log => h_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    div()
                        .w(BRANCHES_WIDTH)
                        .flex_shrink_0()
                        .h_full()
                        .border_r_1()
                        .border_color(border)
                        .child(self.branches.clone()),
                )
                .child(div().flex_1().min_w_0().h_full().child(self.log.clone()))
                .into_any_element(),
        };

        v_flex()
            .id("git-tool-window")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().background)
            .child(self.render_header(cx))
            .child(content)
    }
}

/// Events emitted by [`GitBranchesView`].
pub enum GitBranchesEvent {
    /// Branch whose history the log should list; `None` means `HEAD`.
    RevSelected(Option<String>),
    NewBranchRequested,
}

#[derive(Clone, Copy)]
enum BranchRow {
    Head,
    Section(BranchKind),
    Branch(usize),
}

/// Branches tree of the Git tool window's Log tab: `HEAD`, local branches, remote branches.
pub struct GitBranchesView {
    git: Entity<GitController>,
    branches: Vec<BranchEntry>,
    rows: Vec<BranchRow>,
    /// Selected branch name; `None` selects `HEAD`.
    selected: Option<String>,
    collapsed_local: bool,
    collapsed_remote: bool,
    load_seq: u64,
    switching: bool,
    scroll_handle: UniformListScrollHandle,
    _git_sub: Subscription,
}

impl EventEmitter<GitBranchesEvent> for GitBranchesView {}

impl GitBranchesView {
    fn new(git: Entity<GitController>, cx: &mut Context<Self>) -> Self {
        let git_sub = cx.subscribe(&git, |this, _git, event: &GitEvent, cx| {
            if matches!(event, GitEvent::IndexOrHeadChanged | GitEvent::SyncStateChanged) {
                this.reload(cx);
            }
        });
        let mut view = Self {
            git,
            branches: Vec::new(),
            rows: Vec::new(),
            selected: None,
            collapsed_local: false,
            collapsed_remote: false,
            load_seq: 0,
            switching: false,
            scroll_handle: UniformListScrollHandle::new(),
            _git_sub: git_sub,
        };
        view.reload(cx);
        view
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            self.branches.clear();
            self.rebuild_rows();
            cx.notify();
            return;
        };
        self.load_seq = self.load_seq.wrapping_add(1);
        let seq = self.load_seq;
        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { repo.list_branches() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.load_seq != seq {
                    return;
                }
                match res {
                    Ok(mut branches) => {
                        branches.retain(|b| !(b.kind == BranchKind::Remote && b.name.ends_with("/HEAD")));
                        branches.sort_by(|a, b| {
                            (a.kind == BranchKind::Remote)
                                .cmp(&(b.kind == BranchKind::Remote))
                                .then_with(|| b.is_current.cmp(&a.is_current))
                                .then_with(|| a.name.cmp(&b.name))
                        });
                        this.branches = branches;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "failed to list git branches");
                        this.branches.clear();
                    }
                }
                if this
                    .selected
                    .as_ref()
                    .is_some_and(|name| !this.branches.iter().any(|b| &b.name == name))
                {
                    this.selected = None;
                    cx.emit(GitBranchesEvent::RevSelected(None));
                }
                this.rebuild_rows();
                cx.notify();
            });
        })
        .detach();
    }

    fn rebuild_rows(&mut self) {
        let mut rows = vec![BranchRow::Head];
        for (kind, collapsed) in [
            (BranchKind::Local, self.collapsed_local),
            (BranchKind::Remote, self.collapsed_remote),
        ] {
            let mut members = self
                .branches
                .iter()
                .enumerate()
                .filter(|(_, b)| b.kind == kind)
                .map(|(ix, _)| BranchRow::Branch(ix))
                .peekable();
            if members.peek().is_none() {
                continue;
            }
            rows.push(BranchRow::Section(kind));
            if !collapsed {
                rows.extend(members);
            }
        }
        self.rows = rows;
    }

    fn select(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        if self.selected != name {
            self.selected = name.clone();
            cx.emit(GitBranchesEvent::RevSelected(name));
            cx.notify();
        }
    }

    fn toggle_section(&mut self, kind: BranchKind, cx: &mut Context<Self>) {
        match kind {
            BranchKind::Local => self.collapsed_local = !self.collapsed_local,
            BranchKind::Remote => self.collapsed_remote = !self.collapsed_remote,
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn checkout(&mut self, branch_ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.branches.get(branch_ix).cloned() else {
            return;
        };
        if entry.is_current || self.switching {
            return;
        }
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };
        let existing_locals: Vec<String> = self
            .branches
            .iter()
            .filter(|b| b.kind == BranchKind::Local)
            .map(|b| b.name.clone())
            .collect();
        self.switching = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let (target, res) = cx
                .background_spawn(async move {
                    match entry.kind {
                        BranchKind::Local => {
                            let res = repo.switch_branch(&entry.name);
                            (entry.name, res)
                        }
                        BranchKind::Remote => {
                            let local_name = entry
                                .name
                                .split_once('/')
                                .map(|(_, rest)| rest.to_string())
                                .unwrap_or_else(|| entry.name.clone());
                            let res = if existing_locals.contains(&local_name) {
                                repo.switch_branch(&local_name)
                            } else {
                                repo.create_and_switch_branch(&local_name, Some(&entry.name))
                            };
                            (local_name, res)
                        }
                    }
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.switching = false;
                match res {
                    Ok(()) => {
                        this.git.update(cx, |g, cx| g.notify_repo_mutated(cx));
                        window.push_notification(
                            Notification::success(format!("Checked out \"{target}\"")),
                            cx,
                        );
                        this.reload(cx);
                    }
                    Err(err) => {
                        open_git_output_dialog(
                            &format!("Failed to Check Out \"{target}\""),
                            &format_git_error_verbatim(&err),
                            true,
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for GitBranchesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let has_repo = self.git.read(cx).repo().is_some();
        let view = cx.entity().clone();
        let row_count = self.rows.len();

        let header = h_flex()
            .h(HEADER_HEIGHT)
            .w_full()
            .flex_shrink_0()
            .pl_3()
            .pr_1()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(muted)
                    .child("BRANCHES"),
            )
            .child(
                Button::new("git-branches-new")
                    .icon(IconName::Plus)
                    .small()
                    .ghost()
                    .tab_stop(false)
                    .disabled(!has_repo)
                    .tooltip("New Branch…")
                    .on_click(cx.listener(|_this, _, _window, cx| {
                        cx.emit(GitBranchesEvent::NewBranchRequested);
                    })),
            );

        let list = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                uniform_list("git-branches-list", row_count, move |range, _window, cx| {
                    let state = view.read(cx);
                    let theme = cx.theme();
                    let muted = theme.muted_foreground;
                    let primary = theme.primary;
                    range
                        .map(|ix| match state.rows[ix] {
                            BranchRow::Head => {
                                let view_click = view.clone();
                                ListItem::new(ix)
                                    .w_full()
                                    .h(BRANCH_ROW_HEIGHT)
                                    .pl_3()
                                    .selected(state.selected.is_none())
                                    .on_click(move |_, _window, cx| {
                                        view_click.update(cx, |this, cx| this.select(None, cx));
                                    })
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .text_sm()
                                            .child(
                                                Icon::new(assets::IconName::GitCommitHorizontal)
                                                    .small()
                                                    .text_color(muted),
                                            )
                                            .child("HEAD (Current Branch)"),
                                    )
                                    .into_any_element()
                            }
                            BranchRow::Section(kind) => {
                                let collapsed = match kind {
                                    BranchKind::Local => state.collapsed_local,
                                    BranchKind::Remote => state.collapsed_remote,
                                };
                                let count = state.branches.iter().filter(|b| b.kind == kind).count();
                                let view_click = view.clone();
                                h_flex()
                                    .id(("git-branches-section", ix))
                                    .w_full()
                                    .h(BRANCH_ROW_HEIGHT)
                                    .pl_2()
                                    .items_center()
                                    .gap_1()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.list_hover))
                                    .text_xs()
                                    .text_color(muted)
                                    .on_click(move |_, _window, cx| {
                                        view_click.update(cx, |this, cx| this.toggle_section(kind, cx));
                                    })
                                    .child(
                                        Icon::new(if collapsed {
                                            IconName::ChevronRight
                                        } else {
                                            IconName::ChevronDown
                                        })
                                        .small(),
                                    )
                                    .child(
                                        div().font_weight(FontWeight::SEMIBOLD).child(match kind {
                                            BranchKind::Local => "Local",
                                            BranchKind::Remote => "Remote",
                                        }),
                                    )
                                    .child(div().opacity(0.7).child(format!("({count})")))
                                    .into_any_element()
                            }
                            BranchRow::Branch(branch_ix) => {
                                let branch = &state.branches[branch_ix];
                                let is_selected = state.selected.as_deref() == Some(branch.name.as_str());
                                let is_current = branch.is_current;
                                let name = branch.name.clone();
                                let view_click = view.clone();
                                let view_checkout = view.clone();
                                ListItem::new(ix)
                                    .w_full()
                                    .h(BRANCH_ROW_HEIGHT)
                                    .pl(px(26.))
                                    .pr_2()
                                    .selected(is_selected)
                                    .on_click(move |event, window, cx| {
                                        let double = event.click_count() >= 2;
                                        view_click.update(cx, |this, cx| {
                                            this.select(Some(name.clone()), cx);
                                            if double {
                                                this.checkout(branch_ix, window, cx);
                                            }
                                        });
                                    })
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_center()
                                            .justify_between()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .text_sm()
                                                    .child(
                                                        Icon::new(assets::IconName::GitBranch)
                                                            .small()
                                                            .text_color(if is_current { primary } else { muted }),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .when(is_current, |d| {
                                                                d.text_color(primary)
                                                                    .font_weight(FontWeight::SEMIBOLD)
                                                            })
                                                            .child(branch.name.clone()),
                                                    ),
                                            )
                                            .when(is_selected && !is_current, |row| {
                                                row.child(
                                                    Button::new(("git-branch-checkout", ix))
                                                        .small()
                                                        .ghost()
                                                        .tab_stop(false)
                                                        .disabled(state.switching)
                                                        .label("Checkout")
                                                        .tooltip("Check out this branch (or double-click)")
                                                        .on_click(move |_, window, cx| {
                                                            cx.stop_propagation();
                                                            view_checkout.update(cx, |this, cx| {
                                                                this.checkout(branch_ix, window, cx);
                                                            });
                                                        }),
                                                )
                                            }),
                                    )
                                    .into_any_element()
                            }
                        })
                        .collect()
                })
                .size_full()
                .track_scroll(&self.scroll_handle),
            )
            .child(Scrollbar::vertical(&self.scroll_handle));

        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .child(header)
            .child(list)
    }
}
