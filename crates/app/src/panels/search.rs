use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel, PanelControl, PanelEvent},
    h_flex,
    input::{Input, InputEvent, InputState},
    list::ListItem,
    scroll::Scrollbar,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use vinner_search::{
    CancelHandle, CaseSensitivity, FileMatches, LineMatch, SearchError, SearchQuery, SearchSummary,
    search,
};

use crate::git_state::split_repo_path;

/// Stable dock panel name used in `DockAreaState` persistence.
pub const SEARCH_PANEL_NAME: &str = "SearchPanel";

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(200);
const RESULT_ROW_HEIGHT: Rems = rems(1.625);
const TAB_WIDTH: usize = 4;

/// Events emitted by [`SearchPanel`] toward `WorkspaceView`.
pub enum SearchPanelEvent {
    OpenMatch {
        path: PathBuf,
        /// 1-based line number in the file.
        line_number: u64,
        /// 0-based UTF-8 byte start column within the untrimmed line.
        byte_start: usize,
        /// 0-based UTF-8 byte end column within the untrimmed line.
        byte_end: usize,
    },
}

#[derive(Clone, Copy)]
enum SearchRow {
    FileHeader { file_ix: usize, collapsed: bool },
    MatchLine { file_ix: usize, match_ix: usize },
}

enum StreamMessage {
    File(FileMatches),
    Done(Result<SearchSummary, SearchError>),
}

struct SearchInputs {
    query_input: Entity<InputState>,
    include_input: Entity<InputState>,
    exclude_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

/// Left-dock Global Workspace Search panel (`Cmd+Shift+F`).
///
/// Features regex / match-case / whole-word toggles, include/exclude glob filters,
/// 200 ms debounce, cooperative cancellation via [`CancelHandle`], streamed per-file
/// grouped results, match highlighting with `…` trimmed-line indicators, inline regex/glob
/// error display, and a virtualized list for large result sets.
pub struct SearchPanel {
    workspace_root: Option<PathBuf>,
    /// Lazily constructed on first render/focus so startup without opening Search
    /// allocates zero InputState entities.
    inputs: Option<SearchInputs>,

    is_regex: bool,
    case_sensitive: bool,
    whole_word: bool,
    show_filters: bool,

    active_cancel: Option<CancelHandle>,
    debounce_task: Option<Task<()>>,
    search_task: Option<Task<()>>,
    search_gen: u64,

    searching: bool,
    has_searched: bool,
    error: Option<String>,
    files: Vec<FileMatches>,
    collapsed_files: HashSet<String>,
    rows: Vec<SearchRow>,
    summary: SearchSummary,
    streamed_match_count: usize,

    selected_ix: Option<usize>,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
}

impl EventEmitter<PanelEvent> for SearchPanel {}
impl EventEmitter<SearchPanelEvent> for SearchPanel {}

impl Drop for SearchPanel {
    fn drop(&mut self) {
        if let Some(cancel) = self.active_cancel.take() {
            cancel.cancel();
        }
    }
}

impl SearchPanel {
    pub fn new(workspace_root: Option<PathBuf>, cx: &mut Context<Self>) -> Self {
        Self {
            workspace_root,
            inputs: None,
            is_regex: false,
            case_sensitive: false,
            whole_word: false,
            show_filters: true,
            active_cancel: None,
            debounce_task: None,
            search_task: None,
            search_gen: 0,
            searching: false,
            has_searched: false,
            error: None,
            files: Vec::new(),
            collapsed_files: HashSet::new(),
            rows: Vec::new(),
            summary: SearchSummary::default(),
            streamed_match_count: 0,
            selected_ix: None,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
        }
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) -> &SearchInputs {
        if self.inputs.is_none() {
            let query_input =
                cx.new(|cx| InputState::new(window, cx).placeholder("Search in files…"));
            let include_input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Include globs (e.g. *.rs, src/**)")
            });
            let exclude_input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("Exclude globs (e.g. *.lock, dist/**)")
            });

            let q_sub = cx.subscribe_in(
                &query_input,
                window,
                |this, _input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => this.schedule_debounced_search(cx),
                    InputEvent::PressEnter { .. } => this.run_search_now(cx),
                    _ => {}
                },
            );
            let inc_sub = cx.subscribe_in(
                &include_input,
                window,
                |this, _input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => this.schedule_debounced_search(cx),
                    InputEvent::PressEnter { .. } => this.run_search_now(cx),
                    _ => {}
                },
            );
            let exc_sub = cx.subscribe_in(
                &exclude_input,
                window,
                |this, _input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => this.schedule_debounced_search(cx),
                    InputEvent::PressEnter { .. } => this.run_search_now(cx),
                    _ => {}
                },
            );

            self.inputs = Some(SearchInputs {
                query_input,
                include_input,
                exclude_input,
                _subscriptions: vec![q_sub, inc_sub, exc_sub],
            });
        }
        self.inputs.as_ref().expect("search inputs initialized")
    }

    pub fn focus_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query_input = self.ensure_inputs(window, cx).query_input.clone();
        query_input.update(cx, |state, cx| state.focus(window, cx));
    }

    /// Sets the query text and launches a search immediately (used by `--search` CLI flag).
    pub fn set_query_and_search(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query_input = self.ensure_inputs(window, cx).query_input.clone();
        query_input.update(cx, |state, cx| state.set_value(query, window, cx));
        self.run_search_now(cx);
    }

    pub fn set_root(&mut self, new_root: Option<PathBuf>, cx: &mut Context<Self>) {
        self.cancel_active_search();
        self.workspace_root = new_root;
        self.files = Vec::new();
        self.collapsed_files = HashSet::new();
        self.rows = Vec::new();
        self.summary = SearchSummary::default();
        self.streamed_match_count = 0;
        self.error = None;
        self.has_searched = false;
        self.selected_ix = None;
        let has_query = self
            .inputs
            .as_ref()
            .is_some_and(|i| !i.query_input.read(cx).value().is_empty());
        if self.workspace_root.is_some() && has_query {
            self.run_search_now(cx);
        } else if self.inputs.is_some() {
            cx.notify();
        }
    }

    fn cancel_active_search(&mut self) {
        self.debounce_task = None;
        if let Some(cancel) = self.active_cancel.take() {
            cancel.cancel();
        }
        self.search_task = None;
        self.searching = false;
    }

    fn schedule_debounced_search(&mut self, cx: &mut Context<Self>) {
        self.cancel_active_search();
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;

        let is_empty = self
            .inputs
            .as_ref()
            .is_none_or(|i| i.query_input.read(cx).value().is_empty());
        if is_empty {
            self.files = Vec::new();
            self.rows = Vec::new();
            self.collapsed_files = HashSet::new();
            self.summary = SearchSummary::default();
            self.streamed_match_count = 0;
            self.error = None;
            self.has_searched = false;
            self.selected_ix = None;
            cx.notify();
            return;
        }

        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != generation {
                    return;
                }
                this.debounce_task = None;
                this.run_search_now(cx);
            });
        }));
        cx.notify();
    }

    fn run_search_now(&mut self, cx: &mut Context<Self>) {
        self.cancel_active_search();
        self.search_gen = self.search_gen.wrapping_add(1);
        let generation = self.search_gen;

        let Some(inputs) = self.inputs.as_ref() else {
            return;
        };
        let pattern = inputs.query_input.read(cx).value().to_string();
        if pattern.is_empty() {
            self.files = Vec::new();
            self.rows = Vec::new();
            self.collapsed_files = HashSet::new();
            self.summary = SearchSummary::default();
            self.streamed_match_count = 0;
            self.error = None;
            self.has_searched = false;
            self.selected_ix = None;
            cx.notify();
            return;
        }

        let Some(root) = self.workspace_root.clone() else {
            self.error = Some("Open a folder to search files".to_string());
            cx.notify();
            return;
        };

        let include_globs = parse_glob_list(inputs.include_input.read(cx).value().as_ref());
        let exclude_globs = parse_glob_list(inputs.exclude_input.read(cx).value().as_ref());

        let query = SearchQuery::new(pattern)
            .regex(self.is_regex)
            .case_sensitivity(if self.case_sensitive {
                CaseSensitivity::Sensitive
            } else {
                CaseSensitivity::Insensitive
            })
            .whole_word(self.whole_word)
            .include_globs(include_globs)
            .exclude_globs(exclude_globs);

        let cancel = CancelHandle::new();
        self.active_cancel = Some(cancel.clone());
        self.searching = true;
        self.has_searched = true;
        self.error = None;
        self.files.clear();
        self.collapsed_files.clear();
        self.rows.clear();
        self.summary = SearchSummary::default();
        self.streamed_match_count = 0;
        self.selected_ix = None;
        cx.notify();

        let (tx, rx) = async_channel::bounded::<StreamMessage>(128);
        let cancel_bg = cancel.clone();

        // Spawn the parallel ripgrep search on the background pool.
        cx.background_spawn(async move {
            let tx_file = tx.clone();
            let cancel_cb = cancel_bg.clone();
            let outcome = search(&root, &query, Some(&cancel_bg), move |fm| {
                if tx_file.send_blocking(StreamMessage::File(fm)).is_err() {
                    cancel_cb.cancel();
                }
            });
            let _ = tx.send_blocking(StreamMessage::Done(outcome));
        })
        .detach();

        // Drain streamed FileMatches in batches on the UI thread to avoid repaint storms.
        self.search_task = Some(cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                let mut batch = vec![first];
                while batch.len() < 32 {
                    match rx.try_recv() {
                        Ok(msg) => batch.push(msg),
                        Err(_) => break,
                    }
                }

                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.search_gen != generation {
                            return false;
                        }
                        let mut finished = false;
                        for msg in batch {
                            match msg {
                                StreamMessage::File(fm) => {
                                    this.streamed_match_count += fm.matches.len();
                                    this.files.push(fm);
                                }
                                StreamMessage::Done(res) => {
                                    this.searching = false;
                                    this.active_cancel = None;
                                    finished = true;
                                    match res {
                                        Ok(summary) => {
                                            this.summary = summary;
                                            this.error = None;
                                            // Deterministic sort by rel_path once finished.
                                            this.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
                                        }
                                        Err(err) => {
                                            this.error = Some(format_search_error(&err));
                                        }
                                    }
                                }
                            }
                        }
                        this.rebuild_rows();
                        cx.notify();
                        !finished
                    })
                    .unwrap_or(false);

                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        for (file_ix, fm) in self.files.iter().enumerate() {
            let collapsed = self.collapsed_files.contains(&fm.rel_path);
            self.rows.push(SearchRow::FileHeader { file_ix, collapsed });
            if !collapsed {
                for match_ix in 0..fm.matches.len() {
                    self.rows.push(SearchRow::MatchLine { file_ix, match_ix });
                }
            }
        }
        if let Some(sel) = self.selected_ix
            && sel >= self.rows.len()
        {
            self.selected_ix = None;
        }
    }

    fn toggle_file_collapsed(&mut self, file_ix: usize, cx: &mut Context<Self>) {
        let Some(fm) = self.files.get(file_ix) else {
            return;
        };
        if !self.collapsed_files.remove(&fm.rel_path) {
            self.collapsed_files.insert(fm.rel_path.clone());
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn toggle_collapse_all(&mut self, cx: &mut Context<Self>) {
        if self.collapsed_files.len() == self.files.len() && !self.files.is_empty() {
            self.collapsed_files.clear();
        } else {
            self.collapsed_files = self.files.iter().map(|f| f.rel_path.clone()).collect();
        }
        self.rebuild_rows();
        cx.notify();
    }

    fn emit_open_match(&mut self, row_ix: usize, file_ix: usize, match_ix: usize, cx: &mut Context<Self>) {
        let Some(fm) = self.files.get(file_ix) else {
            return;
        };
        let Some(lm) = fm.matches.get(match_ix) else {
            return;
        };
        self.selected_ix = Some(row_ix);
        let (byte_start, byte_end) = match lm.match_ranges.first() {
            Some(r) => (lm.byte_offset + r.start, lm.byte_offset + r.end),
            None => (lm.byte_offset, lm.byte_offset),
        };
        cx.emit(SearchPanelEvent::OpenMatch {
            path: fm.path.clone(),
            line_number: lm.line_number,
            byte_start,
            byte_end,
        });
        cx.notify();
    }
}

impl Focusable for SearchPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for SearchPanel {
    fn panel_name(&self) -> &'static str {
        SEARCH_PANEL_NAME
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn zoomable(&self, _cx: &App) -> bool {
        false
    }
}

impl Panel for SearchPanel {
    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some("Search".into())
    }

    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .items_center()
            .gap_1p5()
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .child(Icon::new(IconName::Search).small())
            .child("Search")
    }

    fn toolbar_buttons(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Vec<Button>> {
        let view = cx.entity().downgrade();
        let view_collapse = view.clone();
        let view_clear = view;
        Some(vec![
            Button::new("search-toolbar-collapse")
                .icon(IconName::ChevronsUpDown)
                .tooltip("Collapse / Expand All")
                .on_click(move |_, _, cx| {
                    let _ = view_collapse.update(cx, |this, cx| this.toggle_collapse_all(cx));
                }),
            Button::new("search-toolbar-clear")
                .icon(IconName::Close)
                .tooltip("Clear Search")
                .on_click(move |_, window, cx| {
                    let _ = view_clear.update(cx, |this, cx| {
                        if let Some(inputs) = &this.inputs {
                            inputs
                                .query_input
                                .update(cx, |state, cx| state.set_value("", window, cx));
                        }
                        this.cancel_active_search();
                        this.files = Vec::new();
                        this.rows = Vec::new();
                        this.collapsed_files = HashSet::new();
                        this.error = None;
                        this.has_searched = false;
                        this.summary = SearchSummary::default();
                        this.streamed_match_count = 0;
                        cx.notify();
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

impl Render for SearchPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (query_input, include_input, exclude_input) = {
            let inputs = self.ensure_inputs(window, cx);
            (
                inputs.query_input.clone(),
                inputs.include_input.clone(),
                inputs.exclude_input.clone(),
            )
        };
        let theme = cx.theme();
        let sidebar_bg = theme.sidebar;
        let sidebar_fg = theme.sidebar_foreground;
        let muted_fg = theme.muted_foreground;
        let border_color = theme.sidebar_border;
        let danger = theme.danger;

        let is_regex = self.is_regex;
        let case_sensitive = self.case_sensitive;
        let whole_word = self.whole_word;
        let show_filters = self.show_filters;

        let controls = v_flex()
            .w_full()
            .p_2()
            .gap_1p5()
            .border_b_1()
            .border_color(border_color)
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&query_input).small().cleanable(true)),
                    )
                    .child(
                        Button::new("search-toggle-filters")
                            .small()
                            .icon(IconName::Ellipsis)
                            .tooltip("Toggle Include / Exclude Glob Filters")
                            .when(show_filters, |b| b.primary())
                            .when(!show_filters, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.show_filters = !this.show_filters;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("search-opt-case")
                            .small()
                            .icon(Icon::new(assets::IconName::CaseSensitive).small())
                            .label("Case")
                            .tooltip("Match Case")
                            .when(case_sensitive, |b| b.primary())
                            .when(!case_sensitive, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.case_sensitive = !this.case_sensitive;
                                this.run_search_now(cx);
                            })),
                    )
                    .child(
                        Button::new("search-opt-word")
                            .small()
                            .icon(Icon::new(assets::IconName::WholeWord).small())
                            .label("Word")
                            .tooltip("Match Whole Word")
                            .when(whole_word, |b| b.primary())
                            .when(!whole_word, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.whole_word = !this.whole_word;
                                this.run_search_now(cx);
                            })),
                    )
                    .child(
                        Button::new("search-opt-regex")
                            .small()
                            .icon(Icon::new(assets::IconName::Regex).small())
                            .label("Regex")
                            .tooltip("Use Regular Expression")
                            .when(is_regex, |b| b.primary())
                            .when(!is_regex, |b| b.ghost())
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.is_regex = !this.is_regex;
                                this.run_search_now(cx);
                            })),
                    ),
            )
            .when(show_filters, |col| {
                col.child(Input::new(&include_input).small().cleanable(true))
                    .child(Input::new(&exclude_input).small().cleanable(true))
            })
            .when_some(self.error.clone(), |col, err_msg| {
                col.child(
                    h_flex()
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_1p5()
                        .items_start()
                        .rounded(theme.radius)
                        .bg(danger.alpha(0.14))
                        .border_1()
                        .border_color(danger.alpha(0.45))
                        .text_xs()
                        .text_color(danger)
                        .child(Icon::new(IconName::CircleX).small())
                        .child(div().flex_1().min_w_0().whitespace_normal().child(err_msg)),
                )
            });

        let summary_bar = if self.searching {
            Some(
                h_flex()
                    .h(px(30.))
                    .w_full()
                    .px_2()
                    .items_center()
                    .justify_between()
                    .gap_1()
                    .border_b_1()
                    .border_color(border_color)
                    .text_xs()
                    .text_color(muted_fg)
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .truncate()
                            .child(Icon::new(IconName::LoaderCircle).small())
                            .child(format!(
                                "Searching… {} matches in {} files",
                                self.streamed_match_count,
                                self.files.len()
                            )),
                    )
                    .child(
                        Button::new("search-cancel-btn")
                            .small()
                            .ghost()
                            .label("Stop")
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.cancel_active_search();
                                cx.notify();
                            })),
                    ),
            )
        } else if self.has_searched && self.error.is_none() {
            let truncated_suffix = if self.summary.truncated {
                " (truncated)"
            } else {
                ""
            };
            let label = format!(
                "{} {} in {} {}{}",
                self.summary.total_matches,
                if self.summary.total_matches == 1 {
                    "match"
                } else {
                    "matches"
                },
                self.summary.matched_files,
                if self.summary.matched_files == 1 {
                    "file"
                } else {
                    "files"
                },
                truncated_suffix,
            );
            Some(
                h_flex()
                    .h(px(30.))
                    .w_full()
                    .px_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(border_color)
                    .text_xs()
                    .text_color(muted_fg)
                    .child(div().truncate().child(label)),
            )
        } else {
            None
        };

        let row_count = self.rows.len();
        let selected_ix = self.selected_ix;
        let view_handle = cx.entity().clone();

        let results_area: AnyElement = if self.workspace_root.is_none() {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_1p5()
                .px_4()
                .child(Icon::new(IconName::Search).large().text_color(muted_fg))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .text_center()
                        .child("Open a folder to search across files."),
                )
                .into_any_element()
        } else if !self.has_searched {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_1p5()
                .px_4()
                .child(Icon::new(IconName::Search).large().text_color(muted_fg))
                .child(
                    div()
                        .text_xs()
                        .text_color(muted_fg)
                        .text_center()
                        .child("Type to search across the workspace."),
                )
                .into_any_element()
        } else if row_count == 0 && !self.searching && self.error.is_none() {
            v_flex()
                .flex_1()
                .min_h_0()
                .w_full()
                .items_center()
                .justify_center()
                .gap_1p5()
                .px_4()
                .child(div().text_xs().text_color(muted_fg).child("No results found"))
                .into_any_element()
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    uniform_list(
                        "global-search-results",
                        row_count,
                        move |range, _window, cx| {
                            let panel = view_handle.read(cx);
                            let theme = cx.theme();
                            let fg = theme.foreground;
                            let muted = theme.muted_foreground;
                            let primary = theme.primary;
                            let match_bg = theme.warning.alpha(if theme.is_dark() { 0.30 } else { 0.35 });
                            let mono = theme.mono_font_family.clone();

                            range
                                .map(|ix| {
                                    let is_selected = selected_ix == Some(ix);
                                    let view_click = view_handle.clone();

                                    match panel.rows[ix] {
                                        SearchRow::FileHeader { file_ix, collapsed } => {
                                            let fm = &panel.files[file_ix];
                                            let (name, parent) = split_repo_path(&fm.rel_path);
                                            let count_badge = if fm.truncated {
                                                format!("{}+", fm.matches.len())
                                            } else {
                                                format!("{}", fm.matches.len())
                                            };

                                            h_flex()
                                                .id(("search-file-hdr", ix))
                                                .w_full()
                                                .h(RESULT_ROW_HEIGHT)
                                                .pl_2()
                                                .pr_4()
                                                .items_center()
                                                .justify_between()
                                                .gap_1()
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.list_hover))
                                                .on_click(move |_, _window, cx| {
                                                    view_click.update(cx, |this, cx| {
                                                        this.toggle_file_collapsed(file_ix, cx);
                                                    });
                                                })
                                                .child(
                                                    h_flex()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .items_center()
                                                        .gap_1()
                                                        .overflow_hidden()
                                                        .child(
                                                            Icon::new(if collapsed {
                                                                IconName::ChevronRight
                                                            } else {
                                                                IconName::ChevronDown
                                                            })
                                                            .small()
                                                            .text_color(muted),
                                                        )
                                                        .child(
                                                            crate::file_icons::render_file_icon(
                                                                std::path::Path::new(&fm.rel_path),
                                                                px(15.),
                                                                primary,
                                                            ),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_shrink_0()
                                                                .text_sm()
                                                                .font_weight(FontWeight::MEDIUM)
                                                                .child(name.to_string()),
                                                        )
                                                        .when_some(parent, |r, dir| {
                                                            r.child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w_0()
                                                                    .truncate()
                                                                    .text_xs()
                                                                    .text_color(muted)
                                                                    .child(dir.to_string()),
                                                            )
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px_1p5()
                                                        .rounded(px(8.))
                                                        .bg(theme.muted)
                                                        .text_xs()
                                                        .text_color(muted)
                                                        .child(count_badge),
                                                )
                                                .into_any_element()
                                        }
                                        SearchRow::MatchLine { file_ix, match_ix } => {
                                            let lm = &panel.files[file_ix].matches[match_ix];
                                            let snippet = render_match_snippet(lm, match_bg, fg);
                                            let line_no_str = format!("{}", lm.line_number);

                                            ListItem::new(ix)
                                                .w_full()
                                                .h(RESULT_ROW_HEIGHT)
                                                .selected(is_selected)
                                                .pl(px(22.))
                                                .pr_4()
                                                .on_click(move |_, _window, cx| {
                                                    view_click.update(cx, |this, cx| {
                                                        this.emit_open_match(
                                                            ix, file_ix, match_ix, cx,
                                                        );
                                                    });
                                                })
                                                .child(
                                                    h_flex()
                                                        .w_full()
                                                        .items_center()
                                                        .gap_2()
                                                        .overflow_hidden()
                                                        .child(
                                                            div()
                                                                .w(px(34.))
                                                                .flex_shrink_0()
                                                                .text_right()
                                                                .font_family(mono.clone())
                                                                .text_xs()
                                                                .text_color(muted)
                                                                .child(line_no_str),
                                                        )
                                                        .child(
                                                            div()
                                                                .flex_1()
                                                                .min_w_0()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .font_family(mono.clone())
                                                                .text_sm()
                                                                .text_color(fg)
                                                                .child(snippet),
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

        v_flex()
            .id("vinner-search-panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(sidebar_bg)
            .text_color(sidebar_fg)
            .child(controls)
            .children(summary_bar)
            .child(results_area)
    }
}

fn parse_glob_list(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn format_search_error(err: &SearchError) -> String {
    match err {
        SearchError::InvalidRegex { message, .. } => format!("Invalid regex: {message}"),
        SearchError::InvalidGlob { pattern, message } => {
            format!("Invalid glob \"{pattern}\": {message}")
        }
        other => other.to_string(),
    }
}

/// Builds a highlighted [`StyledText`] snippet for a [`LineMatch`], adding `…` markers
/// for trimmed start/end and expanding tabs while keeping all UTF-8 byte highlight ranges valid.
pub(crate) fn render_match_snippet(
    line_match: &LineMatch,
    match_bg: Hsla,
    match_fg: Hsla,
) -> StyledText {
    let (display, ranges) = build_snippet_text_and_ranges(line_match);
    if ranges.is_empty() {
        return StyledText::new(display);
    }
    let style = HighlightStyle {
        color: Some(match_fg),
        background_color: Some(match_bg),
        font_weight: Some(FontWeight::SEMIBOLD),
        ..Default::default()
    };
    let highlights: Vec<(Range<usize>, HighlightStyle)> =
        ranges.into_iter().map(|r| (r, style)).collect();
    StyledText::new(display).with_highlights(highlights)
}

/// Maximum leading characters kept before the first match in sidebar search previews
/// so highlighted matches stay visible inside the narrow left dock.
const MAX_LEADING_CONTEXT_CHARS: usize = 12;

pub(crate) fn build_snippet_text_and_ranges(line_match: &LineMatch) -> (String, Vec<Range<usize>>) {
    let (expanded, remapped) = crate::views::diff_view::expand_tabs_with_ranges(
        &line_match.line_text,
        &line_match.match_ranges,
        TAB_WIDTH,
    );

    // Trim leading whitespace or long leading context before the first match so
    // the highlighted match itself is visible inside the narrow sidebar row.
    let mut slice_start = 0usize;
    let mut trimmed_start = line_match.trimmed_start;
    if let Some(first_match) = remapped.first() {
        let before = &expanded[..first_match.start.min(expanded.len())];
        let char_count = before.chars().count();
        if char_count > MAX_LEADING_CONTEXT_CHARS {
            let skip_chars = char_count - MAX_LEADING_CONTEXT_CHARS;
            if let Some((byte_idx, _)) = before.char_indices().nth(skip_chars) {
                slice_start = byte_idx;
                trimmed_start = true;
            }
        } else if !trimmed_start {
            // Strip pure leading indentation spaces when the line isn't already trimmed.
            let stripped = expanded.trim_start_matches(' ');
            let lead_spaces = expanded.len() - stripped.len();
            if lead_spaces > 0 && lead_spaces <= first_match.start {
                slice_start = lead_spaces;
            }
        }
    }

    let visible = &expanded[slice_start..];
    let prefix = if trimmed_start { "…" } else { "" };
    let suffix = if line_match.trimmed_end { "…" } else { "" };
    let prefix_bytes = prefix.len();

    let mut out = String::with_capacity(prefix_bytes + visible.len() + suffix.len());
    out.push_str(prefix);
    out.push_str(visible);
    out.push_str(suffix);

    let shifted = remapped
        .into_iter()
        .filter_map(|r| {
            if r.end <= slice_start {
                return None;
            }
            let s = r.start.saturating_sub(slice_start) + prefix_bytes;
            let e = r.end.saturating_sub(slice_start) + prefix_bytes;
            (s < e && e <= prefix_bytes + visible.len()).then_some(s..e)
        })
        .collect();

    (out, shifted)
}

#[cfg(test)]
mod tests {
    use super::{build_snippet_text_and_ranges, parse_glob_list};
    use vinner_search::LineMatch;

    #[test]
    fn parses_comma_and_semicolon_globs() {
        assert_eq!(
            parse_glob_list(" *.rs , src/**/*.toml ; !test "),
            vec!["*.rs", "src/**/*.toml", "!test"]
        );
        assert!(parse_glob_list("   , ; ").is_empty());
    }

    #[test]
    fn builds_trimmed_cjk_snippet_with_valid_utf8_highlight_ranges() {
        let text = "\t配置项：极简编辑器搜索编辑器测试";
        let start1 = text.find("编辑器").unwrap();
        let end1 = start1 + "编辑器".len();
        let start2 = text.rfind("编辑器").unwrap();
        let end2 = start2 + "编辑器".len();
        let lm = LineMatch {
            line_number: 42,
            line_text: text.to_string(),
            match_ranges: vec![start1..end1, start2..end2],
            byte_offset: 12,
            trimmed_start: true,
            trimmed_end: true,
        };

        let (display, ranges) = build_snippet_text_and_ranges(&lm);
        assert!(display.starts_with('…'));
        assert!(display.ends_with('…'));
        assert_eq!(ranges.len(), 2);
        assert_eq!(&display[ranges[0].clone()], "编辑器");
        assert_eq!(&display[ranges[1].clone()], "编辑器");

        // Long leading prefix before match trims leading context so match stays visible.
        let long_line = format!("{} 极简编辑器尾注", "prefix_".repeat(12));
        let m_start = long_line.find("极简编辑器").unwrap();
        let m_end = m_start + "极简编辑器".len();
        let lm_long = LineMatch {
            line_number: 4,
            line_text: long_line,
            match_ranges: vec![m_start..m_end, m_end..(m_end + "尾注".len())],
            byte_offset: 0,
            trimmed_start: false,
            trimmed_end: false,
        };
        let (long_disp, long_ranges) = build_snippet_text_and_ranges(&lm_long);
        assert!(long_disp.starts_with('…'));
        assert!(long_ranges[0].start < 24);
        assert_eq!(&long_disp[long_ranges[0].clone()], "极简编辑器");
    }
}
