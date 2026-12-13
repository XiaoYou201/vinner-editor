//! App-wide registry of workspace windows. Opens new windows, finds the window already
//! showing a folder, cycles between windows, quits with unsaved-edit handling across all of
//! them, and owns the shared session file (one entry per window).

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::*;
use vinner_core::{Session, Settings, WindowSession, session::DEFAULT_MAX_RECENT_ROOTS};

use crate::workspace_view::{
    CloseIntent, LaunchConfig, WorkspaceView, open_unsaved_changes_dialog, window_options,
};

const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_millis(1500);
const DEFAULT_WINDOW_SIZE: Size<Pixels> = Size {
    width: px(1280.),
    height: px(800.),
};
/// Single-file windows are smaller: their display buffers grow with the window area.
const SINGLE_FILE_WINDOW_SIZE: Size<Pixels> = Size {
    width: px(900.),
    height: px(640.),
};
/// New windows open this far right of and below the active one.
const CASCADE_OFFSET: Pixels = px(28.);
/// How long quitting waits for in-flight saves before re-checking for unsaved edits.
const QUIT_SAVE_WAIT: Duration = Duration::from_secs(3);

struct Entry {
    window: AnyWindowHandle,
    view: WeakEntity<WorkspaceView>,
    root: Option<PathBuf>,
    single_file: Option<PathBuf>,
    /// Last known window frame, saved with the session and used to cascade new windows.
    frame: Bounds<Pixels>,
    /// Activation order; the highest is the most recently active window.
    activated_at: u64,
}

pub struct Workspaces {
    entries: Vec<Entry>,
    recent_roots: Vec<PathBuf>,
    /// Project windows of the previous session that this run has not reopened (it was
    /// launched to edit a single file); kept in the saved session so they come back later.
    preserved: Vec<WindowSession>,
    preserved_last_root: Option<PathBuf>,
    /// Settings for windows opened from outside a window (Finder, the terminal).
    settings: Settings,
    persist: bool,
    clock: u64,
    save_task: Option<Task<()>>,
}

impl Global for Workspaces {}

impl Workspaces {
    pub fn init(session: &Session, settings: Settings, persist: bool, cx: &mut App) {
        cx.set_global(Self {
            entries: Vec::new(),
            recent_roots: session.recent_roots.clone(),
            preserved: Vec::new(),
            preserved_last_root: None,
            settings,
            persist,
            clock: 0,
            save_task: None,
        });
        cx.on_app_quit(|cx| {
            let snapshot = cx.global::<Self>().persist.then(|| Self::snapshot(cx));
            async move {
                if let Some(session) = snapshot
                    && let Err(err) = session.save()
                {
                    tracing::warn!(error = %err, "failed to save session on quit");
                }
            }
        })
        .detach();
    }

    /// Opens a workspace window at `bounds`, or cascaded from the active window.
    pub fn open_window(
        config: LaunchConfig,
        bounds: Option<Bounds<Pixels>>,
        cx: &mut App,
    ) -> Option<AnyWindowHandle> {
        let root = config.root_dir.clone();
        let single_file = config.single_file.clone();
        let size = if single_file.is_some() {
            SINGLE_FILE_WINDOW_SIZE
        } else {
            DEFAULT_WINDOW_SIZE
        };
        let bounds = bounds
            .filter(|b| on_screen(b, cx))
            .or_else(|| Self::cascaded_bounds(size, cx))
            .unwrap_or_else(|| Bounds::centered(None, size, cx));
        let options = window_options(config.window_title(), bounds);
        match gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| WorkspaceView::new(config, window, cx))
        }) {
            Ok((window, view)) => {
                let this = cx.global_mut::<Self>();
                this.clock += 1;
                let activated_at = this.clock;
                this.entries.push(Entry {
                    window,
                    view: view.downgrade(),
                    root: root.clone(),
                    single_file,
                    frame: bounds,
                    activated_at,
                });
                if let Some(root) = root {
                    Self::record_root(window, &root, cx);
                }
                Some(window)
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to open workspace window");
                None
            }
        }
    }

    /// Keeps the previous session's project windows in the saved session without opening
    /// them, for a run that was started to edit single files.
    pub fn preserve_session_windows(session: &Session, cx: &mut App) {
        let this = cx.global_mut::<Self>();
        this.preserved = session.restorable_windows();
        this.preserved_last_root = session.last_root.clone();
    }

    pub fn settings(cx: &App) -> Settings {
        cx.global::<Self>().settings.clone()
    }

    /// Opens paths handed over by Finder or a terminal launch: folders as project windows,
    /// files in the project window that contains them or else in a single-file window.
    pub fn open_paths(paths: Vec<PathBuf>, cx: &mut App) {
        cx.activate(true);
        if paths.is_empty() {
            match Self::most_recent_window(cx) {
                Some(window) => Self::activate(window, cx),
                None => Self::open_new_window(None, Self::settings(cx), cx),
            }
            return;
        }
        for path in paths {
            let path = path.canonicalize().unwrap_or(path);
            if path.is_dir() {
                match Self::window_for_root(&path, cx) {
                    Some(window) => Self::activate(window, cx),
                    None => Self::open_new_window(Some(path), Self::settings(cx), cx),
                }
            } else {
                Self::open_file(path, cx);
            }
        }
    }

    fn open_file(path: PathBuf, cx: &mut App) {
        let this = cx.global::<Self>();
        let single = this
            .entries
            .iter()
            .find(|e| e.single_file.as_deref() == Some(path.as_path()) && e.view.upgrade().is_some())
            .map(|e| e.window);
        let project = this
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .filter_map(|e| Some((e, e.root.as_deref()?)))
            .filter(|(_, root)| path.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
            .map(|(e, _)| (e.window, e.view.clone()));
        if let Some(window) = single {
            Self::activate(window, cx);
        } else if let Some((window, view)) = project {
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| {
                    window.activate_window();
                    let _ = view.update(cx, |this, cx| this.open_file_in_tab(path, window, cx));
                });
            });
        } else {
            let config = LaunchConfig::single_file(path, Self::settings(cx));
            Self::open_window(config, None, cx);
        }
    }

    fn most_recent_window(cx: &App) -> Option<AnyWindowHandle> {
        cx.global::<Self>()
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .max_by_key(|e| e.activated_at)
            .map(|e| e.window)
    }

    /// Opens `root` (or an empty workspace) in a new window with `settings`.
    pub fn open_new_window(root: Option<PathBuf>, settings: Settings, cx: &mut App) {
        let restore = root.as_deref().and_then(|root| {
            Session::load()
                .ok()
                .and_then(|session| session.window_for_root(root))
        });
        Self::open_window(LaunchConfig::new_window(root, settings, restore), None, cx);
    }

    /// Records that `window` now shows `root` and moves it to the front of recent projects.
    pub fn record_root(window: AnyWindowHandle, root: &Path, cx: &mut App) {
        let this = cx.global_mut::<Self>();
        if let Some(entry) = this.entries.iter_mut().find(|e| e.window == window) {
            entry.root = Some(root.to_path_buf());
        }
        this.recent_roots.retain(|p| p != root);
        this.recent_roots.insert(0, root.to_path_buf());
        this.recent_roots.truncate(DEFAULT_MAX_RECENT_ROOTS);
        Self::schedule_save(cx);
    }

    pub fn recent_roots(cx: &App) -> Vec<PathBuf> {
        cx.global::<Self>().recent_roots.clone()
    }

    pub fn window_count(cx: &App) -> usize {
        cx.global::<Self>()
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .count()
    }

    /// Whether any open window shows a folder (rather than a single file or nothing).
    pub fn has_project_window(cx: &App) -> bool {
        cx.global::<Self>()
            .entries
            .iter()
            .any(|e| e.root.is_some() && e.view.upgrade().is_some())
    }

    /// The window currently showing `root`.
    pub fn window_for_root(root: &Path, cx: &App) -> Option<AnyWindowHandle> {
        cx.global::<Self>()
            .entries
            .iter()
            .find(|e| e.root.as_deref() == Some(root) && e.view.upgrade().is_some())
            .map(|e| e.window)
    }

    pub fn note_frame(window: AnyWindowHandle, frame: Bounds<Pixels>, cx: &mut App) {
        if let Some(entry) = cx
            .global_mut::<Self>()
            .entries
            .iter_mut()
            .find(|e| e.window == window)
        {
            entry.frame = frame;
        }
        Self::schedule_save(cx);
    }

    pub fn note_activated(window: AnyWindowHandle, cx: &mut App) {
        let this = cx.global_mut::<Self>();
        this.clock += 1;
        let clock = this.clock;
        if let Some(entry) = this.entries.iter_mut().find(|e| e.window == window) {
            entry.activated_at = clock;
        }
    }

    /// Brings `window` to the front (deferred, so it is safe while another window updates).
    pub fn activate(window: AnyWindowHandle, cx: &mut App) {
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, _| window.activate_window());
        });
    }

    /// Activates the window after (or before) the active one, in opening order.
    pub fn activate_adjacent(forward: bool, cx: &mut App) {
        let live: Vec<(AnyWindowHandle, u64)> = cx
            .global::<Self>()
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .map(|e| (e.window, e.activated_at))
            .collect();
        if live.is_empty() {
            return;
        }
        let windows: Vec<AnyWindowHandle> = live.iter().map(|(w, _)| *w).collect();
        let most_recent = live
            .iter()
            .enumerate()
            .max_by_key(|(_, (_, at))| *at)
            .map_or(0, |(ix, _)| ix);
        let current = cx
            .active_window()
            .and_then(|active| windows.iter().position(|w| *w == active))
            .unwrap_or(most_recent);
        let next = if forward {
            (current + 1) % windows.len()
        } else {
            (current + windows.len() - 1) % windows.len()
        };
        Self::activate(windows[next], cx);
    }

    /// Forgets a window that is closing so it is not restored next time, and hands focus to
    /// the most recently used remaining window (closing a window programmatically does not
    /// make another one key, which would leave menu actions with no window to act on).
    pub fn remove(window: AnyWindowHandle, cx: &mut App) {
        let this = cx.global_mut::<Self>();
        if let Some(root) = this
            .entries
            .iter()
            .find(|e| e.window == window)
            .and_then(|e| e.root.clone())
        {
            this.preserved.retain(|w| w.root != root);
        }
        this.entries.retain(|e| e.window != window);
        let next = this
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .max_by_key(|e| e.activated_at)
            .map(|e| e.window);
        cx.defer(Self::save_now);
        if let Some(next) = next {
            Self::activate(next, cx);
        }
    }

    /// Applies settings changed in `from` to every other window.
    pub fn broadcast_settings(from: AnyWindowHandle, settings: Settings, cx: &mut App) {
        cx.global_mut::<Self>().settings = settings.clone();
        let others: Vec<(AnyWindowHandle, WeakEntity<WorkspaceView>)> = cx
            .global::<Self>()
            .entries
            .iter()
            .filter(|e| e.window != from)
            .map(|e| (e.window, e.view.clone()))
            .collect();
        cx.defer(move |cx| {
            for (window, view) in others {
                let settings = settings.clone();
                let _ = window.update(cx, |_, window, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.apply_settings_from_other_window(settings, window, cx);
                    });
                });
            }
        });
    }

    pub fn schedule_save(cx: &mut App) {
        if !cx.global::<Self>().persist {
            return;
        }
        let task = cx.spawn(async move |cx| {
            cx.background_executor().timer(SESSION_SAVE_DEBOUNCE).await;
            let session = cx.update(|cx| Self::snapshot(cx));
            cx.background_spawn(async move {
                if let Err(err) = session.save() {
                    tracing::warn!(error = %err, "failed to save session");
                }
            })
            .await;
        });
        cx.global_mut::<Self>().save_task = Some(task);
    }

    fn save_now(cx: &mut App) {
        if !cx.global::<Self>().persist {
            return;
        }
        let session = Self::snapshot(cx);
        cx.background_spawn(async move {
            if let Err(err) = session.save() {
                tracing::warn!(error = %err, "failed to save session");
            }
        })
        .detach();
    }

    /// Session describing every open window. Reads the workspace views, so it must not run
    /// while one of them is being updated.
    fn snapshot(cx: &App) -> Session {
        let this = cx.global::<Self>();
        let mut session = Session::default();
        session.recent_roots = this.recent_roots.clone();
        let mut latest = 0;
        for entry in &this.entries {
            let Some(mut window) = entry
                .view
                .upgrade()
                .and_then(|v| v.read(cx).window_session(cx))
            else {
                continue;
            };
            let frame = entry.frame;
            window.bounds = Some([
                f32::from(frame.origin.x),
                f32::from(frame.origin.y),
                f32::from(frame.size.width),
                f32::from(frame.size.height),
            ]);
            if entry.activated_at >= latest {
                latest = entry.activated_at;
                session.last_root = Some(window.root.clone());
            }
            session.windows.push(window);
        }
        for window in &this.preserved {
            if !session.windows.iter().any(|w| w.root == window.root) {
                session.windows.push(window.clone());
            }
        }
        if session.last_root.is_none() {
            session.last_root = this.preserved_last_root.clone();
        }
        session
    }

    /// Quits after saving edited files in every window (with auto-save on), or asks about
    /// files that remain unsaved in the window that has them.
    pub fn quit(cx: &mut App) {
        let views = Self::live_views(cx);
        for (window, view) in &views {
            let ws = view.read(cx);
            if ws.dirty_file_count(cx) > 0 && ws.auto_save_enabled(cx) {
                let view = view.clone();
                let _ = window.update(cx, |_, window, cx| {
                    view.update(cx, |this, cx| this.auto_save_all(window, cx));
                });
            }
        }
        cx.spawn(async move |cx| {
            let step = Duration::from_millis(50);
            for _ in 0..(QUIT_SAVE_WAIT.as_millis() / step.as_millis()) {
                let saving = cx.update(|cx| {
                    Self::live_views(cx)
                        .iter()
                        .any(|(_, view)| view.read(cx).save_in_progress(cx))
                });
                if !saving {
                    break;
                }
                cx.background_executor().timer(step).await;
            }
            cx.update(|cx| {
                let dirty = Self::live_views(cx).into_iter().find_map(|(window, view)| {
                    let count = view.read(cx).dirty_file_count(cx);
                    (count > 0).then_some((window, view, count))
                });
                match dirty {
                    None => cx.quit(),
                    Some((window, view, count)) => {
                        let _ = window.update(cx, |_, window, cx| {
                            window.activate_window();
                            open_unsaved_changes_dialog(
                                view.downgrade(),
                                count,
                                CloseIntent::Quit,
                                window,
                                cx,
                            );
                        });
                    }
                }
            });
        })
        .detach();
    }

    fn live_views(cx: &App) -> Vec<(AnyWindowHandle, Entity<WorkspaceView>)> {
        cx.global::<Self>()
            .entries
            .iter()
            .filter_map(|e| Some((e.window, e.view.upgrade()?)))
            .collect()
    }

    /// Below and right of the most recently active window, with `size`.
    fn cascaded_bounds(size: Size<Pixels>, cx: &App) -> Option<Bounds<Pixels>> {
        let this = cx.global::<Self>();
        let frame = this
            .entries
            .iter()
            .filter(|e| e.view.upgrade().is_some())
            .max_by_key(|e| e.activated_at)?
            .frame;
        let shifted = Bounds {
            origin: point(frame.origin.x + CASCADE_OFFSET, frame.origin.y + CASCADE_OFFSET),
            size,
        };
        on_screen(&shifted, cx).then_some(shifted)
    }
}

/// Saved window frame as gpui bounds.
pub fn bounds_from_session(window: &WindowSession) -> Option<Bounds<Pixels>> {
    let [x, y, width, height] = window.bounds?;
    (width >= 200. && height >= 150.).then(|| Bounds {
        origin: point(px(x), px(y)),
        size: size(px(width), px(height)),
    })
}

/// Whether the frame's top-left area is on a connected display (a saved frame may be from a
/// monitor that has since been unplugged).
fn on_screen(bounds: &Bounds<Pixels>, cx: &App) -> bool {
    let grab = Bounds {
        origin: bounds.origin,
        size: size(px(120.), px(40.)),
    };
    cx.displays()
        .iter()
        .any(|display| display.bounds().intersects(&grab))
}
