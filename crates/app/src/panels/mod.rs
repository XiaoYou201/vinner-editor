pub mod editor_tabs;
pub mod file_tree;
pub mod git_changes;
pub mod git_tool_window;
pub mod search;

use std::sync::Arc;

use gpui_kit::component::dock::{BasePanelView, Panel, PanelHandle, register_panel};
use gpui_kit::*;

pub use editor_tabs::{
    CustomTabSpec, EDITOR_TABS_PANEL_NAME, EditorTabsEvent, EditorTabsPanel, MarkdownViewMode,
    TabRestoreTarget,
};
pub use file_tree::{FILE_TREE_PANEL_NAME, FileTreeEvent, FileTreePanel};
pub use git_changes::{GitChangesPanel, GitPanelEvent};
pub use git_tool_window::{
    GIT_TOOL_WINDOW_PANEL_NAME, GitToolTab, GitToolWindow, GitToolWindowEvent,
};
pub use search::{SearchPanel, SearchPanelEvent};

/// Registers a live panel entity in gpui-kit's global [`PanelRegistry`] so that
/// [`DockArea::load`] can reconstruct it when restoring a persisted `DockAreaState`.
pub fn register_dock_panel_instance<P: Panel>(
    cx: &mut App,
    panel_name: &'static str,
    panel: Entity<P>,
) {
    let handle: Arc<dyn BasePanelView> = Arc::new(PanelHandle::new(panel));
    register_panel(cx, panel_name, move |_, _, _| handle.clone());
}
