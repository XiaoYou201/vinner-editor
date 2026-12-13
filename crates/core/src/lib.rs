//! UI-agnostic core crate for `vinner-editor`.
//!
//! Provides synchronous, thread-safe building blocks intended to be invoked from
//! background executors in the UI layer:
//!
//! - [`fs_tree`]: Lazy single-directory listing with `.gitignore` filtering and natural sorting.
//! - [`watcher`]: Debounced recursive workspace & `.git` metadata watcher.
//! - [`document`]: Binary/size detection, BOM & line-ending preservation, atomic saves,
//!   and external-modification snapshots.
//! - [`large_file`]: Constant-memory row access, background line index, and streaming search
//!   for files too big to load.
//! - [`file_index`]: Parallel workspace file indexing and path-aware `nucleo` fuzzy search.
//! - [`settings`]: Tolerant `~/.config/vinner-editor/settings.toml` loader & first-run template.
//! - [`session`]: Atomic `~/.config/vinner-editor/session.json` persistence.
//! - [`language`]: File path / filename / shebang to tree-sitter language ID mapping.

mod atomic_write;
mod ignore_rules;

pub mod document;
pub mod file_index;
pub mod fs_tree;
pub mod language;
pub mod large_file;
pub mod session;
pub mod settings;
pub mod watcher;

pub use document::{
    COMMON_ENCODINGS, DocumentContent, DocumentError, DocumentMeta, ExternalChange, FileSizeClass,
    FileSnapshot, LineEnding, LoadOptions, LoadedDocument, SaveOptions, TextEncoding,
    decode_bytes_with_encoding, load_document, reopen_document, save_document,
    save_document_with_encoding,
};
pub use file_index::{FileIndex, FileIndexOptions, FileMatch, FuzzyMatcher, IndexUpdateStats};
pub use fs_tree::{FsTree, FsTreeEntry, FsTreeError, FsTreeOptions, list_dir};
pub use language::{
    SUPPORTED_LANGUAGES, detect_language, detect_language_from_shebang,
    detect_language_with_shebang,
};
pub use large_file::{
    FindDirection, FindOutcome, FindQuery, IndexProgress, LargeFile, LargeFileOpen, LineIndex,
    LineLookup, Row,
};
pub use session::{Session, SessionError, TabSession, WindowSession};
pub use settings::{LoadSettingsResult, Settings, default_config_dir, settings_path, themes_dir};
pub use watcher::{
    GitMetaChange, GitMetaKind, PathChangeKind, WatchBatch, WatcherConfig, WatcherError,
    WorkspaceWatcher, WorktreeChange,
};
