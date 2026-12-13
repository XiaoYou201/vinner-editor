use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::TextEncoding;

/// Operating mode of [`EncodingPickerModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodingPickerMode {
    /// Initial two-item menu letting the user pick Reopen or Save with Encoding.
    ChooseAction,
    /// Selecting an encoding to reinterpret the file bytes on disk.
    Reopen,
    /// Selecting an encoding to convert & save the current editor buffer.
    Save,
}

/// Events emitted by [`EncodingPickerModal`].
pub enum EncodingPickerEvent {
    Reopen(TextEncoding),
    Save(TextEncoding),
    Dismissed,
}

#[derive(Clone, Copy)]
enum PickerRow {
    ActionReopen,
    ActionSave,
    Encoding(TextEncoding),
}

/// QuickOpen-style modal palette for "Reopen with Encoding…" and "Save with Encoding…".
pub struct EncodingPickerModal {
    input: Entity<InputState>,
    mode: EncodingPickerMode,
    started_at_choose: bool,
    current_encoding: TextEncoding,
    can_save: bool,
    rows: Vec<PickerRow>,
    selected_ix: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<EncodingPickerEvent> for EncodingPickerModal {}

impl EncodingPickerModal {
    pub fn new(
        initial_mode: EncodingPickerMode,
        current_encoding: TextEncoding,
        can_save: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let placeholder = mode_placeholder(initial_mode);
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));

        let input_sub = cx.subscribe_in(
            &input,
            window,
            |this, _input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => this.refresh_rows(cx),
                InputEvent::PressEnter { .. } => this.confirm_selected(window, cx),
                _ => {}
            },
        );

        input.update(cx, |state, cx| state.focus(window, cx));

        let mut modal = Self {
            input,
            mode: initial_mode,
            started_at_choose: initial_mode == EncodingPickerMode::ChooseAction,
            current_encoding,
            can_save,
            rows: Vec::new(),
            selected_ix: 0,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![input_sub],
        };
        modal.refresh_rows(cx);
        modal
    }

    fn switch_mode(
        &mut self,
        mode: EncodingPickerMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = mode;
        self.input.update(cx, |state, cx| {
            state.set_value("", window, cx);
            state.set_placeholder(mode_placeholder(mode), window, cx);
            state.focus(window, cx);
        });
        self.refresh_rows(cx);
    }

    fn refresh_rows(&mut self, cx: &mut Context<Self>) {
        let needle = self.input.read(cx).value().trim().to_ascii_lowercase();
        self.rows.clear();

        match self.mode {
            EncodingPickerMode::ChooseAction => {
                if needle.is_empty() || "reopen with encoding".contains(&needle) {
                    self.rows.push(PickerRow::ActionReopen);
                }
                if needle.is_empty() || "save with encoding".contains(&needle) {
                    self.rows.push(PickerRow::ActionSave);
                }
            }
            EncodingPickerMode::Reopen | EncodingPickerMode::Save => {
                for &enc in TextEncoding::common_encodings() {
                    if needle.is_empty()
                        || enc.display_name().to_ascii_lowercase().contains(&needle)
                        || enc.canonical_label().to_ascii_lowercase().contains(&needle)
                    {
                        self.rows.push(PickerRow::Encoding(enc));
                    }
                }
            }
        }

        if self.rows.is_empty() {
            self.selected_ix = 0;
        } else if self.mode != EncodingPickerMode::ChooseAction && needle.is_empty() {
            let cur_base = self.current_encoding.base_encoding();
            self.selected_ix = self
                .rows
                .iter()
                .position(|r| matches!(r, PickerRow::Encoding(e) if *e == cur_base))
                .unwrap_or(0);
        } else {
            self.selected_ix = self.selected_ix.min(self.rows.len() - 1);
        }
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_prev(&mut self, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.selected_ix = if self.selected_ix == 0 {
            self.rows.len() - 1
        } else {
            self.selected_ix - 1
        };
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn select_next(&mut self, cx: &mut Context<Self>) {
        if self.rows.is_empty() {
            return;
        }
        self.selected_ix = (self.selected_ix + 1) % self.rows.len();
        self.scroll_handle
            .scroll_to_item(self.selected_ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn confirm_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.activate_index(self.selected_ix, window, cx);
    }

    fn activate_index(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(&row) = self.rows.get(ix) else {
            return;
        };
        match row {
            PickerRow::ActionReopen => {
                self.switch_mode(EncodingPickerMode::Reopen, window, cx);
            }
            PickerRow::ActionSave => {
                if self.can_save {
                    self.switch_mode(EncodingPickerMode::Save, window, cx);
                }
            }
            PickerRow::Encoding(enc) => match self.mode {
                EncodingPickerMode::Reopen => cx.emit(EncodingPickerEvent::Reopen(enc)),
                EncodingPickerMode::Save => cx.emit(EncodingPickerEvent::Save(enc)),
                EncodingPickerMode::ChooseAction => {}
            },
        }
    }
}

impl Focusable for EncodingPickerModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for EncodingPickerModal {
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

        let item_count = self.rows.len();
        let selected_ix = self.selected_ix;
        let current_base = self.current_encoding.base_encoding();
        let can_save = self.can_save;
        let mode = self.mode;
        let show_back = self.started_at_choose && mode != EncodingPickerMode::ChooseAction;
        let list_view = cx.entity().clone();

        let mode_title = match mode {
            EncodingPickerMode::ChooseAction => "File Encoding",
            EncodingPickerMode::Reopen => "Reopen with Encoding",
            EncodingPickerMode::Save => "Save with Encoding",
        };

        div()
            .id("encoding-picker-backdrop")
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
                    cx.emit(EncodingPickerEvent::Dismissed);
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let ctrl = event.keystroke.modifiers.control;
                if key == "escape" {
                    window.prevent_default();
                    cx.stop_propagation();
                    cx.emit(EncodingPickerEvent::Dismissed);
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
                    .id("encoding-picker-surface")
                    .w(px(480.))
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
                            .when(show_back, |row| {
                                row.child(
                                    Button::new("encoding-picker-back")
                                        .icon(IconName::ArrowLeft)
                                        .small()
                                        .ghost()
                                        .tooltip("Back")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.switch_mode(
                                                EncodingPickerMode::ChooseAction,
                                                window,
                                                cx,
                                            );
                                        })),
                                )
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded(px(4.))
                                    .bg(muted_bg)
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted_fg)
                                    .child(mode_title),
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
                    .child(if item_count == 0 {
                        div()
                            .px_4()
                            .py_6()
                            .text_xs()
                            .text_color(muted_fg)
                            .child("No matching encodings")
                            .into_any_element()
                    } else {
                        let row_h = if mode == EncodingPickerMode::ChooseAction {
                            42.0
                        } else {
                            34.0
                        };
                        let list_height = px((item_count.min(12) as f32) * row_h + 8.0);
                        div()
                            .w_full()
                            .h(list_height)
                            .py_1()
                            .child(
                                uniform_list(
                                    "encoding-picker-list",
                                    item_count,
                                    move |range, _window, cx| {
                                        let state = list_view.read(cx);
                                        range
                                            .map(|ix| {
                                                let is_selected = ix == selected_ix;
                                                let click_view = list_view.clone();

                                                match state.rows[ix] {
                                                    PickerRow::ActionReopen => ListItem::new(ix)
                                                        .w_full()
                                                        .selected(is_selected)
                                                        .h(px(42.))
                                                        .px_3()
                                                        .on_click(move |_, window, cx| {
                                                            click_view.update(cx, |this, cx| {
                                                                this.activate_index(ix, window, cx);
                                                            });
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .child(
                                                                    v_flex()
                                                                        .gap_0p5()
                                                                        .child(
                                                                            div()
                                                                                .text_sm()
                                                                                .font_weight(FontWeight::MEDIUM)
                                                                                .child("Reopen with Encoding…"),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .text_color(muted_fg)
                                                                                .child("Re-decode file bytes from disk using another encoding"),
                                                                        ),
                                                                )
                                                                .child(
                                                                    Icon::new(IconName::ChevronRight)
                                                                        .small()
                                                                        .text_color(muted_fg),
                                                                ),
                                                        )
                                                        .into_any_element(),
                                                    PickerRow::ActionSave => ListItem::new(ix)
                                                        .w_full()
                                                        .selected(is_selected)
                                                        .disabled(!can_save)
                                                        .h(px(42.))
                                                        .px_3()
                                                        .on_click(move |_, window, cx| {
                                                            click_view.update(cx, |this, cx| {
                                                                this.activate_index(ix, window, cx);
                                                            });
                                                        })
                                                        .child(
                                                            h_flex()
                                                                .w_full()
                                                                .items_center()
                                                                .justify_between()
                                                                .gap_2()
                                                                .when(!can_save, |r| r.opacity(0.5))
                                                                .child(
                                                                    v_flex()
                                                                        .gap_0p5()
                                                                        .child(
                                                                            div()
                                                                                .text_sm()
                                                                                .font_weight(FontWeight::MEDIUM)
                                                                                .child("Save with Encoding…"),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_xs()
                                                                                .text_color(muted_fg)
                                                                                .child(if can_save {
                                                                                    "Convert and write the current buffer using another encoding"
                                                                                } else {
                                                                                    "Unavailable for binary, read-only, or lossy-decoded files"
                                                                                }),
                                                                        ),
                                                                )
                                                                .child(
                                                                    Icon::new(IconName::ChevronRight)
                                                                        .small()
                                                                        .text_color(muted_fg),
                                                                ),
                                                        )
                                                        .into_any_element(),
                                                    PickerRow::Encoding(enc) => {
                                                        let is_current = enc == current_base;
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
                                                                    .child(
                                                                        h_flex()
                                                                            .items_center()
                                                                            .gap_2()
                                                                            .child(
                                                                                div()
                                                                                    .when(is_current, |d| {
                                                                                        d.font_weight(
                                                                                            FontWeight::SEMIBOLD,
                                                                                        )
                                                                                    })
                                                                                    .child(enc.display_name()),
                                                                            )
                                                                            .when(
                                                                                enc.canonical_label()
                                                                                    != enc.display_name(),
                                                                                |row| {
                                                                                    row.child(
                                                                                        div()
                                                                                            .text_xs()
                                                                                            .text_color(muted_fg)
                                                                                            .child(enc.canonical_label()),
                                                                                    )
                                                                                },
                                                                            ),
                                                                    )
                                                                    .when(is_current, |row| {
                                                                        row.child(
                                                                            h_flex()
                                                                                .items_center()
                                                                                .gap_1()
                                                                                .text_xs()
                                                                                .text_color(primary)
                                                                                .child("Current")
                                                                                .child(
                                                                                    Icon::new(IconName::Check)
                                                                                        .small(),
                                                                                ),
                                                                        )
                                                                    }),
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
                            .child("↑↓ navigate · ↵ select · Esc close")
                            .child(format!("Current: {}", self.current_encoding)),
                    ),
            )
    }
}

fn mode_placeholder(mode: EncodingPickerMode) -> &'static str {
    match mode {
        EncodingPickerMode::ChooseAction => "Select encoding action…",
        EncodingPickerMode::Reopen => "Choose encoding to reopen with…",
        EncodingPickerMode::Save => "Choose encoding to save with…",
    }
}
