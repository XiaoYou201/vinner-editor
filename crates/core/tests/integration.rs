//! End-to-end integration tests across `vinner_core` modules.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

use tempfile::tempdir;
use vinner_core::document::{
    DocumentContent, ExternalChange, FileSnapshot, LineEnding, LoadOptions, SaveOptions,
    load_document, save_document,
};
use vinner_core::file_index::{FileIndex, FileIndexOptions, FuzzyMatcher};
use vinner_core::fs_tree::{FsTree, FsTreeError, FsTreeOptions};
use vinner_core::language::detect_language;
use vinner_core::session::{Session, session_path};
use vinner_core::settings::{Settings, settings_path};
use vinner_core::watcher::{WatcherConfig, WorkspaceWatcher};

#[test]
fn public_types_are_thread_safe() {
    fn assert_send<T: Send>() {}
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<FsTree>();
    assert_send_sync::<FileIndex>();
    assert_send_sync::<vinner_core::LoadedDocument>();
    assert_send_sync::<FileSnapshot>();
    assert_send_sync::<Settings>();
    assert_send_sync::<Session>();
    assert_send_sync::<vinner_core::WatchBatch>();
    assert_send::<FuzzyMatcher>();
    assert_send::<WorkspaceWatcher>();
}

#[test]
fn document_edge_cases_empty_bom_only_new_file_no_double_crlf_and_symlink_save() {
    let dir = tempdir().unwrap();

    // Empty file
    let empty_path = dir.path().join("empty.rs");
    fs::write(&empty_path, b"").unwrap();
    let empty_doc = load_document(&empty_path, &LoadOptions::default()).unwrap();
    assert_eq!(empty_doc.as_text(), Some(""));
    assert!(!empty_doc.meta.has_bom);
    assert!(!empty_doc.meta.is_binary);
    assert_eq!(empty_doc.meta.line_ending, LineEnding::Lf);

    // BOM-only file
    let bom_only = dir.path().join("bom.txt");
    fs::write(&bom_only, [0xEF, 0xBB, 0xBF]).unwrap();
    let bom_doc = load_document(&bom_only, &LoadOptions::default()).unwrap();
    assert!(bom_doc.meta.has_bom);
    assert_eq!(bom_doc.as_text(), Some(""));
    save_document(&bom_only, "", &SaveOptions::from_meta(&bom_doc.meta)).unwrap();
    assert_eq!(fs::read(&bom_only).unwrap(), vec![0xEF, 0xBB, 0xBF]);

    // Saving CRLF when input already contains `\r\n` must NOT produce `\r\r\n`,
    // and saving LF when input contains `\r\n` normalizes to `\n`.
    let crlf_path = dir.path().join("crlf.txt");
    save_document(
        &crlf_path,
        "a\r\nb\nc\r\n",
        &SaveOptions {
            line_ending: LineEnding::Crlf,
            has_bom: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&crlf_path).unwrap(), b"\xEF\xBB\xBFa\r\nb\r\nc\r\n");

    save_document(
        &crlf_path,
        "a\r\nb\nc\r\n",
        &SaveOptions {
            line_ending: LineEnding::Lf,
            has_bom: false,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(fs::read(&crlf_path).unwrap(), b"a\nb\nc\n");

    // Brand-new file save + mtime-only rewrite with identical content stays Unchanged.
    let new_path = dir.path().join("brand_new.rs");
    let snap = save_document(&new_path, "fn main() {}\n", &SaveOptions::default()).unwrap();
    assert_eq!(snap.check(&new_path).unwrap(), ExternalChange::Unchanged);
    // Re-write identical bytes after a brief delay so mtime advances while content hash matches.
    thread::sleep(Duration::from_millis(20));
    fs::write(&new_path, "fn main() {}\n").unwrap();
    assert_eq!(snap.check(&new_path).unwrap(), ExternalChange::Unchanged);
    assert_eq!(
        snap.check_thorough(&new_path).unwrap(),
        ExternalChange::Unchanged
    );

    // Saving through a symlink preserves the symlink and target permissions.
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let target = dir.path().join("real_script.sh");
        let link = dir.path().join("link_script.sh");
        fs::write(&target, "#!/bin/sh\necho old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o750)).unwrap();
        symlink(&target, &link).unwrap();

        save_document(&link, "#!/bin/sh\necho new\n", &SaveOptions::default()).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "#!/bin/sh\necho new\n");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750);
    }
}

#[test]
fn fs_tree_nested_gitignore_reload_symlinks_traversal_and_large_dir() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/info/exclude"), "excluded_local.txt\n").unwrap();
    fs::write(root.join(".gitignore"), "*.root_ign\n").unwrap();
    fs::create_dir_all(root.join("sub/deep")).unwrap();
    fs::write(root.join("sub/.gitignore"), "*.sub_ign\n").unwrap();
    fs::write(root.join("sub/deep/keep.rs"), "").unwrap();
    fs::write(root.join("sub/deep/a.root_ign"), "").unwrap();
    fs::write(root.join("sub/deep/b.sub_ign"), "").unwrap();
    fs::write(root.join("excluded_local.txt"), "").unwrap();
    fs::write(root.join("later_ignored.tmp"), "").unwrap();

    let tree = FsTree::new(
        root,
        FsTreeOptions {
            git_global: false,
            ..Default::default()
        },
    );

    // `.git/info/exclude` is respected.
    let root_entries = tree.list_dir("").unwrap();
    assert!(!root_entries.iter().any(|e| e.name == "excluded_local.txt"));
    assert!(root_entries.iter().any(|e| e.name == "later_ignored.tmp"));

    // Nested `sub/deep` inherits BOTH root `.gitignore` and `sub/.gitignore`.
    let deep_entries = tree.list_dir("sub/deep").unwrap();
    let deep_names: Vec<_> = deep_entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(deep_names, vec!["keep.rs"]);

    // Updating `.gitignore` + calling `reload_ignore_rules()` hides `later_ignored.tmp`.
    fs::write(root.join(".gitignore"), "*.root_ign\n*.tmp\n").unwrap();
    tree.reload_ignore_rules();
    let root_entries_after = tree.list_dir("").unwrap();
    assert!(!root_entries_after
        .iter()
        .any(|e| e.name == "later_ignored.tmp"));

    // Parent traversal is rejected.
    assert!(matches!(
        tree.list_dir("../outside"),
        Err(FsTreeError::OutsideRoot { .. })
    ));

    // Symlinked directory inside workspace can be expanded while preserving workspace `rel_path`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let external = tempdir().unwrap();
        fs::write(external.path().join("ext_file.rs"), "").unwrap();
        symlink(external.path(), root.join("ext_link")).unwrap();

        let link_children = tree.list_dir(root.join("ext_link")).unwrap();
        assert_eq!(link_children.len(), 1);
        assert_eq!(link_children[0].name, "ext_file.rs");
        assert_eq!(
            link_children[0].rel_path,
            PathBuf::from("ext_link/ext_file.rs")
        );
    }

    // Large directory (2,000 files) sorts quickly in natural order.
    let big = root.join("big_dir");
    fs::create_dir(&big).unwrap();
    for i in 0..2_000 {
        fs::write(big.join(format!("item_{i}.txt")), "").unwrap();
    }
    let start = Instant::now();
    let big_entries = tree.list_dir("big_dir").unwrap();
    assert_eq!(big_entries.len(), 2_000);
    assert_eq!(big_entries[0].name, "item_0.txt");
    assert_eq!(big_entries[2].name, "item_2.txt");
    assert_eq!(big_entries[10].name, "item_10.txt");
    assert_eq!(big_entries[1999].name, "item_1999.txt");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "listing 2000 files took {:?}",
        start.elapsed()
    );
}

#[test]
fn watcher_file_index_and_document_save_reload_flow() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    let main_rs = root.join("src/main.rs");
    fs::write(&main_rs, "fn main() {\n    println!(\"v1\");\n}\n").unwrap();

    // Load document and detect language.
    assert_eq!(detect_language(&main_rs), Some("rust"));
    let mut doc = load_document(&main_rs, &LoadOptions::default()).unwrap();
    assert!(matches!(doc.content, DocumentContent::Text(_)));

    // Build initial file index and start watcher.
    let idx_opts = FileIndexOptions {
        git_global: false,
        ..Default::default()
    };
    let mut index = FileIndex::build(root, idx_opts);
    assert_eq!(index.len(), 1);

    let watch_cfg = WatcherConfig {
        debounce: Duration::from_millis(100),
        max_batch_delay: Duration::from_millis(400),
        respect_gitignore: true,
        git_global: false,
        extra_ignore_globs: Vec::new(),
    };
    let (_watcher, rx) = WorkspaceWatcher::with_channel(root, watch_cfg).unwrap();
    thread::sleep(Duration::from_millis(150));

    // 1. Editor saves `src/main.rs` -> snapshot updates -> watcher event reports Unchanged!
    doc.snapshot = save_document(
        &main_rs,
        "fn main() {\n    println!(\"v2\");\n}\n",
        &SaveOptions::from_meta(&doc.meta),
    )
    .unwrap();
    assert_eq!(
        doc.snapshot.check_thorough(&main_rs).unwrap(),
        ExternalChange::Unchanged
    );

    // 2. External process creates `src/helper.rs` and edits `src/main.rs`.
    let helper_rs = root.join("src/helper.rs");
    fs::write(&helper_rs, "pub fn help() {}\n").unwrap();
    fs::write(&main_rs, "fn main() {\n    println!(\"external\");\n}\n").unwrap();

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut found_helper = false;
    while Instant::now() < deadline && !found_helper {
        match rx.recv_timeout(Duration::from_millis(400)) {
            Ok(batch) => {
                index.apply_watch_batch(&batch);
                let hits = index.search("helper", 5);
                if hits.iter().any(|h| h.rel_path == "src/helper.rs") {
                    found_helper = true;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    assert!(found_helper, "FileIndex should reflect newly created file via watcher");
    assert_eq!(
        doc.snapshot.check_thorough(&main_rs).unwrap(),
        ExternalChange::Modified
    );

    // Slash query works in FuzzyMatcher.
    let mut fuzzy = FuzzyMatcher::new();
    let slash_hits = index.search_with("src/hel", 5, &mut fuzzy);
    assert_eq!(slash_hits[0].rel_path, "src/helper.rs");
}

#[test]
fn settings_wiring_and_forward_compatible_session() {
    let cfg_dir = tempdir().unwrap();

    // Write custom settings.toml
    fs::write(
        settings_path(cfg_dir.path()),
        r#"
theme = "Tokyo Night"
tab_size = 2
extra_ignore_globs = ["*.gen.rs"]
large_file_threshold_mb = 32
"#,
    )
    .unwrap();

    let loaded = Settings::load_from_dir(cfg_dir.path());
    assert!(loaded.warnings.is_empty());
    let load_opts = LoadOptions::from_settings(&loaded.settings);
    assert_eq!(load_opts.large_file_threshold, 32 * 1024 * 1024);
    let tree_opts = FsTreeOptions::from_settings(&loaded.settings);
    assert_eq!(tree_opts.extra_ignore_globs, vec!["*.gen.rs"]);
    let idx_opts = FileIndexOptions::from_settings(&loaded.settings);
    assert_eq!(idx_opts.extra_ignore_globs, vec!["*.gen.rs"]);
    let watch_cfg = WatcherConfig::from_settings(&loaded.settings);
    assert_eq!(watch_cfg.extra_ignore_globs, vec!["*.gen.rs"]);

    // Session JSON with partial fields + unknown future keys loads cleanly.
    fs::write(
        session_path(cfg_dir.path()),
        r#"{
            "last_root": "/tmp/my-repo",
            "future_unknown_field": { "nested": true }
        }"#,
    )
    .unwrap();
    let session = Session::load_from_dir(cfg_dir.path()).unwrap();
    assert_eq!(session.last_root, Some(PathBuf::from("/tmp/my-repo")));
    assert!(session.windows.is_empty());
    let windows = session.restorable_windows();
    assert_eq!(windows.len(), 1);
    assert!(windows[0].open_tabs.is_empty());
    assert_eq!(windows[0].dock_layout, None);
    assert!(Path::new(&settings_path(cfg_dir.path())).exists());
}
