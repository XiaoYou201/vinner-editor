use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{self, Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_core::{FindDirection, FindOutcome, FindQuery, LargeFile, LineIndex, LineLookup, Row};

use crate::panels::editor_tabs::format_bytes;

const TAB_WIDTH: usize = 4;
const TICK: Duration = Duration::from_millis(200);
/// ⌘C copies at most this much of the selected line.
const MAX_COPY_BYTES: u64 = 8 * 1024 * 1024;
const TEXT_PADDING: f32 = 8.0;
const SCROLLBAR_WIDTH: f32 = 12.0;
const MIN_THUMB_HEIGHT: f32 = 24.0;
/// Rows assumed visible before the viewport has been measured.
const FALLBACK_ROWS: usize = 60;
/// The top line number is updated by counting newlines when the top moved at most this far;
/// further jumps go through the line index.
const INCREMENTAL_LINE_BYTES: u64 = 1024 * 1024;

/// Read-only viewer for files above the large-file threshold. Only the visible rows are read,
/// so a file of any size opens immediately; line numbers appear as the background line index
/// reaches them.
pub struct LargeFileView {
    file: Arc<LargeFile>,
    index: Arc<LineIndex>,
    /// Start of the first visible row.
    top: u64,
    /// How far the first row is scrolled out of view, in `0..row_height`.
    scroll_y: Pixels,
    scroll_x: Pixels,
    /// `(offset, line)` for the last computed top row.
    top_line: Option<(u64, u64)>,
    /// Start of the clicked row (⌘C copies its line).
    selected: Option<u64>,
    /// Text area plus scrollbar, in window coordinates.
    viewport: Bounds<Pixels>,
    row_height: Pixels,
    char_width: Pixels,
    gutter_width: Pixels,
    /// Widest visible row in columns at the last render.
    widest_cols: usize,
    /// Start of the first row below the viewport at the last render.
    visible_end: u64,
    /// Top that puts the last row at the bottom, cached per number of whole visible rows.
    end_top: Option<(usize, u64)>,
    find_input: Entity<InputState>,
    find_open: bool,
    match_case: bool,
    current_match: Option<Range<u64>>,
    search: Option<RunningSearch>,
    search_seq: u64,
    goto_input: Entity<InputState>,
    goto_open: bool,
    /// 0-based line to jump to once the index reaches it.
    pending_goto: Option<u64>,
    message: Option<SharedString>,
    /// Pointer offset within the scrollbar thumb while dragging it.
    thumb_grab: Option<Pixels>,
    ticking: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

struct RunningSearch {
    seq: u64,
    cancel: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
}

impl LargeFileView {
    pub fn new(file: LargeFile, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
        let goto_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Line number, or a position like 50%")
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &find_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { shift, .. } = event {
                        let direction = if *shift {
                            FindDirection::Backward
                        } else {
                            FindDirection::Forward
                        };
                        this.find(direction, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &goto_input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_goto(window, cx);
                    }
                },
            ),
        ];
        let len = file.len();
        let mut view = Self {
            file: Arc::new(file),
            index: Arc::new(LineIndex::new(len)),
            top: 0,
            scroll_y: px(0.),
            scroll_x: px(0.),
            top_line: Some((0, 0)),
            selected: None,
            viewport: Bounds::default(),
            row_height: px(24.),
            char_width: px(9.),
            gutter_width: px(60.),
            widest_cols: 0,
            visible_end: 0,
            end_top: None,
            find_input,
            find_open: false,
            match_case: false,
            current_match: None,
            search: None,
            search_seq: 0,
            goto_input,
            goto_open: false,
            pending_goto: None,
            message: None,
            thumb_grab: None,
            ticking: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        view.start_indexing(cx);
        view
    }

    /// Swaps in a fresh handle after the file changed on disk, keeping the scroll position.
    pub fn replace_file(&mut self, file: LargeFile, cx: &mut Context<Self>) {
        self.index.cancel();
        self.cancel_search();
        let len = file.len();
        self.file = Arc::new(file);
        self.index = Arc::new(LineIndex::new(len));
        self.top = self.file.row_start_at_or_before(self.top);
        self.scroll_y = px(0.);
        self.top_line = None;
        self.end_top = None;
        self.selected = None;
        self.current_match = None;
        self.start_indexing(cx);
        cx.notify();
    }

    /// 0-based line of the selected row (or the top row), once indexing has reached it.
    pub fn current_line(&self) -> Option<u64> {
        self.index
            .line_of(&self.file, self.selected.unwrap_or(self.top))
    }

    /// Jumps to 0-based `line` now, or as soon as indexing reaches it.
    pub fn go_to_line(&mut self, line: u64, cx: &mut Context<Self>) {
        self.pending_goto = Some(line);
        self.try_pending_goto();
        self.ensure_ticking(cx);
        cx.notify();
    }

    fn start_indexing(&mut self, cx: &mut Context<Self>) {
        let file = self.file.clone();
        let index = self.index.clone();
        let spawned = std::thread::Builder::new()
            .name("large-file-index".into())
            .spawn(move || index.build(&file));
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "failed to start line indexing");
        }
        self.ensure_ticking(cx);
    }

    /// Re-renders periodically while indexing or searching so progress stays current.
    fn ensure_ticking(&mut self, cx: &mut Context<Self>) {
        if self.ticking {
            return;
        }
        self.ticking = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                match this.update(cx, |this, cx| this.tick(cx)) {
                    Ok(true) => {}
                    _ => break,
                }
            }
        })
        .detach();
    }

    fn tick(&mut self, cx: &mut Context<Self>) -> bool {
        self.try_pending_goto();
        cx.notify();
        let busy = !self.index.is_done() || self.search.is_some() || self.pending_goto.is_some();
        self.ticking = busy;
        busy
    }

    fn cancel_search(&mut self) {
        if let Some(search) = self.search.take() {
            search.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn visible_whole_rows(&self) -> usize {
        if self.viewport.size.height <= px(0.) {
            return FALLBACK_ROWS;
        }
        ((self.viewport.size.height / self.row_height).floor() as usize).max(1)
    }

    fn end_top(&mut self) -> u64 {
        let rows = self.visible_whole_rows();
        if let Some((cached_rows, top)) = self.end_top
            && cached_rows == rows
        {
            return top;
        }
        let top = self
            .file
            .rows_before(self.file.last_row_start(), rows.saturating_sub(1));
        self.end_top = Some((rows, top));
        top
    }

    fn set_top(&mut self, offset: u64) {
        let end_top = self.end_top();
        self.top = self.file.row_start_at_or_before(offset.min(end_top));
        self.scroll_y = px(0.);
    }

    /// Scrolls by `dy` pixels (positive moves toward the end of the file).
    fn scroll_by(&mut self, dy: Pixels) {
        let row_height = self.row_height;
        let end_top = self.end_top();
        let mut y = self.scroll_y + dy;
        while y >= row_height {
            match self.file.row(self.top).next {
                Some(next) if self.top < end_top => {
                    self.top = next;
                    y -= row_height;
                }
                _ => {
                    y = px(0.);
                    break;
                }
            }
        }
        while y < px(0.) {
            match self.file.prev_row_start(self.top) {
                Some(prev) => {
                    self.top = prev;
                    y += row_height;
                }
                None => {
                    y = px(0.);
                    break;
                }
            }
        }
        if self.top >= end_top {
            y = px(0.);
        }
        self.scroll_y = y;
    }

    fn scroll_x_by(&mut self, dx: Pixels) {
        let text_width = self.text_width();
        let content = self.char_width * self.widest_cols as f32 + px(2. * TEXT_PADDING);
        let max = (content - text_width).max(px(0.));
        self.scroll_x = (self.scroll_x + dx).clamp(px(0.), max);
    }

    fn text_width(&self) -> Pixels {
        (self.viewport.size.width - self.gutter_width - px(SCROLLBAR_WIDTH)).max(px(0.))
    }

    /// Places the row containing `offset` about a third of the way down, unless it is
    /// already comfortably visible.
    fn reveal(&mut self, offset: u64) {
        let row = self.file.row_start_at_or_before(offset);
        let rows = self.visible_whole_rows();
        let visible = row >= self.top && row < self.visible_end && self.visible_end > self.top;
        let near_bottom = visible
            && self
                .file
                .row(row)
                .next
                .is_none_or(|n| n >= self.visible_end);
        if !visible || near_bottom {
            let target = self.file.rows_before(row, rows / 3);
            self.set_top(target);
        }
        self.selected = Some(row);
    }

    fn reveal_column(&mut self, range: &Range<u64>) {
        let row = self.file.row(self.file.row_start_at_or_before(range.start));
        let display = self.file.display_range(&row);
        let prefix = self
            .file
            .decode(display.start..range.start.max(display.start));
        let col = display_width(&prefix);
        let x = self.char_width * col as f32;
        let text_width = self.text_width();
        if x < self.scroll_x || x > self.scroll_x + text_width - self.char_width * 8. {
            self.scroll_x = (x - text_width / 3.).max(px(0.));
        }
    }

    fn top_line_number(&mut self) -> Option<u64> {
        if let Some((offset, line)) = self.top_line {
            if offset == self.top {
                return Some(line);
            }
            if offset.abs_diff(self.top) <= INCREMENTAL_LINE_BYTES {
                let (lo, hi) = (offset.min(self.top), offset.max(self.top));
                if let Ok(newlines) = self.file.count_newlines(lo..hi) {
                    let line = if self.top > offset {
                        line + newlines
                    } else {
                        line - newlines
                    };
                    self.top_line = Some((self.top, line));
                    return Some(line);
                }
            }
        }
        let line = self.index.line_of(&self.file, self.top)?;
        self.top_line = Some((self.top, line));
        Some(line)
    }

    /// Rows to draw (one past the bottom edge) with their 1-based line numbers, if known.
    fn layout_rows(&mut self) -> Vec<(Row, Option<u64>)> {
        let capacity = if self.viewport.size.height > px(0.) {
            ((self.viewport.size.height + self.scroll_y) / self.row_height).ceil() as usize + 1
        } else {
            FALLBACK_ROWS
        };
        let mut line = self.top_line_number();
        let mut rows = Vec::with_capacity(capacity);
        let mut next = Some(self.top);
        while let Some(start) = next
            && rows.len() < capacity
        {
            let row = self.file.row(start);
            let number = if row.continuation {
                None
            } else {
                line.map(|l| l + 1)
            };
            rows.push((row, number));
            if row.ends_line() {
                line = line.map(|l| l + 1);
            }
            next = row.next;
        }
        self.visible_end = next.unwrap_or(self.file.len() + 1);
        rows
    }

    fn try_pending_goto(&mut self) {
        let Some(line) = self.pending_goto else {
            return;
        };
        match self.index.line_start(&self.file, line) {
            LineLookup::Found(offset) => {
                self.pending_goto = None;
                self.message = None;
                self.reveal(offset);
            }
            LineLookup::NotIndexedYet => {
                self.message = Some(
                    format!(
                        "Line {} is not indexed yet; jumping there when indexing reaches it",
                        group_digits(line + 1)
                    )
                    .into(),
                );
            }
            LineLookup::OutOfRange { total_lines } => {
                self.pending_goto = None;
                self.message =
                    Some(format!("The file has {} lines", group_digits(total_lines)).into());
            }
        }
    }

    fn submit_goto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.goto_input.read(cx).value().trim().to_string();
        if let Some(percent) = text.strip_suffix('%') {
            let Ok(percent) = percent.trim().parse::<f64>() else {
                self.message = Some("Enter a line number or a percentage like 50%".into());
                cx.notify();
                return;
            };
            let offset = (self.file.len() as f64 * percent.clamp(0., 100.) / 100.) as u64;
            self.pending_goto = None;
            self.message = None;
            self.set_top(offset);
            self.selected = Some(self.top);
        } else {
            let Ok(line) = text.replace([',', '_'], "").parse::<u64>() else {
                self.message = Some("Enter a line number or a percentage like 50%".into());
                cx.notify();
                return;
            };
            self.go_to_line(line.saturating_sub(1), cx);
        }
        self.goto_open = false;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_open = true;
        self.goto_open = false;
        self.find_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn open_goto(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_open = true;
        self.find_open = false;
        self.goto_input
            .update(cx, |state, cx| state.focus(window, cx));
        cx.notify();
    }

    fn close_bars(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search.is_some() {
            self.cancel_search();
        } else {
            self.find_open = false;
            self.goto_open = false;
            self.pending_goto = None;
            self.message = None;
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn find(&mut self, direction: FindDirection, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.find_input.read(cx).value().to_string();
        if text.is_empty() {
            self.open_find(window, cx);
            return;
        }
        self.cancel_search();
        let from = match &self.current_match {
            Some(m) if m.start >= self.top && m.start < self.visible_end => match direction {
                FindDirection::Forward => m.start + 1,
                FindDirection::Backward => m.start,
            },
            _ => self.top,
        };
        self.search_seq += 1;
        let seq = self.search_seq;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(0));
        self.search = Some(RunningSearch {
            seq,
            cancel: cancel.clone(),
            progress: progress.clone(),
        });
        self.message = None;

        let file = self.file.clone();
        let query = FindQuery {
            text,
            match_case: self.match_case,
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(
                    async move { file.find(&query, from, direction, &progress, &cancel) },
                )
                .await;
            let _ = this.update(cx, |this, cx| this.finish_find(seq, outcome, cx));
        })
        .detach();
        self.ensure_ticking(cx);
        cx.notify();
    }

    fn finish_find(
        &mut self,
        seq: u64,
        outcome: std::io::Result<FindOutcome>,
        cx: &mut Context<Self>,
    ) {
        if self.search.as_ref().is_none_or(|s| s.seq != seq) {
            return;
        }
        self.search = None;
        self.message = match outcome {
            Ok(FindOutcome::Found { range, wrapped }) => {
                self.reveal(range.start);
                self.reveal_column(&range);
                self.current_match = Some(range);
                wrapped.then(|| "Wrapped around the file".into())
            }
            Ok(FindOutcome::NotFound) => {
                self.current_match = None;
                Some("No matches".into())
            }
            Ok(FindOutcome::Cancelled) => Some("Search stopped".into()),
            Ok(FindOutcome::InvalidQuery(message)) => Some(message.into()),
            Err(err) => Some(format!("Read error: {err}").into()),
        };
        cx.notify();
    }

    fn copy_selected_line(&mut self, cx: &mut Context<Self>) {
        let row = self.selected.unwrap_or(self.top);
        let (text, truncated) = self.file.line_text(row, MAX_COPY_BYTES);
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.message = Some(if truncated {
            format!(
                "Copied the first {} of the line",
                format_bytes(MAX_COPY_BYTES)
            )
            .into()
        } else {
            "Line copied".into()
        });
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let key = keystroke.key.as_str();
        let cmd = keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;
        let ctrl = keystroke.modifiers.control;

        match (key, cmd, ctrl) {
            ("f", true, false) => self.open_find(window, cx),
            ("l", true, false) | ("g", false, true) => self.open_goto(window, cx),
            ("g", true, false) | ("f3", false, false) => {
                let direction = if shift {
                    FindDirection::Backward
                } else {
                    FindDirection::Forward
                };
                self.find(direction, window, cx);
            }
            _ => {
                let input_focused = self.find_input.read(cx).focus_handle(cx).is_focused(window)
                    || self.goto_input.read(cx).focus_handle(cx).is_focused(window);
                if input_focused || !self.handle_navigation_key(key, cmd, cx) {
                    return;
                }
            }
        }
        cx.stop_propagation();
    }

    fn handle_navigation_key(&mut self, key: &str, cmd: bool, cx: &mut Context<Self>) -> bool {
        let page = (self.viewport.size.height - self.row_height).max(self.row_height);
        match (key, cmd) {
            ("c", true) => {
                self.copy_selected_line(cx);
                return true;
            }
            ("up", false) => self.scroll_by(-self.row_height),
            ("down", false) => self.scroll_by(self.row_height),
            ("pageup", _) => self.scroll_by(-page),
            ("pagedown", _) => self.scroll_by(page),
            ("home", _) | ("up", true) => self.set_top(0),
            ("end", _) | ("down", true) => self.set_top(self.file.len()),
            ("left", false) => self.scroll_x_by(-self.char_width * 4.),
            ("right", false) => self.scroll_x_by(self.char_width * 4.),
            _ => return false,
        }
        cx.notify();
        true
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(self.row_height);
        let (dx, dy) = if event.modifiers.shift && delta.x == px(0.) {
            (delta.y, px(0.))
        } else {
            (delta.x, delta.y)
        };
        if dy != px(0.) {
            self.scroll_by(-dy);
        }
        if dx != px(0.) {
            self.scroll_x_by(-dx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Thumb top offset within the track and thumb height.
    fn thumb_geometry(&mut self) -> Option<(Pixels, Pixels)> {
        let end_top = self.end_top();
        let track = self.viewport.size.height;
        if end_top == 0 || track <= px(0.) {
            return None;
        }
        let shown = self
            .visible_end
            .min(self.file.len())
            .saturating_sub(self.top)
            .max(1);
        let ratio = (shown as f64 / self.file.len().max(1) as f64) as f32;
        let height = (track * ratio).max(px(MIN_THUMB_HEIGHT)).min(track);
        let fraction = (self.top as f64 / end_top as f64).min(1.) as f32;
        Some(((track - height) * fraction, height))
    }

    fn drag_thumb_to(&mut self, pointer_y: Pixels, grab: Pixels) {
        let Some((_, height)) = self.thumb_geometry() else {
            return;
        };
        let travel = (self.viewport.size.height - height).max(px(1.));
        let fraction = ((pointer_y - self.viewport.origin.y - grab) / travel).clamp(0., 1.) as f64;
        let end_top = self.end_top();
        self.set_top((end_top as f64 * fraction) as u64);
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let progress = self.index.progress();
        let index_text = match (&progress.error, progress.total_lines) {
            (Some(err), _) => format!("Indexing failed: {err}"),
            (None, Some(total)) => format!("{} lines", group_digits(total)),
            (None, None) => {
                let percent = progress.scanned as f64 * 100. / progress.len.max(1) as f64;
                format!("Indexing lines… {percent:.0}%")
            }
        };
        let position = match self.top_line {
            Some((offset, line)) if offset == self.top => {
                format!("Line {}", group_digits(line + 1))
            }
            _ => {
                let percent = self.top as f64 * 100. / self.file.len().max(1) as f64;
                format!("{percent:.1}%")
            }
        };

        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_3()
            .items_center()
            .bg(theme.muted.alpha(0.35))
            .border_b_1()
            .border_color(theme.border)
            .text_xs()
            .child(
                Icon::new(IconName::Info)
                    .small()
                    .text_color(theme.muted_foreground),
            )
            .child(div().flex_shrink_0().child(format!(
                "Large file · {} · {} · read-only",
                format_bytes(self.file.len()),
                self.file.encoding()
            )))
            .child(div().text_color(theme.muted_foreground).child(index_text))
            .child(div().text_color(theme.muted_foreground).child(position))
            .child(div().flex_1())
            .child(
                Button::new("large-file-find")
                    .small()
                    .ghost()
                    .icon(IconName::Search)
                    .tooltip("Find (⌘F)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_find(window, cx))),
            )
            .child(
                Button::new("large-file-goto")
                    .small()
                    .ghost()
                    .label("Go to Line")
                    .tooltip("Go to Line or Position (⌘L)")
                    .on_click(cx.listener(|this, _, window, cx| this.open_goto(window, cx))),
            )
    }

    fn render_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.find_open && !self.goto_open {
            return None;
        }
        let theme = cx.theme();
        let status: Option<SharedString> = match &self.search {
            Some(search) => {
                let scanned = search.progress.load(Ordering::Relaxed);
                let percent = (scanned as f64 * 100. / self.file.len().max(1) as f64).min(100.);
                Some(format!("Searching… {percent:.0}% (Esc to stop)").into())
            }
            None => self.message.clone(),
        };
        let mut bar = h_flex()
            .w_full()
            .px_2()
            .py_1()
            .gap_1()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .text_xs();
        if self.find_open {
            let match_case = self.match_case;
            bar = bar
                .child(
                    div()
                        .w(px(320.))
                        .child(Input::new(&self.find_input).small().cleanable(true)),
                )
                .child(
                    Button::new("large-file-find-case")
                        .small()
                        .icon(Icon::new(assets::IconName::CaseSensitive).small())
                        .tooltip("Match Case")
                        .when(match_case, |b| b.primary())
                        .when(!match_case, |b| b.ghost())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.match_case = !this.match_case;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("large-file-find-prev")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronUp)
                        .tooltip("Previous Match (⇧Enter)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.find(FindDirection::Backward, window, cx)
                        })),
                )
                .child(
                    Button::new("large-file-find-next")
                        .small()
                        .ghost()
                        .icon(IconName::ChevronDown)
                        .tooltip("Next Match (Enter)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.find(FindDirection::Forward, window, cx)
                        })),
                );
        } else {
            bar = bar.child(
                div()
                    .w(px(320.))
                    .child(Input::new(&self.goto_input).small()),
            );
        }
        Some(
            bar.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_2()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .children(status),
            )
            .child(
                Button::new("large-file-bar-close")
                    .small()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Close (Esc)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.cancel_search();
                        this.close_bars(window, cx);
                    })),
            )
            .into_any_element(),
        )
    }
}

impl Drop for LargeFileView {
    fn drop(&mut self) {
        self.index.cancel();
        self.cancel_search();
    }
}

impl Focusable for LargeFileView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for LargeFileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (mono, mono_size) = {
            let theme = cx.theme();
            (theme.mono_font_family.clone(), theme.mono_font_size)
        };
        self.row_height = px((f32::from(mono_size) * 1.6).round());
        let text_system = window.text_system();
        let font_id = text_system.resolve_font(&font(mono.clone()));
        self.char_width = text_system
            .em_advance(font_id, mono_size)
            .unwrap_or(mono_size * 0.6);

        let rows = self.layout_rows();
        let last_number = rows.iter().filter_map(|(_, n)| *n).max().unwrap_or(1);
        let digits = self
            .index
            .progress()
            .total_lines
            .unwrap_or(last_number)
            .to_string()
            .len()
            .max(4);
        self.gutter_width = self.char_width * digits as f32 + px(20.);

        let first_col = (self.scroll_x / self.char_width).floor() as usize;
        let max_cols = (self.text_width() / self.char_width).ceil() as usize + 2;
        let thumb = self.thumb_geometry();

        let theme = cx.theme();
        let fg = theme.foreground;
        let muted = theme.muted_foreground;
        let selected_bg = theme.list_active;
        let match_bg = theme.warning.alpha(0.45);
        let thumb_color = theme.scrollbar_thumb;
        let bg = theme.background;
        let gutter_width = self.gutter_width;
        let row_height = self.row_height;
        let char_width = self.char_width;
        let scroll_x = self.scroll_x;

        let mut widest = 0;
        let row_elements: Vec<AnyElement> = rows
            .iter()
            .enumerate()
            .map(|(ix, (row, number))| {
                let display = self.file.display_range(row);
                let text = self.file.decode(display.clone());
                let highlight = self.current_match.as_ref().and_then(|m| {
                    let start = m.start.max(display.start);
                    let end = m.end.min(display.end);
                    (start < end).then(|| {
                        let before = self.file.decode(display.start..start).chars().count();
                        before..before + self.file.decode(start..end).chars().count()
                    })
                });
                let layout = layout_row(&text, first_col, max_cols, highlight);
                widest = widest.max(layout.total_cols);
                let x = char_width * layout.first_col as f32 - scroll_x + px(TEXT_PADDING);
                let highlights = layout
                    .highlight
                    .map(|range| {
                        (
                            range,
                            HighlightStyle {
                                background_color: Some(match_bg),
                                ..Default::default()
                            },
                        )
                    })
                    .into_iter()
                    .collect::<Vec<_>>();
                let row_start = row.start;
                h_flex()
                    .id(("large-file-row", ix))
                    .w_full()
                    .h(row_height)
                    .flex_shrink_0()
                    .when(self.selected == Some(row_start), |r| r.bg(selected_bg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            this.selected = Some(row_start);
                            window.focus(&this.focus_handle, cx);
                            cx.notify();
                        }),
                    )
                    .child(
                        div()
                            .w(gutter_width)
                            .flex_shrink_0()
                            .h_full()
                            .pr_3()
                            .flex()
                            .items_center()
                            .justify_end()
                            .text_color(muted)
                            .children(number.map(|n| n.to_string())),
                    )
                    .child(
                        div().relative().flex_1().h_full().overflow_hidden().child(
                            div()
                                .absolute()
                                .top_0()
                                .left(x)
                                .h_full()
                                .flex()
                                .items_center()
                                .whitespace_nowrap()
                                .text_color(fg)
                                .child(StyledText::new(layout.text).with_highlights(highlights)),
                        ),
                    )
                    .into_any_element()
            })
            .collect();
        self.widest_cols = widest;

        let entity = cx.entity();
        let body = div()
            .id("large-file-body")
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .font_family(mono)
            .text_size(mono_size)
            .on_scroll(cx.listener(Self::on_scroll))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        entity.update(cx, |this, cx| {
                            if this.viewport != bounds {
                                this.viewport = bounds;
                                this.end_top = None;
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                v_flex()
                    .absolute()
                    .top(-self.scroll_y)
                    .left_0()
                    .right(px(SCROLLBAR_WIDTH))
                    .children(row_elements),
            )
            .child(
                div()
                    .id("large-file-scrollbar")
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(SCROLLBAR_WIDTH))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            let Some((top, height)) = this.thumb_geometry() else {
                                return;
                            };
                            let y = event.position.y - this.viewport.origin.y;
                            let grab = if y >= top && y <= top + height {
                                y - top
                            } else {
                                height / 2.
                            };
                            this.thumb_grab = Some(grab);
                            this.drag_thumb_to(event.position.y, grab);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .when_some(thumb, |track, (top, height)| {
                        track.child(
                            div()
                                .absolute()
                                .top(top)
                                .left(px(3.))
                                .w(px(SCROLLBAR_WIDTH - 6.))
                                .h(height)
                                .rounded_full()
                                .bg(thumb_color),
                        )
                    }),
            );

        v_flex()
            .id("large-file-view")
            .key_context("LargeFileView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .on_key_down(cx.listener(Self::on_key_down))
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && (this.find_open || this.goto_open) {
                    this.close_bars(window, cx);
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_action(
                cx.listener(|this, _: &input::Search, window, cx| this.open_find(window, cx)),
            )
            .on_action(cx.listener(|this, _: &input::Copy, _, cx| this.copy_selected_line(cx)))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if let Some(grab) = this.thumb_grab {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.drag_thumb_to(event.position.y, grab);
                    } else {
                        this.thumb_grab = None;
                    }
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.thumb_grab = None),
            )
            .child(self.render_header(cx))
            .children(self.render_bar(cx))
            .child(body)
    }
}

/// A row's visible slice after expanding tabs and control characters into display columns.
struct RowLayout {
    text: SharedString,
    /// Column where `text` starts.
    first_col: usize,
    total_cols: usize,
    /// Byte range of `text` to highlight.
    highlight: Option<Range<usize>>,
}

/// Lays out `text` from column `first_col`, at most `max_cols` wide. `highlight` is a char
/// range of `text`.
fn layout_row(
    text: &str,
    first_col: usize,
    max_cols: usize,
    highlight: Option<Range<usize>>,
) -> RowLayout {
    let window_end = first_col + max_cols;
    let mut out = String::new();
    let mut col = 0;
    let mut start_col = None;
    let mut highlight_bytes: (Option<usize>, Option<usize>) = (None, None);
    let mut chars = 0;
    for (ix, c) in text.chars().enumerate() {
        if let Some(h) = &highlight {
            if ix == h.start {
                highlight_bytes.0 = Some(out.len());
            }
            if ix == h.end {
                highlight_bytes.1 = Some(out.len());
            }
        }
        let width = char_columns(c, col);
        if col >= first_col && col < window_end {
            start_col.get_or_insert(col);
            if c == '\t' {
                out.extend(std::iter::repeat_n(' ', width));
            } else {
                out.push(display_char(c));
            }
        }
        col += width;
        chars = ix + 1;
    }
    let highlight = highlight.and_then(|h| {
        let start = highlight_bytes
            .0
            .or((h.start >= chars).then_some(out.len()))?;
        let end = highlight_bytes.1.unwrap_or(out.len());
        (start < end).then_some(start..end)
    });
    RowLayout {
        text: out.into(),
        first_col: start_col.unwrap_or(first_col),
        total_cols: col,
        highlight,
    }
}

fn display_width(text: &str) -> usize {
    text.chars().fold(0, |col, c| col + char_columns(c, col))
}

fn char_columns(c: char, col: usize) -> usize {
    match c {
        '\t' => TAB_WIDTH - col % TAB_WIDTH,
        c if is_wide(c) => 2,
        _ => 1,
    }
}

fn is_wide(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xA000..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD
    )
}

/// Control characters are shown as their Unicode control pictures (e.g. NUL as `␀`).
fn display_char(c: char) -> char {
    match c {
        '\0'..='\u{1F}' => char::from_u32(0x2400 + c as u32).unwrap_or('?'),
        '\u{7F}' => '\u{2421}',
        _ => c,
    }
}

fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{group_digits, layout_row};

    #[test]
    fn layout_row_windows_columns_and_maps_highlight() {
        let full = layout_row("a\tb中c", 0, 100, Some(2..4));
        assert_eq!(full.text.as_ref(), "a   b中c");
        assert_eq!(full.total_cols, 8);
        assert_eq!(&full.text[full.highlight.clone().unwrap()], "b中");

        let scrolled = layout_row("a\tb中c", 5, 2, Some(2..4));
        assert_eq!(scrolled.first_col, 5);
        assert_eq!(scrolled.text.as_ref(), "中");
        assert_eq!(scrolled.highlight, Some(0..3));

        let past_end = layout_row("abc", 0, 10, Some(1..3));
        assert_eq!(&past_end.text[past_end.highlight.unwrap()], "bc");
        assert_eq!(layout_row("a\0", 0, 10, None).text.as_ref(), "a\u{2400}");
    }

    #[test]
    fn group_digits_inserts_separators() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_000), "1,000");
        assert_eq!(group_digits(12_345_678), "12,345,678");
    }
}
