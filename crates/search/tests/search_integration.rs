//! Integration tests for `vinner-search` running against temporary directory trees.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tempfile::tempdir;
use vinner_search::{
    CancelHandle, CaseSensitivity, FileMatches, LineMatch, SearchError, SearchQuery, SearchResults,
    SearchSummary, search, search_channel, search_collect,
};

fn hermetic_query(pattern: &str) -> SearchQuery {
    SearchQuery::new(pattern).git_global(false)
}

#[test]
fn public_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<SearchQuery>();
    assert_send_sync::<CancelHandle>();
    assert_send_sync::<LineMatch>();
    assert_send_sync::<FileMatches>();
    assert_send_sync::<SearchSummary>();
    assert_send_sync::<SearchResults>();
    assert_send_sync::<SearchError>();
}

#[test]
fn respects_gitignore_skips_dot_git_binary_and_oversized_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    fs::create_dir_all(root.join(".git/info")).unwrap();
    fs::write(root.join(".git/config"), "needle inside git dir\n").unwrap();
    fs::write(root.join(".git/info/exclude"), "excluded.txt\n").unwrap();
    fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();

    fs::create_dir_all(root.join("ignored_dir")).unwrap();
    fs::write(root.join("ignored_dir/a.rs"), "needle in ignored dir\n").unwrap();
    fs::write(root.join("debug.log"), "needle in ignored log\n").unwrap();
    fs::write(root.join("excluded.txt"), "needle in git exclude\n").unwrap();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() { /* needle */ }\n").unwrap();
    fs::write(root.join(".hidden.txt"), "needle in hidden\n").unwrap();

    // Binary file containing NUL bytes + needle.
    fs::write(root.join("src/bin.dat"), b"needle\x00binary_payload\n").unwrap();

    // Oversized file (> 128 bytes cap below).
    let huge = format!("needle {}\n", "x".repeat(200));
    fs::write(root.join("src/huge.txt"), huge).unwrap();

    let query = hermetic_query("needle").max_file_size(Some(128));
    let res = search_collect(root, &query, None).unwrap();

    let paths: Vec<&str> = res.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["src/main.rs"]);
    assert_eq!(res.summary.matched_files, 1);
    assert_eq!(res.summary.total_matches, 1);
    assert_eq!(res.summary.files_skipped_too_large, 1);
    assert!(!res.summary.truncated);
    assert!(!res.summary.cancelled);

    // Even when `search_hidden(true)` and `respect_gitignore(false)`, `.git` is STILL skipped.
    let all_query = hermetic_query("needle")
        .respect_gitignore(false)
        .search_hidden(true)
        .max_file_size(None);
    let all_res = search_collect(root, &all_query, None).unwrap();
    assert!(all_res.files.iter().any(|f| f.rel_path == ".hidden.txt"));
    assert!(all_res.files.iter().any(|f| f.rel_path == "ignored_dir/a.rs"));
    assert!(all_res.files.iter().any(|f| f.rel_path == "src/huge.txt"));
    assert!(
        !all_res.files.iter().any(|f| f.rel_path.starts_with(".git")),
        ".git must never be searched"
    );
    assert!(
        !all_res.files.iter().any(|f| f.rel_path == "src/bin.dat"),
        "binary file must still be skipped"
    );
}

#[test]
fn literal_regex_case_smart_and_whole_word_modes() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    fs::write(
        root.join("sample.rs"),
        "fn foo(bar: i32) -> i32 {\r\n    let foobar = Foo + foo(1);\r\n    // literal: a[0].*b\r\n}\r\n",
    )
    .unwrap();

    // Literal mode treats regex metacharacters verbatim.
    let lit = search_collect(root, &hermetic_query("a[0].*b"), None).unwrap();
    assert_eq!(lit.summary.total_matches, 1);
    assert_eq!(lit.files[0].matches[0].line_number, 3);

    // Regex mode with CRLF end anchor `$`.
    let rx = search_collect(root, &hermetic_query(r"foo\(\d+\);$").regex(true), None).unwrap();
    assert_eq!(rx.summary.total_matches, 1);
    assert_eq!(rx.files[0].matches[0].line_number, 2);

    // Smart case: all-lowercase pattern matches both `foo` and `Foo`.
    let smart_lower = search_collect(
        root,
        &hermetic_query("foo").case_sensitivity(CaseSensitivity::Smart),
        None,
    )
    .unwrap();
    assert_eq!(smart_lower.files[0].matches.len(), 2);
    // Line 2 has `foobar`, `Foo`, and `foo` -> 3 matches on line 2.
    assert_eq!(smart_lower.files[0].matches[1].match_ranges.len(), 3);

    // Smart case: uppercase letter switches to case-sensitive (`Foo` only).
    let smart_upper = search_collect(
        root,
        &hermetic_query("Foo").case_sensitivity(CaseSensitivity::Smart),
        None,
    )
    .unwrap();
    assert_eq!(smart_upper.summary.total_matches, 1);
    assert_eq!(smart_upper.files[0].matches[0].line_number, 2);
    assert_eq!(smart_upper.files[0].matches[0].match_ranges.len(), 1);

    // Case-sensitive explicit.
    let sens = search_collect(root, &hermetic_query("foo").case_sensitive(true), None).unwrap();
    // Line 2 has `foobar` and `foo` (not `Foo`).
    assert_eq!(sens.files[0].matches[1].match_ranges.len(), 2);

    // Case-insensitive explicit.
    let insens = search_collect(root, &hermetic_query("FOO").case_sensitive(false), None).unwrap();
    assert_eq!(insens.files[0].matches[1].match_ranges.len(), 3);

    // Whole word + case-sensitive: matches `foo` on line 1 and `foo(1)` on line 2, NOT `foobar` or `Foo`.
    let word = search_collect(
        root,
        &hermetic_query("foo").case_sensitive(true).whole_word(true),
        None,
    )
    .unwrap();
    assert_eq!(word.files[0].matches.len(), 2);
    assert_eq!(word.files[0].matches[0].line_number, 1);
    assert_eq!(word.files[0].matches[0].match_ranges.len(), 1);
    assert_eq!(word.files[0].matches[1].line_number, 2);
    assert_eq!(word.files[0].matches[1].match_ranges.len(), 1);
    let m = &word.files[0].matches[1];
    assert_eq!(&m.line_text[m.match_ranges[0].clone()], "foo");
}

#[test]
fn include_and_exclude_globs_respect_gitignore() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    fs::create_dir_all(root.join("target")).unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("vendor")).unwrap();

    fs::write(root.join("target/gen.rs"), "token\n").unwrap();
    fs::write(root.join("src/app.rs"), "token\n").unwrap();
    fs::write(root.join("src/app.gen.rs"), "token\n").unwrap();
    fs::write(root.join("src/notes.md"), "token\n").unwrap();
    fs::write(root.join("vendor/dep.rs"), "token\n").unwrap();

    let query = hermetic_query("token")
        .include_globs(["*.rs"])
        .exclude_globs(["*.gen.rs", "vendor/"]);

    let res = search_collect(root, &query, None).unwrap();
    let paths: Vec<&str> = res.files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["src/app.rs"]);
}

#[test]
fn cjk_text_byte_columns_multiple_matches_and_line_trimming() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    let line1 = "配置项：你好世界，再次说你好！";
    let long_prefix = "前".repeat(40); // 120 bytes
    let long_suffix = "后".repeat(40); // 120 bytes
    let line2 = format!("{long_prefix}关键词{long_suffix}");

    fs::write(root.join("zh.txt"), format!("{line1}\n{line2}\n")).unwrap();

    // Multiple CJK matches on line 1 with exact UTF-8 byte ranges.
    let res1 = search_collect(root, &hermetic_query("你好"), None).unwrap();
    assert_eq!(res1.files.len(), 1);
    let m1 = &res1.files[0].matches[0];
    assert_eq!(m1.line_number, 1);
    assert_eq!(m1.byte_offset, 0);
    assert!(!m1.trimmed_start && !m1.trimmed_end);
    assert_eq!(m1.match_ranges.len(), 2);
    for r in &m1.match_ranges {
        assert_eq!(&m1.line_text[r.clone()], "你好");
    }
    let expected_first = line1.find("你好").unwrap();
    let expected_second = line1.rfind("你好").unwrap();
    assert_eq!(m1.match_ranges[0], expected_first..(expected_first + "你好".len()));
    assert_eq!(m1.match_ranges[1], expected_second..(expected_second + "你好".len()));

    // Long CJK line trimmed around match on valid UTF-8 boundaries.
    let res2 = search_collect(
        root,
        &hermetic_query("关键词").max_line_bytes(Some(48)),
        None,
    )
    .unwrap();
    let m2 = &res2.files[0].matches[0];
    assert_eq!(m2.line_number, 2);
    assert!(m2.line_text.len() <= 48);
    assert!(m2.trimmed_start);
    assert!(m2.trimmed_end);
    assert_eq!(&m2.line_text[m2.match_ranges[0].clone()], "关键词");
    assert_eq!(m2.first_column_bytes(), Some(long_prefix.len()));
    let orig: Vec<_> = m2.original_match_ranges().collect();
    let expected_orig = long_prefix.len()..(long_prefix.len() + "关键词".len());
    assert_eq!(orig.as_slice(), std::slice::from_ref(&expected_orig));
}

#[test]
fn utf16_bom_files_are_searchable() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    let text = "line one\r\n中文搜索目标\r\n";
    let mut bytes = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    fs::write(root.join("utf16.txt"), bytes).unwrap();

    let res = search_collect(root, &hermetic_query("目标"), None).unwrap();
    assert_eq!(res.files.len(), 1);
    let m = &res.files[0].matches[0];
    assert_eq!(m.line_number, 2);
    assert_eq!(&m.line_text[m.match_ranges[0].clone()], "目标");
}

#[test]
fn per_file_and_global_limits_and_truncation_flags() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    // Create 5 files, each with 6 matching lines (30 total matches).
    for i in 0..5 {
        let mut content = String::new();
        for line in 1..=6 {
            content.push_str(&format!("file_{i} hit line {line}\n"));
        }
        fs::write(root.join(format!("f{i}.txt")), content).unwrap();
    }

    // Exact per-file boundary (6 matches, limit 6 -> NOT truncated).
    let exact = search_collect(
        root,
        &hermetic_query("hit")
            .max_matches_per_file(Some(6))
            .max_results(Some(30)),
        None,
    )
    .unwrap();
    assert_eq!(exact.summary.total_matches, 30);
    assert!(!exact.summary.truncated);
    assert!(exact.files.iter().all(|f| !f.truncated));

    // Per-file cap: max 3 per file across 5 files -> 15 matches, every file truncated.
    let per_file = search_collect(
        root,
        &hermetic_query("hit")
            .max_matches_per_file(Some(3))
            .max_results(Some(100)),
        None,
    )
    .unwrap();
    assert_eq!(per_file.summary.total_matches, 15);
    assert!(per_file.summary.truncated);
    assert!(per_file.files.iter().all(|f| f.matches.len() == 3 && f.truncated));

    // Global cap: max 7 total results -> exactly 7 emitted, truncated = true.
    let global_cap = search_collect(
        root,
        &hermetic_query("hit")
            .max_matches_per_file(Some(10))
            .max_results(Some(7)),
        None,
    )
    .unwrap();
    assert_eq!(global_cap.summary.total_matches, 7);
    assert!(global_cap.summary.truncated);
    let sum: usize = global_cap.files.iter().map(|f| f.matches.len()).sum();
    assert_eq!(sum, 7);
}

#[test]
fn cancellation_stops_search_promptly_for_callback_and_channel() {
    let dir = tempdir().unwrap();
    let root = dir.path();

    for i in 0..80 {
        fs::write(
            root.join(format!("file_{i:03}.txt")),
            "alpha match line\n".repeat(20),
        )
        .unwrap();
    }

    // 1. Pre-cancelled handle returns immediately without searching files.
    let pre_cancel = CancelHandle::new();
    pre_cancel.cancel();
    let pre_res = search_collect(root, &hermetic_query("match"), Some(&pre_cancel)).unwrap();
    assert!(pre_res.summary.cancelled);
    assert_eq!(pre_res.summary.files_searched, 0);
    assert_eq!(pre_res.summary.total_matches, 0);

    // 2. Mid-search cancellation via callback + shared Arc<AtomicBool>.
    let raw_flag = Arc::new(AtomicBool::new(false));
    let cancel = CancelHandle::from_flag(Arc::clone(&raw_flag));
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_cb = Arc::clone(&seen);
    let cancel_cb = cancel.clone();

    let summary = search(
        root,
        &hermetic_query("match").threads(Some(2)),
        Some(&cancel),
        move |_file_matches| {
            if seen_cb.fetch_add(1, Ordering::Relaxed) >= 2 {
                cancel_cb.cancel();
            }
        },
    )
    .unwrap();

    assert!(summary.cancelled);
    assert!(raw_flag.load(Ordering::Acquire));
    assert!(summary.matched_files < 80);

    // 3. Channel helper cancels via handle or when receiver is dropped.
    let chan_cancel = CancelHandle::new();
    let (rx, handle) = search_channel(
        root,
        &hermetic_query("match").threads(Some(2)),
        Some(chan_cancel.clone()),
    )
    .unwrap();
    let first = rx.recv().unwrap();
    assert!(!first.matches.is_empty());
    chan_cancel.cancel();
    drop(rx);
    let chan_summary = handle.join().unwrap();
    assert!(chan_summary.cancelled);
}

#[test]
fn invalid_regex_invalid_glob_missing_root_and_empty_pattern() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("a.txt"), "hello\n").unwrap();

    // Invalid regex -> error.
    let rx_err = search_collect(root, &hermetic_query("[unclosed").regex(true), None).unwrap_err();
    assert!(matches!(rx_err, SearchError::InvalidRegex { .. }));

    // Invalid glob -> error (also rejected upfront by search_channel).
    let glob_err = search_channel(
        root,
        &hermetic_query("hello").include_globs(["[bad"]),
        None,
    )
    .unwrap_err();
    assert!(matches!(glob_err, SearchError::InvalidGlob { .. }));

    // Nonexistent root -> I/O error.
    let missing = root.join("does_not_exist");
    let io_err = search_collect(&missing, &hermetic_query("hello"), None).unwrap_err();
    assert!(matches!(io_err, SearchError::Io { .. }));

    // Empty pattern -> empty summary, zero files scanned.
    let empty = search_collect(root, &hermetic_query(""), None).unwrap();
    assert!(empty.files.is_empty());
    assert_eq!(empty.summary.files_searched, 0);
    assert_eq!(empty.summary.total_matches, 0);
}
