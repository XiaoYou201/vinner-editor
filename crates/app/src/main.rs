mod actions;
mod file_icons;
mod git_state;
mod ipc;
mod panels;
mod status_bar;
mod syntax;
mod theme;
mod views;
mod workspace_view;
mod workspaces;

use std::env;
use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui_kit::*;
use vinner_core::{Session, Settings, WindowSession};

use crate::actions::{
    ActivateNextWindow, ActivatePreviousWindow, NewWindow, OpenFile, OpenFolder, Quit,
};
use crate::git_state::DiffViewMode;
use crate::ipc::OpenRequest;
use crate::panels::MarkdownViewMode;
use crate::workspace_view::{LaunchConfig, StartupGitConfig};
use crate::workspaces::Workspaces;

/// How long a Finder launch waits for the documents it was opened with.
const DOCUMENTS_AT_LAUNCH_WAIT: Duration = Duration::from_millis(300);

gpui_kit::assets::icon_assets!(
    ExtraGitAssets,
    [
        GitBranch,
        GitCommitHorizontal,
        FileDiff,
        Columns2,
        Rows2,
        Clock,
        CloudDownload,
        CaseSensitive,
        WholeWord,
        Regex,
        TextWrap,
        TextSearch,
        Code,
        Eye,
    ]
);

/// Combines gpui-kit's default component icons with a curated subset of Git/Diff/Search Lucide SVGs.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<std::borrow::Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraGitAssets.load(path)? {
            return Ok(Some(bytes));
        }
        assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut items = assets::Assets.list(path)?;
        items.extend(ExtraGitAssets.list(path)?);
        Ok(items)
    }
}

struct CliArgs {
    /// Folders and files given without a flag.
    positional_paths: Vec<PathBuf>,
    /// Any option was given (such launches never hand off to a running instance).
    has_flags: bool,
    open_files: Vec<PathBuf>,
    exit_after_ms: Option<u64>,
    no_session: bool,
    empty: bool,
    quick_open: bool,
    startup_git: StartupGitConfig,
}

fn parse_args() -> CliArgs {
    let mut args = env::args_os().skip(1);
    let mut positional_paths: Vec<PathBuf> = Vec::new();
    let mut has_flags = false;
    let mut open_files: Vec<PathBuf> = Vec::new();
    let mut exit_after_ms: Option<u64> = None;
    let mut no_session = false;
    let mut empty = false;
    let mut quick_open = false;
    let mut startup_git = StartupGitConfig::default();

    while let Some(arg) = args.next() {
        let Some(s) = arg.to_str() else {
            positional_paths.push(PathBuf::from(arg));
            continue;
        };
        // macOS Finder / LaunchServices passes `-psn_0_...` when opening a `.app` bundle.
        if s.starts_with("-psn_") {
            continue;
        }
        if s.starts_with('-') {
            has_flags = true;
        }
        match s {
            "--open" => {
                if let Some(file) = args.next() {
                    open_files.push(PathBuf::from(file));
                } else {
                    eprintln!("Error: --open requires a file path");
                    std::process::exit(2);
                }
            }
            "--exit-after-ms" => {
                let raw = args.next().and_then(|v| v.into_string().ok());
                match raw.and_then(|v| v.parse::<u64>().ok()) {
                    Some(ms) => exit_after_ms = Some(ms),
                    None => {
                        eprintln!("Error: --exit-after-ms requires an integer millisecond value");
                        std::process::exit(2);
                    }
                }
            }
            "--no-session" => {
                no_session = true;
            }
            "--empty" => {
                empty = true;
            }
            "--quick-open" => {
                quick_open = true;
            }
            "--focus-git" => {
                startup_git.focus_git_panel = true;
            }
            "--focus-search" => {
                startup_git.focus_search_panel = true;
            }
            "--search" => {
                let Some(query) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --search requires a query string");
                    std::process::exit(2);
                };
                startup_git.focus_search_panel = true;
                startup_git.initial_search_query = Some(query);
            }
            "--open-diff" => {
                let Some(path) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --open-diff requires a repo-relative path");
                    std::process::exit(2);
                };
                startup_git.open_diff_path = Some(path);
            }
            "--open-staged-diff" => {
                let Some(path) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --open-staged-diff requires a repo-relative path");
                    std::process::exit(2);
                };
                startup_git.open_staged_diff_path = Some(path);
            }
            "--diff-unified" => {
                startup_git.initial_diff_mode = DiffViewMode::Unified;
            }
            "--diff-wrap" => {
                startup_git.initial_diff_wrap = true;
            }
            "--open-log" => {
                startup_git.open_log = true;
            }
            "--open-blame" => {
                let Some(path) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --open-blame requires a repo-relative path");
                    std::process::exit(2);
                };
                startup_git.open_blame_path = Some(path);
            }
            "--open-file-history" => {
                let Some(path) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --open-file-history requires a repo-relative path");
                    std::process::exit(2);
                };
                startup_git.open_file_history_path = Some(path);
            }
            "--open-encoding-picker" => {
                startup_git.open_encoding_picker = true;
            }
            "--markdown-preview" => {
                startup_git.initial_markdown_mode = Some(MarkdownViewMode::Preview);
            }
            "--markdown-split" => {
                startup_git.initial_markdown_mode = Some(MarkdownViewMode::Split);
            }
            "--debug-stage-hunk" => {
                let raw = args.next().and_then(|v| v.into_string().ok());
                let parsed = raw.as_deref().and_then(|spec| {
                    let (path, idx_str) = spec.rsplit_once(':')?;
                    let idx = idx_str.parse::<usize>().ok()?;
                    Some((path.to_string(), idx))
                });
                match parsed {
                    Some(pair) => startup_git.debug_stage_hunk = Some(pair),
                    None => {
                        eprintln!(
                            "Error: --debug-stage-hunk requires <repo-relative-path>:<hunk_index>"
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--debug-commit" => {
                let Some(msg) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --debug-commit requires a commit message");
                    std::process::exit(2);
                };
                startup_git.debug_commit_message = Some(msg);
            }
            "--debug-append-and-save" => {
                let Some(text) = args.next().and_then(|v| v.into_string().ok()) else {
                    eprintln!("Error: --debug-append-and-save requires text");
                    std::process::exit(2);
                };
                startup_git.debug_append_and_save = Some(text);
            }
            "-h" | "--help" => {
                println!(
                    "Usage: vinner-editor [paths...] [options]\n\
                     \n\
                     Minimal Rust code editor built on GPUI Kit.\n\
                     \n\
                     Folders open as project windows; files open in a small single-file\n\
                     window (or in the project window that contains them). Without options,\n\
                     paths are handed to the instance that is already running.\n\
                     \n\
                     Options:\n\
                       --open <file>               Open file on startup (repeatable)\n\
                       --exit-after-ms <ms>        Exit cleanly after <ms> milliseconds\n\
                       --no-session                Do not load or persist session state\n\
                       --empty                     Launch without opening a workspace folder\n\
                       --quick-open                Open Quick Open modal on startup\n\
                       --focus-git                 Focus the Git left-dock panel on startup\n\
                       --focus-search              Focus the Search left-dock panel on startup\n\
                       --search <query>            Focus Search panel and run <query>\n\
                       --open-diff <path>          Open unstaged diff tab for repo-relative <path>\n\
                       --open-staged-diff <path>   Open staged diff tab for repo-relative <path>\n\
                       --diff-unified              Start diff views in Unified mode\n\
                       --diff-wrap                 Start diff views with line wrapping enabled\n\
                       --open-log                  Open Git Log tab on startup\n\
                       --open-blame <path>         Open Git Blame tab for repo-relative <path>\n\
                       --open-file-history <path>  Open Git File History tab for repo-relative <path>\n\
                       --open-encoding-picker      Open Encoding Picker modal on startup\n\
                       --markdown-preview          Open active Markdown tab in Preview mode\n\
                       --markdown-split            Open active Markdown tab in Split Preview mode\n\
                       --debug-stage-hunk <p>:<n>  Stage hunk <n> of <p> via DiffView handler\n\
                       --debug-commit <msg>        Submit commit via GitChangesPanel handler\n\
                       --debug-append-and-save <s> Append text to active tab and save via UI handler"
                );
                std::process::exit(0);
            }
            _ => positional_paths.push(PathBuf::from(arg)),
        }
    }

    CliArgs {
        positional_paths,
        has_flags,
        open_files,
        exit_after_ms,
        no_session,
        empty,
        quick_open,
        startup_git,
    }
}

fn is_launched_from_macos_bundle() -> bool {
    env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(|s| s.contains(".app/Contents/MacOS/")))
        .unwrap_or(false)
}

fn resolve_file_path(root_dir: Option<&Path>, raw: PathBuf) -> PathBuf {
    if raw.is_absolute() || raw.exists() {
        raw.canonicalize().unwrap_or(raw)
    } else if let Some(root) = root_dir {
        let joined = root.join(&raw);
        joined.canonicalize().unwrap_or(joined)
    } else {
        raw
    }
}

#[cfg(target_os = "macos")]
const DYLD_SANITIZED_MARKER: &str = "VINNER_DYLD_SANITIZED";
#[cfg(target_os = "macos")]
const DYLD_HAZARDOUS_VARS: &[&str] = &[
    "DYLD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "DYLD_INSERT_LIBRARIES",
];

/// On macOS, exported `DYLD_*` paths (e.g. `DYLD_LIBRARY_PATH=/opt/homebrew/lib`) can cause
/// system frameworks like ImageIO/CoreText to load incompatible Homebrew libraries (such as
/// `libpng`) and crash when rasterizing color emoji. Strip them and re-exec ourselves cleanly
/// before GPUI/AppKit initializes, guarded against loops by [`DYLD_SANITIZED_MARKER`].
#[cfg(target_os = "macos")]
fn sanitize_dyld_env_and_reexec() {
    if env::var_os(DYLD_SANITIZED_MARKER).is_some() {
        // SAFETY: invoked at the very start of `main` before any threads are spawned.
        unsafe {
            env::remove_var(DYLD_SANITIZED_MARKER);
        }
        return;
    }

    if !has_hazardous_dyld_env(|k| env::var_os(k).is_some()) {
        return;
    }

    let Ok(exe) = env::current_exe() else {
        return;
    };

    let mut cmd = std::process::Command::new(exe);
    cmd.args(env::args_os().skip(1));
    for var in DYLD_HAZARDOUS_VARS {
        cmd.env_remove(var);
    }
    cmd.env(DYLD_SANITIZED_MARKER, "1");

    use std::os::unix::process::CommandExt as _;
    let err = cmd.exec();
    eprintln!("Warning: failed to re-exec without DYLD_* environment variables: {err}");
}

#[cfg(target_os = "macos")]
fn has_hazardous_dyld_env<F: Fn(&str) -> bool>(is_set: F) -> bool {
    DYLD_HAZARDOUS_VARS.iter().any(|var| is_set(var))
}

/// A window to open at startup.
struct PlannedWindow {
    root: Option<PathBuf>,
    restore: Option<WindowSession>,
    single_file: Option<PathBuf>,
}

/// Settings and one-shot startup actions; CLI files, warnings and startup actions belong to
/// the active window only.
struct StartupExtras {
    settings: Settings,
    settings_warnings: Option<Vec<String>>,
    open_files: Option<Vec<PathBuf>>,
    quick_open: bool,
    startup_git: Option<StartupGitConfig>,
    launch_instant: Instant,
    bench_timing: bool,
}

/// Opens `plan` (skipping folders already open) and activates the window at `active_ix`.
fn open_planned_windows(
    plan: Vec<PlannedWindow>,
    active_ix: usize,
    extras: &mut StartupExtras,
    cx: &mut App,
) -> Option<AnyWindowHandle> {
    let mut active_window = None;
    for (ix, planned) in plan.into_iter().enumerate() {
        let is_active = ix == active_ix;
        if let Some(open) = planned.root.as_deref().and_then(|r| Workspaces::window_for_root(r, cx))
        {
            if is_active {
                active_window = Some(open);
            }
            continue;
        }
        let bounds = planned
            .restore
            .as_ref()
            .and_then(workspaces::bounds_from_session);
        let (explicit_open_files, warnings, startup) = if is_active {
            (
                extras.open_files.take(),
                extras.settings_warnings.take(),
                extras.startup_git.take(),
            )
        } else {
            (None, None, None)
        };
        let mut launch_cfg = match planned.single_file {
            Some(file) => LaunchConfig::single_file(file, extras.settings.clone()),
            None => LaunchConfig::new_window(planned.root, extras.settings.clone(), planned.restore),
        };
        launch_cfg
            .explicit_open_files
            .extend(explicit_open_files.unwrap_or_default());
        launch_cfg.settings_warnings = warnings.unwrap_or_default();
        launch_cfg.open_quick_open_on_start = is_active && extras.quick_open;
        launch_cfg.startup_git = startup.unwrap_or_default();
        launch_cfg.launch_instant = extras.launch_instant;
        launch_cfg.bench_timing = is_active && extras.bench_timing;
        let window = Workspaces::open_window(launch_cfg, bounds, cx);
        if is_active {
            active_window = window;
        }
    }
    if let Some(window) = active_window {
        Workspaces::activate(window, cx);
    }
    active_window
}

/// The `.app` bundle containing this executable, if any.
fn enclosing_app_bundle() -> Option<PathBuf> {
    // Resolved, since the `ve` command is a symlink to the executable inside the bundle.
    let exe = env::current_exe().ok()?.canonicalize().ok()?;
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension()? == "app").then(|| bundle.to_path_buf())
}

fn main() {
    #[cfg(target_os = "macos")]
    sanitize_dyld_env_and_reexec();

    let launch_instant = Instant::now();
    let bench_timing = env::var_os("VINNER_BENCH_TIMING").is_some();
    let cli = parse_args();
    let cwd = env::current_dir().ok();
    let absolute = |path: &PathBuf| -> PathBuf {
        let joined = match &cwd {
            Some(cwd) if path.is_relative() => cwd.join(path),
            _ => path.clone(),
        };
        joined.canonicalize().unwrap_or(joined)
    };
    let positional: Vec<PathBuf> = cli.positional_paths.iter().map(absolute).collect();

    // A plain launch (paths only, no flags) joins the instance that is already running, or,
    // started from a terminal, relaunches through LaunchServices so the shell is not blocked.
    let single_instance = !cli.has_flags;
    if single_instance {
        let request = OpenRequest {
            paths: positional.clone(),
        };
        if ipc::forward(&request) {
            return;
        }
        if std::io::stdin().is_terminal()
            && let Some(bundle) = enclosing_app_bundle()
        {
            // Passed as documents rather than `--args`, which macOS drops when the app is
            // already running.
            let status = std::process::Command::new("/usr/bin/open")
                .arg("-a")
                .arg(&bundle)
                .args(&positional)
                .status();
            if status.is_ok_and(|s| s.success()) {
                return;
            }
        }
    }

    let loaded_settings = Settings::load();
    let session = if cli.no_session {
        Session::default()
    } else {
        Session::load().unwrap_or_else(|err| {
            tracing::warn!(error = %err, "failed to load session; starting fresh");
            Session::default()
        })
    };
    let persist_session = !cli.no_session;

    let (positional_dirs, positional_files): (Vec<PathBuf>, Vec<PathBuf>) =
        positional.into_iter().partition(|p| p.is_dir());
    // Files given alone open as single-file windows; the previous projects stay in the
    // session for the next launch without being opened now.
    let single_file_launch =
        !positional_files.is_empty() && positional_dirs.is_empty() && cli.open_files.is_empty();
    // Opened from Finder with no arguments: the documents arrive just after launch, so wait
    // briefly to see whether this is a single-file launch before restoring projects.
    let await_documents = single_instance && positional_files.is_empty() && positional_dirs.is_empty()
        && is_launched_from_macos_bundle();

    let root_dir: Option<PathBuf> = if cli.empty || single_file_launch {
        None
    } else if let Some(dir) = positional_dirs.first() {
        Some(dir.clone())
    } else if persist_session
        && let Some(last_root) = session.last_root.clone().filter(|p| p.is_dir())
    {
        Some(last_root)
    } else {
        // When launched from Finder (`.app` bundle with no CLI args and no saved session,
        // or cwd == `/`), open cleanly in the "Open Folder" empty state instead of scanning `/`.
        let is_root_fs = cwd.as_deref() == Some(Path::new("/"));
        if is_launched_from_macos_bundle() || is_root_fs {
            None
        } else {
            cwd.clone()
        }
    };
    let open_files: Vec<PathBuf> = cli
        .open_files
        .into_iter()
        .map(|f| resolve_file_path(root_dir.as_deref(), f))
        .collect();

    let mut plan: Vec<PlannedWindow> = Vec::new();
    let active_ix;
    if single_file_launch {
        plan.extend(positional_files.iter().map(|file| PlannedWindow {
            root: None,
            restore: None,
            single_file: Some(file.clone()),
        }));
        active_ix = plan.len() - 1;
    } else {
        // Every project launch reopens the windows of the last session (as PyCharm does); a
        // folder given on the command line then gets its own window, or focuses the one
        // showing it. `--empty` and `--no-session` open a single window.
        if persist_session && !cli.empty {
            plan.extend(
                session
                    .restorable_windows()
                    .into_iter()
                    .filter(|w| w.root.is_dir())
                    .map(|w| PlannedWindow {
                        root: Some(w.root.clone()),
                        restore: Some(w),
                        single_file: None,
                    }),
            );
        }
        let explicit = !positional_dirs.is_empty() || !open_files.is_empty();
        let target = if explicit || plan.is_empty() {
            root_dir.clone()
        } else {
            session.last_root.clone()
        };
        active_ix = match plan.iter().position(|w| w.root.is_some() && w.root == target) {
            Some(ix) => ix,
            None if explicit || plan.is_empty() => {
                plan.push(PlannedWindow {
                    root: root_dir.clone(),
                    restore: None,
                    single_file: None,
                });
                plan.len() - 1
            }
            None => plan.len() - 1,
        };
        for dir in positional_dirs.iter().skip(1) {
            if !plan.iter().any(|w| w.root.as_ref() == Some(dir)) {
                plan.push(PlannedWindow {
                    root: Some(dir.clone()),
                    restore: None,
                    single_file: None,
                });
            }
        }
        for file in positional_files {
            plan.push(PlannedWindow {
                root: None,
                restore: None,
                single_file: Some(file),
            });
        }
    }

    let mut extras = StartupExtras {
        settings: loaded_settings.settings,
        settings_warnings: Some(loaded_settings.warnings),
        open_files: Some(open_files),
        quick_open: cli.quick_open,
        startup_git: Some(cli.startup_git),
        launch_instant,
        bench_timing,
    };
    let exit_after_ms = cli.exit_after_ms;

    let (requests_tx, requests_rx) = async_channel::unbounded::<OpenRequest>();
    let app = application().with_assets(AppAssets);
    if single_instance {
        let documents_tx = requests_tx.clone();
        app.on_open_urls(move |urls| {
            let paths: Vec<PathBuf> = urls
                .iter()
                .filter_map(|url| ipc::path_from_file_url(url))
                .collect();
            if !paths.is_empty() {
                let _ = documents_tx.send_blocking(OpenRequest { paths });
            }
        });
    }

    app.run(move |cx| {
        init(cx);
        syntax::register_languages();
        theme::init_themes(&extras.settings, cx);
        actions::bind_keys(cx);
        actions::setup_menus(cx);

        if bench_timing {
            eprintln!(
                "BENCH init_done_ms={:.2}",
                launch_instant.elapsed().as_secs_f64() * 1000.0
            );
        }

        cx.on_action(|_: &Quit, cx| cx.defer(Workspaces::quit));
        // Fallbacks for when no workspace window is active; a focused window handles these
        // itself (with its own settings).
        cx.on_action(|_: &NewWindow, cx| {
            cx.defer(|cx| Workspaces::open_new_window(None, Workspaces::settings(cx), cx));
        });
        cx.on_action(|_: &OpenFile, cx| {
            let receiver = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: true,
                prompt: Some("Open File".into()),
            });
            cx.spawn(async move |cx| {
                let Ok(Ok(Some(paths))) = receiver.await else {
                    return;
                };
                let files: Vec<PathBuf> = paths.into_iter().filter(|p| !p.is_dir()).collect();
                if !files.is_empty() {
                    cx.update(|cx| Workspaces::open_paths(files, cx));
                }
            })
            .detach();
        });
        cx.on_action(|_: &OpenFolder, cx| {
            let receiver = cx.prompt_for_paths(PathPromptOptions {
                files: false,
                directories: true,
                multiple: false,
                prompt: Some("Open Folder".into()),
            });
            cx.spawn(async move |cx| {
                let Ok(Ok(Some(paths))) = receiver.await else {
                    return;
                };
                if let Some(dir) = paths.into_iter().next() {
                    cx.update(|cx| Workspaces::open_paths(vec![dir], cx));
                }
            })
            .detach();
        });
        cx.on_action(|_: &ActivateNextWindow, cx| Workspaces::activate_adjacent(true, cx));
        cx.on_action(|_: &ActivatePreviousWindow, cx| {
            Workspaces::activate_adjacent(false, cx);
        });
        cx.activate(true);
        Workspaces::init(&session, extras.settings.clone(), persist_session, cx);
        if single_file_launch && persist_session {
            Workspaces::preserve_session_windows(&session, cx);
        }

        if single_instance {
            ipc::listen(requests_tx);
            cx.on_app_quit(|_| async { ipc::stop_listening() }).detach();
        }
        cx.spawn(async move |cx| {
            while let Ok(request) = requests_rx.recv().await {
                cx.update(|cx| Workspaces::open_paths(request.paths, cx));
            }
        })
        .detach();

        if await_documents {
            cx.spawn(async move |cx| {
                cx.background_executor().timer(DOCUMENTS_AT_LAUNCH_WAIT).await;
                cx.update(|cx| {
                    if Workspaces::window_count(cx) > 0 && !Workspaces::has_project_window(cx) {
                        if persist_session {
                            Workspaces::preserve_session_windows(&session, cx);
                        }
                    } else {
                        open_planned_windows(plan, active_ix, &mut extras, cx);
                    }
                });
            })
            .detach();
        } else if open_planned_windows(plan, active_ix, &mut extras, cx).is_none() {
            eprintln!("Error: failed to open a vinner-editor window");
            cx.quit();
            return;
        }

        if bench_timing {
            eprintln!(
                "BENCH window_opened_ms={:.2}",
                launch_instant.elapsed().as_secs_f64() * 1000.0
            );
        }

        if let Some(ms) = exit_after_ms {
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(ms))
                    .await;
                cx.update(|cx| cx.quit());
            })
            .detach();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::AppAssets;
    use gpui_kit::{AssetSource as _, assets::IconName};

    #[cfg(target_os = "macos")]
    #[test]
    fn detects_hazardous_dyld_env_vars() {
        use super::has_hazardous_dyld_env;
        assert!(!has_hazardous_dyld_env(|_| false));
        assert!(has_hazardous_dyld_env(|k| k == "DYLD_LIBRARY_PATH"));
        assert!(has_hazardous_dyld_env(|k| k == "DYLD_FALLBACK_LIBRARY_PATH"));
        assert!(has_hazardous_dyld_env(|k| k == "DYLD_INSERT_LIBRARIES"));
        assert!(!has_hazardous_dyld_env(|k| k == "PATH"));
    }

    #[test]
    fn loads_both_default_and_extra_git_icons() {
        for path in [
            IconName::GitBranch.path(),
            IconName::GitCommitHorizontal.path(),
            IconName::FileDiff.path(),
            IconName::Columns2.path(),
            IconName::Rows2.path(),
            IconName::Clock.path(),
            IconName::CloudDownload.path(),
            IconName::CaseSensitive.path(),
            IconName::WholeWord.path(),
            IconName::Regex.path(),
            IconName::TextWrap.path(),
            IconName::TextSearch.path(),
            IconName::Code.path(),
            IconName::Eye.path(),
            "icons/folder.svg".into(),
        ] {
            let bytes = AppAssets
                .load(path.as_ref())
                .unwrap_or_else(|e| panic!("failed to load {path}: {e}"))
                .unwrap_or_else(|| panic!("missing icon asset {path}"));
            assert!(!bytes.is_empty(), "empty icon bytes for {path}");
        }
    }
}
