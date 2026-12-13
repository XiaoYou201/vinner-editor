use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_git::{BranchEntry, BranchKind};

use crate::git_state::{GitController, format_git_error_verbatim, open_git_output_dialog};

/// Events emitted by [`BranchPickerModal`].
pub enum BranchPickerEvent {
    Switched(String),
    Dismissed,
}

#[derive(Clone)]
enum BranchItem {
    Existing(BranchEntry),
    CreateNew(String),
}

/// QuickOpen-style modal for filtering local & remote branches, switching branches,
/// or creating a new branch from the query text.
pub struct BranchPickerModal {
    git: Entity<GitController>,
    input: Entity<InputState>,
    all_branches: Vec<BranchEntry>,
    items: Vec<BranchItem>,
    loading: bool,
    switching: bool,
    selected_ix: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<BranchPickerEvent> for BranchPickerModal {}

impl BranchPickerModal {
    pub fn new(
        git: Entity<GitController>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Switch branch or type a new branch name…")
        });

        let input_sub =
            cx.subscribe_in(&input, window, |this, _input, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::Change => this.refresh_filter(cx),
                    InputEvent::PressEnter { .. } => this.confirm_selected(window, cx),
                    _ => {}
                }
            });

        input.update(cx, |state, cx| state.focus(window, cx));

        let mut modal = Self {
            git,
            input,
            all_branches: Vec::new(),
            items: Vec::new(),
            loading: true,
            switching: false,
            selected_ix: 0,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![input_sub],
        };
        modal.load_branches(cx);
        modal
    }

    fn load_branches(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            self.loading = false;
            return;
        };

        cx.spawn(async move |this, cx| {
            let res = cx
                .background_spawn(async move { repo.list_branches() })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                if let Ok(mut branches) = res {
                    branches.sort_by(|a, b| {
                        b.is_current
                            .cmp(&a.is_current)
                            .then_with(|| {
                                (a.kind == BranchKind::Remote)
                                    .cmp(&(b.kind == BranchKind::Remote))
                            })
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    this.all_branches = branches;
                    this.refresh_filter(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_filter(&mut self, cx: &mut Context<Self>) {
        let raw_query = self.input.read(cx).value().to_string();
        let query = raw_query.trim();
        let needle = query.to_ascii_lowercase();

        let mut scored: Vec<(u8, BranchEntry)> = self
            .all_branches
            .iter()
            .filter_map(|b| {
                if needle.is_empty() {
                    return Some((0, b.clone()));
                }
                let lower = b.name.to_ascii_lowercase();
                if lower == needle {
                    Some((0, b.clone()))
                } else if lower.starts_with(&needle) {
                    Some((1, b.clone()))
                } else if lower.contains(&needle) {
                    Some((2, b.clone()))
                } else if fuzzy_subsequence_match(&lower, &needle) {
                    Some((3, b.clone()))
                } else {
                    None
                }
            })
            .collect();

        scored.sort_by(|(sa, a), (sb, b)| {
            sa.cmp(sb)
                .then_with(|| b.is_current.cmp(&a.is_current))
                .then_with(|| {
                    (a.kind == BranchKind::Remote).cmp(&(b.kind == BranchKind::Remote))
                })
                .then_with(|| a.name.cmp(&b.name))
        });

        self.items = scored
            .into_iter()
            .map(|(_, b)| BranchItem::Existing(b))
            .collect();

        if !query.is_empty() {
            let exact_local = self
                .all_branches
                .iter()
                .any(|b| b.kind == BranchKind::Local && b.name == query);
            if !exact_local {
                self.items.push(BranchItem::CreateNew(query.to_string()));
            }
        }

        if self.items.is_empty() {
            self.selected_ix = 0;
        } else {
            self.selected_ix = self.selected_ix.min(self.items.len() - 1);
        }
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_prev(&mut self, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        self.selected_ix = if self.selected_ix == 0 {
            self.items.len() - 1
        } else {
            self.selected_ix - 1
        };
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.items.is_empty() {
            return;
        }
        self.selected_ix = (self.selected_ix + 1) % self.items.len();
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn confirm_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_index(self.selected_ix, window, cx);
    }

    fn activate_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.switching {
            return;
        }
        let Some(item) = self.items.get(ix).cloned() else {
            return;
        };
        let Some(repo) = self.git.read(cx).repo().cloned() else {
            return;
        };

        // If the user clicked the already-active local branch, just dismiss cleanly.
        if let BranchItem::Existing(ref b) = item
            && b.is_current
        {
            cx.emit(BranchPickerEvent::Dismissed);
            return;
        }

        let existing_locals: Vec<String> = self
            .all_branches
            .iter()
            .filter(|b| b.kind == BranchKind::Local)
            .map(|b| b.name.clone())
            .collect();

        self.switching = true;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let (target_label, res) = cx
                .background_spawn(async move {
                    match item {
                        BranchItem::Existing(entry) => match entry.kind {
                            BranchKind::Local => {
                                let name = entry.name.clone();
                                let r = repo.switch_branch(&name);
                                (name, r)
                            }
                            BranchKind::Remote => {
                                let local_name = entry
                                    .name
                                    .split_once('/')
                                    .map(|(_, rest)| rest.to_string())
                                    .unwrap_or_else(|| entry.name.clone());
                                let r = if existing_locals.contains(&local_name) {
                                    repo.switch_branch(&local_name)
                                } else {
                                    repo.create_and_switch_branch(&local_name, Some(&entry.name))
                                };
                                (local_name, r)
                            }
                        },
                        BranchItem::CreateNew(new_name) => {
                            let r = repo.create_and_switch_branch(&new_name, None);
                            (new_name, r)
                        }
                    }
                })
                .await;

            let _ = this.update_in(cx, |this, window, cx| {
                this.switching = false;
                match res {
                    Ok(()) => {
                        this.git.update(cx, |g, cx| g.notify_repo_mutated(cx));
                        cx.emit(BranchPickerEvent::Switched(target_label));
                    }
                    Err(err) => {
                        let body = format_git_error_verbatim(&err);
                        cx.emit(BranchPickerEvent::Dismissed);
                        open_git_output_dialog(
                            &format!("Failed to Switch to \"{target_label}\""),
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
}

impl Focusable for BranchPickerModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for BranchPickerModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let popover_bg = theme.popover;
        let popover_fg = theme.popover_foreground;
        let border = theme.border;
        let muted_fg = theme.muted_foreground;
        let muted_bg = theme.muted;
        let primary = theme.primary;
        let overlay = theme.overlay;
        let radius = theme.radius_lg;

        let item_count = self.items.len();
        let selected_ix = self.selected_ix;
        let loading = self.loading;
        let total_branches = self.all_branches.len();
        let list_view = cx.entity().clone();

        div()
            .id("branch-picker-backdrop")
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
                    cx.emit(BranchPickerEvent::Dismissed);
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let ctrl = event.keystroke.modifiers.control;
                if key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.emit(BranchPickerEvent::Dismissed);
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
                    .id("branch-picker-surface")
                    .w(px(520.))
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
                            .child(
                                Icon::new(assets::IconName::GitBranch)
                                    .small()
                                    .text_color(muted_fg),
                            )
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
                    .child(if loading {
                        div()
                            .px_4()
                            .py_6()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("Loading branches…")
                            .into_any_element()
                    } else if item_count == 0 {
                        div()
                            .px_4()
                            .py_6()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("No branches found — type a name to create a new branch")
                            .into_any_element()
                    } else {
                        let list_height = px((item_count.min(12) as f32) * 34.0 + 8.0);
                        div()
                            .w_full()
                            .h(list_height)
                            .py_1()
                            .child(
                                uniform_list(
                                    "branch-picker-list",
                                    item_count,
                                    move |range, _window, cx| {
                                        let state = list_view.read(cx);
                                        range
                                            .map(|ix| {
                                                let is_selected = ix == selected_ix;
                                                let click_view = list_view.clone();

                                                match &state.items[ix] {
                                                    BranchItem::Existing(branch) => {
                                                        let is_remote =
                                                            branch.kind == BranchKind::Remote;
                                                        let is_current = branch.is_current;
                                                        ListItem::new(ix)
                                                            .w_full()
                                                            .selected(is_selected)
                                                            .h(px(34.))
                                                            .px_3()
                                                            .text_sm()
                                                            .on_click(move |_, window, cx| {
                                                                click_view.update(cx, |this, cx| {
                                                                    this.activate_index(
                                                                        ix, window, cx,
                                                                    );
                                                                });
                                                            })
                                                            .child(
                                                                h_flex()
                                                                    .w_full()
                                                                    .items_center()
                                                                    .justify_between()
                                                                    .gap_2()
                                                                    .overflow_hidden()
                                                                    .child(
                                                                        h_flex()
                                                                            .flex_1()
                                                                            .min_w_0()
                                                                            .items_center()
                                                                            .gap_2()
                                                                            .overflow_hidden()
                                                                            .child(
                                                                                Icon::new(
                                                                                    assets::IconName::GitBranch,
                                                                                )
                                                                                .small()
                                                                                .text_color(
                                                                                    if is_current {
                                                                                        primary
                                                                                    } else {
                                                                                        muted_fg
                                                                                    },
                                                                                ),
                                                                            )
                                                                            .child(
                                                                                div()
                                                                                    .flex_shrink_0()
                                                                                    .when(
                                                                                        is_current,
                                                                                        |d| {
                                                                                            d.font_weight(
                                                                                                FontWeight::SEMIBOLD,
                                                                                            )
                                                                                        },
                                                                                    )
                                                                                    .child(
                                                                                        branch
                                                                                            .name
                                                                                            .clone(),
                                                                                    ),
                                                                            )
                                                                            .when(
                                                                                !branch
                                                                                    .subject
                                                                                    .is_empty(),
                                                                                |row| {
                                                                                    row.child(
                                                                                        div()
                                                                                            .flex_1()
                                                                                            .min_w_0()
                                                                                            .truncate()
                                                                                            .text_xs()
                                                                                            .text_color(
                                                                                                muted_fg,
                                                                                            )
                                                                                            .child(
                                                                                                branch
                                                                                                    .subject
                                                                                                    .clone(),
                                                                                            ),
                                                                                    )
                                                                                },
                                                                            ),
                                                                    )
                                                                    .child(
                                                                        h_flex()
                                                                            .flex_shrink_0()
                                                                            .items_center()
                                                                            .gap_1p5()
                                                                            .when(is_remote, |r| {
                                                                                r.child(
                                                                                    div()
                                                                                        .px_1p5()
                                                                                        .rounded(px(4.))
                                                                                        .bg(muted_bg)
                                                                                        .text_xs()
                                                                                        .text_color(muted_fg)
                                                                                        .child("remote"),
                                                                                )
                                                                            })
                                                                            .when(is_current, |r| {
                                                                                r.child(
                                                                                    Icon::new(
                                                                                        IconName::Check,
                                                                                    )
                                                                                    .small()
                                                                                    .text_color(
                                                                                        primary,
                                                                                    ),
                                                                                )
                                                                            }),
                                                                    ),
                                                            )
                                                            .into_any_element()
                                                    }
                                                    BranchItem::CreateNew(name) => ListItem::new(ix)
                                                        .w_full()
                                                        .selected(is_selected)
                                                        .h(px(34.))
                                                        .px_3()
                                                        .text_sm()
                                                        .on_click(move |_, window, cx| {
                                                            click_view.update(cx, |this, cx| {
                                                                this.activate_index(ix, window, cx);
                                                            });
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .gap_2()
                                                                .child(
                                                                    Icon::new(IconName::Plus)
                                                                        .small()
                                                                        .text_color(primary),
                                                                )
                                                                .child(format!(
                                                                    "Create branch: {name}"
                                                                )),
                                                        )
                                                        .into_any_element(),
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
                            .child("↑↓ navigate · ↵ switch / create · Esc close")
                            .child(format!("{total_branches} branches")),
                    ),
            )
    }
}

fn fuzzy_subsequence_match(haystack: &str, needle: &str) -> bool {
    let mut chars = needle.chars();
    let Some(mut cur) = chars.next() else {
        return true;
    };
    for h in haystack.chars() {
        if h == cur {
            if let Some(next) = chars.next() {
                cur = next;
            } else {
                return true;
            }
        }
    }
    false
}
