use std::collections::HashMap;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    list::ListItem,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_git::{
    BranchKind, CommitDetail, CommitFileChange, CommitSummary, DEFAULT_LOG_PAGE_SIZE, LogOptions,
};

use crate::git_state::{
    GitController, GitEvent, change_kind_color, change_kind_letter, format_git_error_verbatim,
    format_relative_time, split_repo_path,
};

const COMMIT_ROW_HEIGHT: Rems = rems(3.25);
const COMPACT_COMMIT_ROW_HEIGHT: Rems = rems(1.75);
const FILE_ROW_HEIGHT: Rems = rems(1.75);
const LOAD_MORE_LOOKAHEAD: usize = 20;

/// Scope of [`LogView`]: either the whole repository or a single file's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogScope {
    Repository,
    File(String),
}

impl LogScope {
    pub fn tab_id(&self) -> SharedString {
        match self {
            LogScope::Repository => "git:log".into(),
            LogScope::File(path) => format!("git:file-history:{path}").into(),
        }
    }

    pub fn tab_title(&self) -> SharedString {
        match self {
            LogScope::Repository => "Git Log".into(),
            LogScope::File(path) => {
                let (name, _) = split_repo_path(path);
                format!("History: {name}").into()
            }
        }
    }
}

/// Events emitted by [`LogView`] toward `WorkspaceView`.
pub enum LogViewEvent {
    OpenCommitFileDiff {
        detail: CommitDetail,
        file: CommitFileChange,
    },
}

#[derive(Clone)]
struct RefBadge {
    name: String,
    kind: BranchKind,
    is_current: bool,
}

enum DetailState {
    NoneSelected,
    Loading,
    Loaded(CommitDetail),
    Error(String),
}

/// Custom center tab rendering paged Git commit history (200 commits/page, lazy load-more
/// on scroll end) alongside a detail pane listing the selected commit's changed files.
pub struct LogView {
    git: Entity<GitController>,
    scope: LogScope,
    /// Branch/ref whose history is listed for [`LogScope::Repository`]; `None` means `HEAD`.
    rev: Option<String>,
    /// Single-line commit rows without the toolbar, for the bottom Git tool window.
    compact: bool,

    commits: Vec<CommitSummary>,
    refs_by_oid: HashMap<String, Vec<RefBadge>>,
    has_more: bool,
    loading_initial: bool,
    loading_more: bool,
    error: Option<String>,
    list_seq: u64,

    selected_ix: Option<usize>,
    pending_focus_oid: Option<String>,
    detail_state: DetailState,
    detail_seq: u64,

    commits_scroll: UniformListScrollHandle,
    files_scroll: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LogViewEvent> for LogView {}

impl LogView {
    pub fn new(
        git: Entity<GitController>,
        scope: LogScope,
        initial_commit_oid: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_sub = cx.subscribe(&git, |this, _git, event: &GitEvent, cx| {
            if matches!(event, GitEvent::IndexOrHeadChanged) {
                this.reload(cx);
            }
        });

        let mut view = Self {
            git,
            scope,
            rev: None,
            compact: false,
            commits: Vec::new(),
            refs_by_oid: HashMap::new(),
            has_more: false,
            loading_initial: true,
            loading_more: false,
            error: None,
            list_seq: 0,
            selected_ix: None,
            pending_focus_oid: initial_commit_oid,
            detail_state: DetailState::NoneSelected,
            detail_seq: 0,
            commits_scroll: UniformListScrollHandle::new(),
            files_scroll: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![git_sub],
        };
        view.reload(cx);
        view
    }

    /// Repository log with compact single-line rows, embedded in the bottom Git tool window.
    pub fn new_embedded(git: Entity<GitController>, cx: &mut Context<Self>) -> Self {
        let mut view = Self::new(git, LogScope::Repository, None, cx);
        view.compact = true;
        view
    }

    /// Lists the history of `rev` (a branch name) instead of `HEAD`.
    pub fn set_rev(&mut self, rev: Option<String>, cx: &mut Context<Self>) {
        if self.rev == rev {
            return;
        }
        self.rev = rev;
        self.selected_ix = None;
        self.detail_state = DetailState::NoneSelected;
        self.commits_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.reload(cx);
    }

    /// Focuses and loads detail for a specific commit OID (used when clicking a commit in BlameView).
    pub fn focus_commit_oid(&mut self, oid: String, cx: &mut Context<Self>) {
        if self.loading_initial {
            self.pending_focus_oid = Some(oid);
            return;
        }
        if let Some(ix) = self
            .commits
            .iter()
            .position(|c| c.oid == oid || c.oid.starts_with(&oid))
        {
            self.select_commit(ix, cx);
            self.commits_scroll.scroll_to_item(ix, ScrollStrategy::Center);
        } else {
            self.selected_ix = None;
            self.load_commit_detail_by_oid(oid, cx);
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            self.loading_initial = false;
            self.loading_more = false;
            self.commits.clear();
            self.refs_by_oid.clear();
            self.has_more = false;
            self.selected_ix = None;
            self.detail_state = DetailState::NoneSelected;
            self.error = Some("Current folder is not a Git repository".to_string());
            cx.notify();
            return;
        };

        self.list_seq = self.list_seq.wrapping_add(1);
        let seq = self.list_seq;
        self.loading_initial = true;
        self.loading_more = false;
        self.error = None;
        let scope = self.scope.clone();
        let rev = self.rev.clone();
        let prev_selected_oid = self
            .selected_ix
            .and_then(|ix| self.commits.get(ix))
            .map(|c| c.oid.clone());

        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move {
                    let page = match &scope {
                        LogScope::Repository => repo.log(&LogOptions {
                            rev,
                            ..LogOptions::paged(0, DEFAULT_LOG_PAGE_SIZE)
                        })?,
                        LogScope::File(path) => {
                            repo.file_history(path, 0, DEFAULT_LOG_PAGE_SIZE)?
                        }
                    };
                    let branches = repo.list_branches().unwrap_or_default();
                    let mut refs_map: HashMap<String, Vec<RefBadge>> = HashMap::new();
                    for b in branches {
                        refs_map.entry(b.oid).or_default().push(RefBadge {
                            name: b.name,
                            kind: b.kind,
                            is_current: b.is_current,
                        });
                    }
                    // Sort local/current refs ahead of remote refs for clean display.
                    for badges in refs_map.values_mut() {
                        badges.sort_by(|a, b| {
                            b.is_current
                                .cmp(&a.is_current)
                                .then_with(|| {
                                    (a.kind == BranchKind::Remote)
                                        .cmp(&(b.kind == BranchKind::Remote))
                                })
                                .then_with(|| a.name.cmp(&b.name))
                        });
                    }
                    Ok::<_, vinner_git::GitError>((page, refs_map))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.list_seq != seq {
                    return;
                }
                this.loading_initial = false;
                match res {
                    Ok((page, refs_map)) => {
                        this.commits = page.commits;
                        this.has_more = page.has_more;
                        this.refs_by_oid = refs_map;
                        this.error = None;

                        if let Some(target_oid) = this.pending_focus_oid.take() {
                            if let Some(ix) = this
                                .commits
                                .iter()
                                .position(|c| c.oid == target_oid || c.oid.starts_with(&target_oid))
                            {
                                this.select_commit(ix, cx);
                                this.commits_scroll
                                    .scroll_to_item(ix, ScrollStrategy::Center);
                            } else {
                                this.selected_ix = None;
                                this.load_commit_detail_by_oid(target_oid, cx);
                            }
                        } else if this.commits.is_empty() {
                            this.selected_ix = None;
                            this.detail_state = DetailState::NoneSelected;
                        } else {
                            let target_ix = prev_selected_oid
                                .as_deref()
                                .and_then(|oid| this.commits.iter().position(|c| c.oid == oid))
                                .unwrap_or(0);
                            this.select_commit(target_ix, cx);
                        }
                    }
                    Err(err) => {
                        this.commits.clear();
                        this.has_more = false;
                        this.selected_ix = None;
                        this.detail_state = DetailState::NoneSelected;
                        this.error = Some(format_git_error_verbatim(&err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_next_page(&mut self, cx: &mut Context<Self>) {
        if self.loading_more || self.loading_initial || !self.has_more {
            return;
        }
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };

        self.loading_more = true;
        let skip = self.commits.len();
        let seq = self.list_seq;
        let scope = self.scope.clone();
        let rev = self.rev.clone();
        cx.notify();

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move {
                    match &scope {
                        LogScope::Repository => repo.log(&LogOptions {
                            rev,
                            ..LogOptions::paged(skip, DEFAULT_LOG_PAGE_SIZE)
                        }),
                        LogScope::File(path) => {
                            repo.file_history(path, skip, DEFAULT_LOG_PAGE_SIZE)
                        }
                    }
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.list_seq != seq {
                    return;
                }
                this.loading_more = false;
                match res {
                    Ok(page) => {
                        this.commits.extend(page.commits);
                        this.has_more = page.has_more;
                    }
                    Err(err) => {
                        this.has_more = false;
                        tracing::warn!(error = %err, "failed to load next git log page");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_commit(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(commit) = self.commits.get(ix) else {
            return;
        };
        let oid = commit.oid.clone();
        self.selected_ix = Some(ix);
        self.load_commit_detail_by_oid(oid, cx);
    }

    fn load_commit_detail_by_oid(&mut self, oid: String, cx: &mut Context<Self>) {
        self.detail_seq = self.detail_seq.wrapping_add(1);
        let seq = self.detail_seq;
        self.detail_state = DetailState::Loading;
        cx.notify();

        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { repo.commit_detail(&oid) })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.detail_seq != seq {
                    return;
                }
                match res {
                    Ok(detail) => this.detail_state = DetailState::Loaded(detail),
                    Err(err) => {
                        this.detail_state = DetailState::Error(format_git_error_verbatim(&err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_prev(&mut self, cx: &mut Context<Self>) {
        if self.commits.is_empty() {
            return;
        }
        let next = self.selected_ix.map(|i| i.saturating_sub(1)).unwrap_or(0);
        self.select_commit(next, cx);
        self.commits_scroll
            .scroll_to_item(next, ScrollStrategy::Nearest);
    }

    fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.commits.is_empty() {
            return;
        }
        let max_ix = self.commits.len().saturating_sub(1);
        let next = self
            .selected_ix
            .map(|i| (i + 1).min(max_ix))
            .unwrap_or(0);
        self.select_commit(next, cx);
        self.commits_scroll
            .scroll_to_item(next, ScrollStrategy::Nearest);
        if self.has_more && !self.loading_more && next + LOAD_MORE_LOOKAHEAD >= self.commits.len() {
            self.load_next_page(cx);
        }
    }
}

impl Focusable for LogView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LogView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let muted_bg = theme.muted;
        let primary = theme.primary;
        let mono_font = theme.mono_font_family.clone();

        let header_title: SharedString = match &self.scope {
            LogScope::Repository => "Commit History".into(),
            LogScope::File(path) => format!("File History — {path}").into(),
        };
        let count_label = if self.loading_initial {
            "Loading…".to_string()
        } else if self.has_more {
            format!("{}+ commits", self.commits.len())
        } else {
            format!("{} commits", self.commits.len())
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
                    .items_center()
                    .gap_2()
                    .child(Icon::new(assets::IconName::GitCommitHorizontal).small())
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(header_title),
                    )
                    .child(div().text_xs().text_color(muted_fg).child(count_label)),
            )
            .child(
                Button::new("log-view-refresh")
                    .small()
                    .ghost()
                    .icon(IconName::RefreshCw)
                    .label("Refresh")
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.reload(cx);
                    })),
            );

        let left_pane: AnyElement = if self.loading_initial && self.commits.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::Loader).large().text_color(muted_fg))
                .child(div().text_xs().text_color(muted_fg).child("Loading commit history…"))
                .into_any_element()
        } else if let Some(err) = &self.error {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(Icon::new(IconName::CircleX).large().text_color(theme.danger))
                .child(div().text_xs().text_color(muted_fg).child(err.clone()))
                .into_any_element()
        } else if self.commits.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(
                    Icon::new(assets::IconName::GitCommitHorizontal)
                        .large()
                        .text_color(muted_fg),
                )
                .child(div().text_xs().text_color(muted_fg).child("No commits yet"))
                .into_any_element()
        } else {
            let total_rows = self.commits.len() + usize::from(self.has_more);
            let selected_ix = self.selected_ix;
            let view_handle = cx.entity().clone();
            let compact = self.compact;

            div()
                .relative()
                .size_full()
                .child(
                    uniform_list(
                        "git-log-commit-list",
                        total_rows,
                        move |range, _window, cx| {
                            let should_load_more = {
                                let state = view_handle.read(cx);
                                state.has_more
                                    && !state.loading_more
                                    && range.end + LOAD_MORE_LOOKAHEAD >= state.commits.len()
                            };
                            if should_load_more {
                                let view_more = view_handle.clone();
                                cx.defer(move |cx| {
                                    view_more.update(cx, |this, cx| this.load_next_page(cx));
                                });
                            }

                            let state = view_handle.read(cx);

                            let theme = cx.theme();
                            let muted = theme.muted_foreground;
                            let border_c = theme.border;
                            let prim = theme.primary;
                            let prim_fg = theme.primary_foreground;
                            let mono = theme.mono_font_family.clone();

                            range
                                .map(|ix| {
                                    if ix >= state.commits.len() {
                                        let view_more = view_handle.clone();
                                        let loading = state.loading_more;
                                        return h_flex()
                                            .id(("git-log-load-more", ix))
                                            .w_full()
                                            .h(if compact {
                                                COMPACT_COMMIT_ROW_HEIGHT
                                            } else {
                                                COMMIT_ROW_HEIGHT
                                            })
                                            .items_center()
                                            .justify_center()
                                            .text_xs()
                                            .text_color(muted)
                                            .cursor_pointer()
                                            .on_click(move |_, _window, cx| {
                                                view_more.update(cx, |this, cx| {
                                                    this.load_next_page(cx);
                                                });
                                            })
                                            .child(if loading {
                                                "Loading more commits…"
                                            } else {
                                                "Load more commits…"
                                            })
                                            .into_any_element();
                                    }

                                    let commit = &state.commits[ix];
                                    let is_selected = selected_ix == Some(ix);
                                    let refs = state.refs_by_oid.get(&commit.oid);
                                    let rel_time = format_relative_time(commit.timestamp);
                                    let view_click = view_handle.clone();

                                    if compact {
                                        return ListItem::new(ix)
                                            .w_full()
                                            .h(COMPACT_COMMIT_ROW_HEIGHT)
                                            .selected(is_selected)
                                            .pl_3()
                                            .pr_5()
                                            .on_click(move |_, _window, cx| {
                                                view_click.update(cx, |this, cx| {
                                                    this.select_commit(ix, cx);
                                                });
                                            })
                                            .child(
                                                h_flex()
                                                    .w_full()
                                                    .items_center()
                                                    .gap_2()
                                                    .overflow_hidden()
                                                    .child(
                                                        h_flex()
                                                            .flex_1()
                                                            .min_w(px(140.))
                                                            .items_center()
                                                            .gap_1()
                                                            .overflow_hidden()
                                                            .when_some(refs, |row, badges| {
                                                                let has_local = badges.iter().any(|b| b.kind != BranchKind::Remote);
                                                                row.children(
                                                                    badges
                                                                        .iter()
                                                                        .filter(|b| !has_local || b.kind != BranchKind::Remote)
                                                                        .take(2)
                                                                        .map(|b| ref_badge(b, prim, prim_fg, muted, theme.muted)),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w(px(80.))
                                                                    .truncate()
                                                                    .text_sm()
                                                                    .child(commit.subject.clone()),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(96.))
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(commit.author_name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(72.))
                                                            .flex_shrink_0()
                                                            .text_right()
                                                            .text_xs()
                                                            .text_color(muted)
                                                            .child(rel_time),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(60.))
                                                            .flex_shrink_0()
                                                            .font_family(mono.clone())
                                                            .text_xs()
                                                            .text_color(prim)
                                                            .child(commit.short_oid.clone()),
                                                    ),
                                            )
                                            .into_any_element();
                                    }

                                    ListItem::new(ix)
                                        .w_full()
                                        .h(COMMIT_ROW_HEIGHT)
                                        .selected(is_selected)
                                        .pl_3()
                                        .pr_5()
                                        .py_1()
                                        .border_b_1()
                                        .border_color(border_c.alpha(0.45))
                                        .on_click(move |_, _window, cx| {
                                            view_click.update(cx, |this, cx| {
                                                this.select_commit(ix, cx);
                                            });
                                        })
                                        .child(
                                            v_flex()
                                                .w_full()
                                                .justify_center()
                                                .gap_0p5()
                                                .overflow_hidden()
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            h_flex()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .items_center()
                                                                .gap_1p5()
                                                                .overflow_hidden()
                                                                .when_some(refs, |row, badges| {
                                                                    row.children(badges.iter().take(3).map(|b| {
                                                                        ref_badge(b, prim, prim_fg, muted, theme.muted)
                                                                    }))
                                                                })
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .truncate()
                                                                        .text_sm()
                                                                        .font_weight(FontWeight::MEDIUM)
                                                                        .child(commit.subject.clone()),
                                                                ),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .font_family(mono.clone())
                                                                .text_xs()
                                                                .text_color(prim)
                                                                .child(commit.short_oid.clone()),
                                                        ),
                                                )
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .child(
                                                            h_flex()
                                                                .items_center()
                                                                .gap_1()
                                                                .truncate()
                                                                .child(
                                                                    Icon::new(IconName::User)
                                                                        .small(),
                                                                )
                                                                .child(commit.author_name.clone())
                                                                .when(commit.is_merge(), |r| {
                                                                    r.child(
                                                                        div()
                                                                            .px_1()
                                                                            .rounded(px(3.))
                                                                            .bg(theme.muted)
                                                                            .child("merge"),
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .child(rel_time),
                                                        ),
                                                ),
                                        )
                                        .into_any_element()
                                })
                                .collect()
                        },
                    )
                    .size_full()
                    .track_scroll(&self.commits_scroll),
                )
                .child(Scrollbar::vertical(&self.commits_scroll))
                .into_any_element()
        };

        let right_pane: AnyElement = match &self.detail_state {
            DetailState::NoneSelected => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .child("Select a commit to inspect changed files"),
                )
                .into_any_element(),
            DetailState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::Loader).large().text_color(muted_fg))
                .child(div().text_xs().text_color(muted_fg).child("Loading commit…"))
                .into_any_element(),
            DetailState::Error(msg) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .px_4()
                .child(div().text_xs().text_color(theme.danger).child(msg.clone()))
                .into_any_element(),
            DetailState::Loaded(detail) => {
                let summary = &detail.summary;
                let oid_for_copy = summary.oid.clone();
                let rel_date = format_relative_time(summary.timestamp);
                let file_count = detail.files.len();
                let view_handle = cx.entity().clone();

                v_flex()
                    .size_full()
                    .child(
                        v_flex()
                            .w_full()
                            .p_3()
                            .gap_1p5()
                            .border_b_1()
                            .border_color(border)
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(summary.subject.clone()),
                            )
                            .when(!summary.body.is_empty(), |col| {
                                col.child(
                                    div()
                                        .p_2()
                                        .rounded(theme.radius)
                                        .bg(muted_bg)
                                        .text_xs()
                                        .font_family(mono_font.clone())
                                        .child(summary.body.clone()),
                                )
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .font_family(mono_font.clone())
                                                    .text_color(primary)
                                                    .child(summary.short_oid.clone()),
                                            )
                                            .child(
                                                Button::new("log-copy-oid")
                                                    .icon(IconName::Copy)
                                                    .small()
                                                    .ghost()
                                                    .tooltip("Copy full commit hash")
                                                    .on_click(move |_, _window, cx| {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(
                                                                oid_for_copy.clone(),
                                                            ),
                                                        );
                                                    }),
                                            ),
                                    )
                                    .child(rel_date),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .truncate()
                                    .child(format!(
                                        "{} <{}>",
                                        summary.author_name, summary.author_email
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .h(px(28.))
                            .px_3()
                            .items_center()
                            .justify_between()
                            .border_b_1()
                            .border_color(border)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(muted_fg)
                            .child(format!("CHANGED FILES ({file_count})")),
                    )
                    .child(if file_count == 0 {
                        v_flex()
                            .flex_1()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("No changed files in this commit"),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .w_full()
                            .child(
                                uniform_list(
                                    "git-log-commit-files",
                                    file_count,
                                    move |range, _window, cx| {
                                        let state = view_handle.read(cx);
                                        let DetailState::Loaded(detail) = &state.detail_state
                                        else {
                                            return Vec::new();
                                        };
                                        let muted = cx.theme().muted_foreground;
                                        let mono = cx.theme().mono_font_family.clone();

                                        range
                                            .map(|ix| {
                                                let file = &detail.files[ix];
                                                let (name, parent) = split_repo_path(&file.path);
                                                let subtitle = if let Some(orig) = &file.orig_path {
                                                    Some(format!("← {orig}"))
                                                } else {
                                                    parent.map(ToString::to_string)
                                                };
                                                let badge = change_kind_letter(file.status);
                                                let color = change_kind_color(file.status, cx);
                                                let detail_clone = detail.clone();
                                                let file_clone = file.clone();
                                                let view_click = view_handle.clone();

                                                ListItem::new(ix)
                                                    .w_full()
                                                    .h(FILE_ROW_HEIGHT)
                                                    .pl_3()
                                                    .pr_5()
                                                    .on_click(move |_, _window, cx| {
                                                        view_click.update(cx, |_this, cx| {
                                                            cx.emit(
                                                                LogViewEvent::OpenCommitFileDiff {
                                                                    detail: detail_clone.clone(),
                                                                    file: file_clone.clone(),
                                                                },
                                                            );
                                                        });
                                                    })
                                                    .child(
                                                        h_flex()
                                                            .w_full()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .overflow_hidden()
                                                            .child(
                                                                div()
                                                                    .w(px(14.))
                                                                    .flex_shrink_0()
                                                                    .font_family(mono.clone())
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_xs()
                                                                    .text_color(color)
                                                                    .child(badge),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_shrink_0()
                                                                    .text_xs()
                                                                    .child(name.to_string()),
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
                                                    .into_any_element()
                                            })
                                            .collect()
                                    },
                                )
                                .size_full()
                                .track_scroll(&self.files_scroll),
                            )
                            .child(Scrollbar::vertical(&self.files_scroll))
                            .into_any_element()
                    })
                    .into_any_element()
            }
        };

        v_flex()
            .id("vinner-git-log-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                match event.keystroke.key.as_str() {
                    "up" | "k" => this.select_prev(cx),
                    "down" | "j" => this.select_next(cx),
                    _ => {}
                }
            }))
            .when(!self.compact, |view| view.child(toolbar))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .w(relative(if self.compact { 0.68 } else { 0.58 }))
                            .h_full()
                            .min_w_0()
                            .border_r_1()
                            .border_color(border)
                            .child(left_pane),
                    )
                    .child(div().flex_1().h_full().min_w_0().child(right_pane)),
            )
    }
}

fn ref_badge(badge: &RefBadge, primary: Hsla, primary_fg: Hsla, muted_fg: Hsla, muted_bg: Hsla) -> Div {
    let is_remote = badge.kind == BranchKind::Remote;
    let (bg, fg) = if badge.is_current {
        (primary, primary_fg)
    } else if is_remote {
        (muted_bg, muted_fg)
    } else {
        (primary.alpha(0.22), primary)
    };
    div()
        .flex_shrink_0()
        .px_1p5()
        .rounded(px(4.))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .bg(bg)
        .text_color(fg)
        .child(badge.name.clone())
}
