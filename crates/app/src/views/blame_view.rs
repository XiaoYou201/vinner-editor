use std::path::PathBuf;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_git::{BlameResult, GitError};

use crate::panels::editor_tabs::format_bytes;
use crate::git_state::{
    GitController, GitEvent, abs_path_from_repo_rel, format_git_error_verbatim,
    format_relative_time, repo_rel_path, split_repo_path,
};

fn code_row_height(mono_size: Pixels) -> Pixels {
    px((f32::from(mono_size) * 1.7).round().max(22.))
}
const TAB_WIDTH: usize = 4;

/// Events emitted by [`BlameView`] toward `WorkspaceView`.
#[allow(clippy::enum_variant_names)]
pub enum BlameViewEvent {
    OpenCommit(String),
    OpenFile(PathBuf),
    OpenFileHistory(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlameRow {
    pub line_number: usize,
    pub group_index: usize,
    pub is_group_start: bool,
    pub commit_oid: String,
    pub short_oid: SharedString,
    pub is_uncommitted: bool,
    pub author: SharedString,
    pub rel_date: SharedString,
    pub summary: SharedString,
    pub content: SharedString,
}

enum BlameBodyState {
    Loading,
    TooLarge { size: u64, limit: u64 },
    Error(String),
    Ready {
        rows: Vec<BlameRow>,
        commit_count: usize,
    },
}

/// Read-only virtualized Git Blame tab (`blame:<path>`).
///
/// Displays short commit hash, author, and relative date on the first line of each
/// contiguous [`vinner_git::BlameGroup`] with alternating subtle group backgrounds,
/// and opens the clicked commit in [`crate::views::LogView`].
pub struct BlameView {
    git: Entity<GitController>,
    repo_rel_path: String,
    state: BlameBodyState,
    load_seq: u64,
    hovered_group: Option<usize>,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<BlameViewEvent> for BlameView {}

impl BlameView {
    pub fn tab_id_for_path(repo_rel_path: &str) -> SharedString {
        format!("blame:{repo_rel_path}").into()
    }

    pub fn tab_title_for_path(repo_rel_path: &str) -> SharedString {
        let (name, _) = split_repo_path(repo_rel_path);
        format!("{name} (Blame)").into()
    }

    pub fn new(
        git: Entity<GitController>,
        file_path: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_sub = cx.subscribe(&git, |this, _git, event: &GitEvent, cx| match event {
            GitEvent::IndexOrHeadChanged => {
                this.reload(cx);
            }
            GitEvent::WorktreeChanged(abs_paths) => {
                if let Some(repo) = this.git.read(cx).repo()
                    && abs_paths
                        .iter()
                        .any(|p| repo_rel_path(repo, p).as_deref() == Some(this.repo_rel_path.as_str()))
                {
                    this.reload(cx);
                }
            }
            _ => {}
        });

        let mut view = Self {
            git,
            repo_rel_path: file_path,
            state: BlameBodyState::Loading,
            load_seq: 0,
            hovered_group: None,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![git_sub],
        };
        view.reload(cx);
        view
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            self.state = BlameBodyState::Error("Current folder is not a Git repository".to_string());
            cx.notify();
            return;
        };

        self.load_seq = self.load_seq.wrapping_add(1);
        let seq = self.load_seq;
        let path = self.repo_rel_path.clone();

        cx.spawn(async move |this, cx| {
            let computed = cx
                .background_spawn(async move {
                    let result = repo.blame(&path, None)?;
                    let (rows, commit_count) = flatten_blame_result(&result);
                    Ok::<_, vinner_git::GitError>((rows, commit_count))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                if this.load_seq != seq {
                    return;
                }
                match computed {
                    Ok((rows, commit_count)) => {
                        this.state = BlameBodyState::Ready { rows, commit_count };
                    }
                    Err(GitError::FileTooLarge { size, limit, .. }) => {
                        this.state = BlameBodyState::TooLarge { size, limit };
                    }
                    Err(err) => {
                        this.state = BlameBodyState::Error(format_git_error_verbatim(&err));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_worktree_file(&self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo() else {
            return;
        };
        let abs = abs_path_from_repo_rel(repo, &self.repo_rel_path);
        cx.emit(BlameViewEvent::OpenFile(abs));
    }

    fn open_commit(&self, oid: String, cx: &mut Context<Self>) {
        cx.emit(BlameViewEvent::OpenCommit(oid));
    }

    fn hovered_commit_info(&self) -> Option<(&BlameRow,)> {
        let group_ix = self.hovered_group?;
        let BlameBodyState::Ready { rows, .. } = &self.state else {
            return None;
        };
        rows.iter()
            .find(|r| r.group_index == group_ix && r.is_group_start)
            .map(|r| (r,))
    }
}

impl Focusable for BlameView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BlameView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let primary = theme.primary;
        let mono_font = theme.mono_font_family.clone();

        let stats_label: Option<String> = match &self.state {
            BlameBodyState::Ready { rows, commit_count } => Some(format!(
                "{} lines · {} commits",
                rows.len(),
                commit_count
            )),
            _ => None,
        };

        let history_path = self.repo_rel_path.clone();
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
                    .child(Icon::new(assets::IconName::GitCommitHorizontal).small())
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .font_family(mono_font.clone())
                            .child(self.repo_rel_path.clone()),
                    )
                    .when_some(stats_label, |row, label| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(muted_fg)
                                .child(label),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("blame-open-history")
                            .small()
                            .ghost()
                            .icon(Icon::new(assets::IconName::Clock).small())
                            .label("File History")
                            .on_click(cx.listener(move |_this, _, _window, cx| {
                                cx.emit(BlameViewEvent::OpenFileHistory(history_path.clone()));
                            })),
                    )
                    .child(
                        Button::new("blame-open-file")
                            .small()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .label("Open File")
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.open_worktree_file(cx);
                            })),
                    )
                    .child(
                        Button::new("blame-refresh")
                            .small()
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .tooltip("Refresh Blame")
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.reload(cx);
                            })),
                    ),
            );

        let info_bar = match self.hovered_commit_info() {
            Some((row,)) => h_flex()
                .h(px(30.))
                .w_full()
                .px_3()
                .items_center()
                .gap_2()
                .bg(theme.muted.alpha(0.5))
                .border_b_1()
                .border_color(border)
                .text_xs()
                .overflow_hidden()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(mono_font.clone())
                        .text_color(if row.is_uncommitted {
                            theme.warning
                        } else {
                            primary
                        })
                        .child(row.short_oid.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .child(row.author.clone()),
                )
                .when(!row.rel_date.is_empty(), |r| {
                    r.child(
                        div()
                            .flex_shrink_0()
                            .text_color(muted_fg)
                            .child(row.rel_date.clone()),
                    )
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(muted_fg)
                        .child(if row.is_uncommitted {
                            SharedString::from("Uncommitted local changes")
                        } else {
                            row.summary.clone()
                        }),
                ),
            None => h_flex()
                .h(px(30.))
                .w_full()
                .px_3()
                .items_center()
                .bg(theme.muted.alpha(0.35))
                .border_b_1()
                .border_color(border)
                .text_xs()
                .text_color(muted_fg)
                .child("Hover a line for commit details · Click any committed line to inspect in Git Log"),
        };

        let body: AnyElement = match &self.state {
            BlameBodyState::Loading => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(IconName::Loader).large().text_color(muted_fg))
                .child(div().text_xs().text_color(muted_fg).child("Loading git blame…"))
                .into_any_element(),
            BlameBodyState::TooLarge { size, limit } => v_flex()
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
                        .child("File is too large for git blame"),
                )
                .child(div().text_xs().text_color(muted_fg).child(format!(
                    "{} (limit {})",
                    format_bytes(*size),
                    format_bytes(*limit)
                )))
                .into_any_element(),
            BlameBodyState::Error(msg) => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(Icon::new(IconName::CircleX).large().text_color(theme.danger))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Could not load git blame"),
                )
                .child(
                    div()
                        .text_xs()
                        .font_family(mono_font)
                        .text_color(muted_fg)
                        .child(msg.clone()),
                )
                .into_any_element(),
            BlameBodyState::Ready { rows, .. } if rows.is_empty() => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().text_xs().text_color(muted_fg).child("File is empty"))
                .into_any_element(),
            BlameBodyState::Ready { rows, .. } => {
                let row_count = rows.len();
                let hovered_group = self.hovered_group;
                let view_handle = cx.entity().clone();

                div()
                    .relative()
                    .size_full()
                    .child(
                        uniform_list("git-blame-list", row_count, move |range, _window, cx| {
                            let this = view_handle.read(cx);
                            let BlameBodyState::Ready { rows, .. } = &this.state else {
                                return Vec::new();
                            };
                            let theme = cx.theme();
                            let fg = theme.foreground;
                            let muted = theme.muted_foreground;
                            let border_c = theme.border;
                            let prim = theme.primary;
                            let warn = theme.warning;
                            let is_dark = theme.is_dark();
                            let alt_bg = theme.muted.alpha(if is_dark { 0.26 } else { 0.42 });
                            let hover_bg = theme.list_hover;
                            let mono = theme.mono_font_family.clone();
                            let mono_size = px(f32::from(theme.mono_font_size).clamp(11.0, 15.0));
                            let row_height = code_row_height(mono_size);

                            range
                                .map(|ix| {
                                    let row = &rows[ix];
                                    let group_ix = row.group_index;
                                    let is_alt = group_ix % 2 == 1;
                                    let is_hovered = hovered_group == Some(group_ix);
                                    let is_uncommitted = row.is_uncommitted;
                                    let commit_oid = row.commit_oid.clone();

                                    let view_hover = view_handle.clone();
                                    let view_click = view_handle.clone();

                                    let base_bg = if is_hovered {
                                        Some(hover_bg)
                                    } else if is_alt {
                                        Some(alt_bg)
                                    } else {
                                        None
                                    };

                                    let gutter = h_flex()
                                        .w(px(276.))
                                        .flex_shrink_0()
                                        .h_full()
                                        .px_2()
                                        .items_center()
                                        .gap_2()
                                        .border_r_1()
                                        .border_color(border_c.alpha(0.65))
                                        .text_xs()
                                        .when(!is_uncommitted, |g| g.cursor_pointer())
                                        .when(row.is_group_start, |g| {
                                            g.child(
                                                div()
                                                    .w(px(58.))
                                                    .flex_shrink_0()
                                                    .font_family(mono.clone())
                                                    .text_color(if is_uncommitted {
                                                        warn
                                                    } else {
                                                        prim
                                                    })
                                                    .child(row.short_oid.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .truncate()
                                                    .text_color(if is_uncommitted {
                                                        muted
                                                    } else {
                                                        fg
                                                    })
                                                    .child(row.author.clone()),
                                            )
                                            .child(
                                                div()
                                                    .w(px(58.))
                                                    .flex_shrink_0()
                                                    .text_right()
                                                    .text_color(muted)
                                                    .child(row.rel_date.clone()),
                                            )
                                        });

                                    h_flex()
                                        .id(("blame-row", ix))
                                        .w_full()
                                        .h(row_height)
                                        .items_center()
                                        .when_some(base_bg, |r, c| r.bg(c))
                                        .when(row.is_group_start && ix > 0, |r| {
                                            r.border_t_1().border_color(border_c.alpha(0.35))
                                        })
                                        .on_hover(move |hovered, _window, cx| {
                                            view_hover.update(cx, |this, cx| {
                                                let target = if *hovered { Some(group_ix) } else if this.hovered_group == Some(group_ix) { None } else { this.hovered_group };
                                                if this.hovered_group != target {
                                                    this.hovered_group = target;
                                                    cx.notify();
                                                }
                                            });
                                        })
                                        .when(!is_uncommitted, |r| {
                                            r.on_click(move |_, _window, cx| {
                                                view_click.update(cx, |this, cx| {
                                                    this.open_commit(commit_oid.clone(), cx);
                                                });
                                            })
                                        })
                                        .child(gutter)
                                        .child(
                                            div()
                                                .w(px(46.))
                                                .flex_shrink_0()
                                                .pr_2()
                                                .text_right()
                                                .font_family(mono.clone())
                                                .text_xs()
                                                .text_color(muted)
                                                .child(format!("{}", row.line_number)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .pl_2()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .font_family(mono.clone())
                                                .text_size(mono_size)
                                                .text_color(fg)
                                                .child(row.content.clone()),
                                        )
                                        .into_any_element()
                                })
                                .collect()
                        })
                        .size_full()
                        .track_scroll(&self.scroll_handle),
                    )
                    .child(Scrollbar::vertical(&self.scroll_handle))
                    .into_any_element()
            }
        };

        v_flex()
            .id("vinner-git-blame-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .child(toolbar)
            .child(info_bar)
            .child(div().flex_1().min_h_0().w_full().child(body))
    }
}

pub(crate) fn flatten_blame_result(result: &BlameResult) -> (Vec<BlameRow>, usize) {
    let mut rows = Vec::with_capacity(result.lines.len());
    let mut unique_commits = std::collections::HashSet::new();

    for (group_index, group) in result.groups.iter().enumerate() {
        if !group.commit.is_uncommitted {
            unique_commits.insert(group.commit.oid.as_str());
        }
        let short_oid: SharedString = if group.commit.is_uncommitted {
            "·······".into()
        } else {
            let s = &group.commit.oid[..group.commit.oid.len().min(7)];
            s.to_string().into()
        };
        let author: SharedString = if group.commit.is_uncommitted {
            "Not Committed Yet".into()
        } else {
            group.commit.author.clone().into()
        };
        let rel_date: SharedString = if group.commit.is_uncommitted {
            "local".into()
        } else {
            format_relative_time(group.commit.author_time).into()
        };
        let summary: SharedString = group.commit.summary.clone().into();

        for line_idx in group.line_range.clone() {
            let Some(line) = result.lines.get(line_idx) else {
                continue;
            };
            rows.push(BlameRow {
                line_number: line.final_line,
                group_index,
                is_group_start: line_idx == group.line_range.start,
                commit_oid: group.commit.oid.clone(),
                short_oid: short_oid.clone(),
                is_uncommitted: group.commit.is_uncommitted,
                author: author.clone(),
                rel_date: rel_date.clone(),
                summary: summary.clone(),
                content: expand_tabs(&line.content, TAB_WIDTH).into(),
            });
        }
    }

    (rows, unique_commits.len())
}

fn expand_tabs(text: &str, tab_width: usize) -> String {
    if !text.contains('\t') {
        return text.to_string();
    }
    let tab_width = tab_width.max(1);
    let mut out = String::with_capacity(text.len() + 16);
    let mut col = 0usize;
    for ch in text.chars() {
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
    out
}

#[cfg(test)]
mod tests {
    use super::flatten_blame_result;
    use vinner_git::{BlameCommit, BlameGroup, BlameLine, BlameResult};

    #[test]
    fn flattens_blame_groups_with_start_flags_and_uncommitted_lines() {
        let c1 = BlameCommit {
            oid: "1111111222222222222222222222222222222222".into(),
            author: "Alice".into(),
            author_mail: "alice@example.com".into(),
            author_time: 1_700_000_000,
            author_tz: "+0800".into(),
            summary: "初始化模块".into(),
            is_uncommitted: false,
            is_boundary: false,
        };
        let uncommitted = BlameCommit {
            oid: "0000000000000000000000000000000000000000".into(),
            author: "Not Committed Yet".into(),
            author_mail: "not.committed.yet".into(),
            author_time: 0,
            author_tz: "+0000".into(),
            summary: "".into(),
            is_uncommitted: true,
            is_boundary: false,
        };
        let result = BlameResult {
            lines: vec![
                BlameLine {
                    final_line: 1,
                    orig_line: 1,
                    commit_oid: c1.oid.clone(),
                    author: c1.author.clone(),
                    author_time: c1.author_time,
                    summary: c1.summary.clone(),
                    content: "\tfn main() {".into(),
                },
                BlameLine {
                    final_line: 2,
                    orig_line: 2,
                    commit_oid: c1.oid.clone(),
                    author: c1.author.clone(),
                    author_time: c1.author_time,
                    summary: c1.summary.clone(),
                    content: "    // 中文注释".into(),
                },
                BlameLine {
                    final_line: 3,
                    orig_line: 3,
                    commit_oid: uncommitted.oid.clone(),
                    author: uncommitted.author.clone(),
                    author_time: 0,
                    summary: "".into(),
                    content: "}".into(),
                },
            ],
            groups: vec![
                BlameGroup {
                    line_range: 0..2,
                    commit: c1,
                },
                BlameGroup {
                    line_range: 2..3,
                    commit: uncommitted,
                },
            ],
        };

        let (rows, unique_commits) = flatten_blame_result(&result);
        assert_eq!(unique_commits, 1);
        assert_eq!(rows.len(), 3);
        assert!(rows[0].is_group_start);
        assert!(!rows[1].is_group_start);
        assert_eq!(rows[0].group_index, 0);
        assert_eq!(rows[1].group_index, 0);
        assert_eq!(rows[0].short_oid.as_ref(), "1111111");
        assert_eq!(rows[0].content.as_ref(), "    fn main() {");
        assert!(rows[2].is_group_start);
        assert!(rows[2].is_uncommitted);
        assert_eq!(rows[2].group_index, 1);
    }
}
