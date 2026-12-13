use gpui_kit::component::input;
use gpui_kit::*;

actions!(
    vinner_editor,
    [
        About,
        Quit,
        ToggleSidebar,
        Save,
        CloseTab,
        QuickOpen,
        OpenFile,
        OpenFolder,
        OpenSettings,
        SelectTheme,
        NextTab,
        PrevTab,
        FocusFileTree,
        FocusGitPanel,
        ToggleGitToolWindow,
        FocusSearchPanel,
        RevealActiveFile,
        GitCommit,
        GitFetch,
        GitPull,
        GitPush,
        GitSwitchBranch,
        GitOpenLog,
        GitFileHistory,
        GitBlameFile,
        ReopenWithEncoding,
        SaveWithEncoding,
        ToggleMarkdownPreview,
        ToggleMarkdownSplit,
        NewWindow,
        CloseWindow,
        ActivateNextWindow,
        ActivatePreviousWindow,
        MinimizeWindow,
        ZoomWindow,
    ]
);

/// Registers all global application keybindings.
///
/// Keybinding conflict resolution:
/// - `gpui-kit` binds `cmd-shift-f` to in-file `input::Replace` inside the `"Input"` context.
/// - We unbind `cmd-shift-f` for `input::Replace` in `"Input"`, move in-file Replace to
///   `cmd-alt-f` (standard macOS Find & Replace shortcut), and bind `cmd-shift-f` globally
///   to [`FocusSearchPanel`] (the "Find in Files" popup). `cmd-f` stays gpui-kit's in-file find.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        // Free `cmd-shift-f` from gpui-kit's in-file Replace and move Replace to `cmd-alt-f`.
        #[cfg(target_os = "macos")]
        KeyBinding::new(
            "cmd-shift-f",
            Unbind(input::Replace.name().into()),
            Some("Input"),
        ),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-alt-f", input::Replace, Some("Input")),
        // Global workspace keybindings.
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-b", ToggleSidebar, None),
        KeyBinding::new("cmd-s", Save, None),
        KeyBinding::new("cmd-w", CloseTab, None),
        KeyBinding::new("cmd-p", QuickOpen, None),
        KeyBinding::new("cmd-shift-o", OpenFile, None),
        KeyBinding::new("cmd-o", OpenFolder, None),
        KeyBinding::new("cmd-shift-n", NewWindow, None),
        KeyBinding::new("cmd-shift-w", CloseWindow, None),
        KeyBinding::new("cmd-`", ActivateNextWindow, None),
        KeyBinding::new("cmd-shift-`", ActivatePreviousWindow, None),
        KeyBinding::new("cmd-~", ActivatePreviousWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("cmd-,", OpenSettings, None),
        KeyBinding::new("cmd-k cmd-t", SelectTheme, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PrevTab, None),
        KeyBinding::new("cmd-shift-]", NextTab, None),
        KeyBinding::new("cmd-shift-[", PrevTab, None),
        KeyBinding::new("cmd-shift-e", FocusFileTree, None),
        KeyBinding::new("cmd-shift-g", FocusGitPanel, None),
        KeyBinding::new("cmd-9", ToggleGitToolWindow, None),
        KeyBinding::new("cmd-shift-f", FocusSearchPanel, None),
        KeyBinding::new("cmd-shift-r", RevealActiveFile, None),
        KeyBinding::new("cmd-shift-v", ToggleMarkdownPreview, None),
        KeyBinding::new("cmd-k v", ToggleMarkdownSplit, None),
    ]);
}

/// Installs the native macOS application menu bar.
///
/// Standard Edit actions (`Undo`, `Redo`, `Cut`, `Copy`, `Paste`, `Select All`, `Find`,
/// `Replace`) bind directly to `gpui_kit::component::input` actions so they route to the
/// currently focused editor or input field.
pub fn setup_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu {
            name: "Vinner Editor".into(),
            items: vec![
                MenuItem::action("About Vinner Editor", About),
                MenuItem::separator(),
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Quit Vinner Editor", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("New Window", NewWindow),
                MenuItem::action("Open File…", OpenFile),
                MenuItem::action("Open Folder…", OpenFolder),
                MenuItem::action("Quick Open…", QuickOpen),
                MenuItem::separator(),
                MenuItem::action("Save", Save),
                MenuItem::action("Reopen with Encoding…", ReopenWithEncoding),
                MenuItem::action("Save with Encoding…", SaveWithEncoding),
                MenuItem::separator(),
                MenuItem::action("Close Tab", CloseTab),
                MenuItem::action("Close Window", CloseWindow),
            ],
            disabled: false,
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::os_action("Undo", input::Undo, OsAction::Undo),
                MenuItem::os_action("Redo", input::Redo, OsAction::Redo),
                MenuItem::separator(),
                MenuItem::os_action("Cut", input::Cut, OsAction::Cut),
                MenuItem::os_action("Copy", input::Copy, OsAction::Copy),
                MenuItem::os_action("Paste", input::Paste, OsAction::Paste),
                MenuItem::os_action("Select All", input::SelectAll, OsAction::SelectAll),
                MenuItem::separator(),
                MenuItem::action("Find", input::Search),
                MenuItem::action("Replace", input::Replace),
                MenuItem::action("Find in Files", FocusSearchPanel),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Sidebar", ToggleSidebar),
                MenuItem::separator(),
                MenuItem::action("Files", FocusFileTree),
                MenuItem::action("Git Tool Window", ToggleGitToolWindow),
                MenuItem::action("Find in Files…", FocusSearchPanel),
                MenuItem::separator(),
                MenuItem::action("Markdown: Toggle Preview", ToggleMarkdownPreview),
                MenuItem::action("Markdown: Split Preview", ToggleMarkdownSplit),
                MenuItem::separator(),
                MenuItem::action("Select Color Theme…", SelectTheme),
            ],
            disabled: false,
        },
        Menu {
            name: "Git".into(),
            items: vec![
                MenuItem::action("Commit", GitCommit),
                MenuItem::action("Show Changes", FocusGitPanel),
                MenuItem::separator(),
                MenuItem::action("Fetch", GitFetch),
                MenuItem::action("Pull", GitPull),
                MenuItem::action("Push", GitPush),
                MenuItem::separator(),
                MenuItem::action("Switch Branch…", GitSwitchBranch),
                MenuItem::action("Git Log", GitOpenLog),
                MenuItem::action("File History", GitFileHistory),
                MenuItem::action("Blame File", GitBlameFile),
            ],
            disabled: false,
        },
        // macOS lists the open windows at the end of the menu named "Window".
        Menu {
            name: "Window".into(),
            items: vec![
                MenuItem::action("Minimize", MinimizeWindow),
                MenuItem::action("Zoom", ZoomWindow),
                MenuItem::separator(),
                MenuItem::action("Next Window", ActivateNextWindow),
                MenuItem::action("Previous Window", ActivatePreviousWindow),
            ],
            disabled: false,
        },
    ]);
}
