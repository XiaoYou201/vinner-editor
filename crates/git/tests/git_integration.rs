use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use vinner_diff::{DiffLayoutConfig, GutterMarker, SideBySideRow};
use vinner_git::{
    BranchKind, CancelHandle, CommitOptions, ConflictKind, EntryKind, FetchOptions, FileChangeKind,
    FilePatchKind, GitConfig, GitError, GitRepo, LogOptions, MAX_DIFF_FILE_BYTES, PatchDirection,
    PatchOptions, PushOptions, build_hunk_patch, check_git_available, is_binary,
};

struct TestRepo {
    _dir: TempDir,
    root: PathBuf,
    empty_hooks: PathBuf,
    config: GitConfig,
}

impl TestRepo {
    fn new() -> Self {
        let dir = TempDir::new().expect("create tempdir");
        let root = dir.path().join("repo");
        let empty_hooks = dir.path().join("empty-hooks");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&empty_hooks).unwrap();

        let config = GitConfig::new()
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_CONFIG_NOSYSTEM", "1");

        let tr = Self {
            _dir: dir,
            root,
            empty_hooks,
            config,
        };

        tr.git(&["init", "-b", "main"]);
        tr.configure_local();
        tr
    }

    fn from_existing(dir: TempDir, root: PathBuf, empty_hooks: PathBuf, init_first: bool) -> Self {
        let config = GitConfig::new()
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_CONFIG_NOSYSTEM", "1");
        let tr = Self {
            _dir: dir,
            root,
            empty_hooks,
            config,
        };
        if init_first {
            tr.git(&["init", "-b", "main"]);
        }
        tr.configure_local();
        tr
    }

    fn configure_local(&self) {
        self.git(&["config", "user.name", "Test User"]);
        self.git(&["config", "user.email", "test@example.com"]);
        self.git(&["config", "commit.gpgsign", "false"]);
        self.git(&["config", "core.autocrlf", "false"]);
        self.git(&[
            "config",
            "core.hooksPath",
            self.empty_hooks.to_str().unwrap(),
        ]);
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.git_raw(args);
        assert!(
            out.status.success(),
            "git {:?} failed: stdout={} stderr={}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn git_raw(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.output().expect("spawn git")
    }

    fn write_bytes(&self, rel: &str, bytes: &[u8]) {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, bytes).unwrap();
    }

    fn write(&self, rel: &str, text: &str) {
        self.write_bytes(rel, text.as_bytes());
    }

    fn read_bytes(&self, rel: &str) -> Vec<u8> {
        fs::read(self.root.join(rel)).unwrap()
    }

    fn remove(&self, rel: &str) {
        fs::remove_file(self.root.join(rel)).unwrap();
    }

    fn open(&self) -> GitRepo {
        GitRepo::open_with_config(&self.root, self.config.clone()).expect("open repo")
    }
}

fn init_bare_repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    let out = Command::new("git")
        .current_dir(path)
        .args(["init", "--bare", "-b", "main"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bare init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn discovery_and_error_detection() {
    let version = check_git_available().expect("git should be installed");
    assert!(version.starts_with("git version"), "got: {version}");

    let missing_cfg = GitConfig::new().with_git_binary("/nonexistent/path/to/git-missing");
    let err = GitRepo::open_with_config(".", missing_cfg).unwrap_err();
    assert!(matches!(err, GitError::GitNotFound), "got: {err:?}");

    let non_repo = TempDir::new().unwrap();
    let err = GitRepo::open_with_config(
        non_repo.path(),
        GitConfig::new()
            .with_env("GIT_CONFIG_GLOBAL", "/dev/null")
            .with_env("GIT_CONFIG_NOSYSTEM", "1"),
    )
    .unwrap_err();
    assert!(matches!(err, GitError::NotARepository { .. }), "got: {err:?}");

    // Discover from nested directory and from a file path inside it.
    let tr = TestRepo::new();
    tr.write("nested/sub/file.txt", "hello\n");
    let from_dir = GitRepo::open_with_config(tr.root.join("nested/sub"), tr.config.clone()).unwrap();
    let from_file =
        GitRepo::open_with_config(tr.root.join("nested/sub/file.txt"), tr.config.clone()).unwrap();
    assert_eq!(
        fs::canonicalize(from_dir.worktree_root()).unwrap(),
        fs::canonicalize(&tr.root).unwrap()
    );
    assert_eq!(from_dir.worktree_root(), from_file.worktree_root());
    assert!(from_dir.git_dir().ends_with(".git"));
}

#[test]
fn status_unborn_ordinary_rename_untracked_and_utf8_paths() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // Unborn branch status
    tr.write("init.txt", "v1\n");
    tr.write("dir/untracked nested.txt", "u\n");
    repo.stage_file("init.txt").unwrap();

    let st0 = repo.status().unwrap();
    assert_eq!(st0.branch.oid, None);
    assert_eq!(st0.branch.head.as_deref(), Some("main"));
    assert!(!st0.branch.detached);
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));
    assert_eq!(st0.staged_entries().count(), 1);
    assert_eq!(st0.untracked_entries().count(), 1);
    assert_eq!(
        st0.untracked_entries().next().unwrap().path,
        "dir/untracked nested.txt"
    );

    // Unstage on unborn HEAD must work (uses `git rm --cached`)
    repo.unstage_file("init.txt").unwrap();
    assert_eq!(repo.status().unwrap().staged_entries().count(), 0);

    // Commit initial files including UTF-8 Chinese filename with spaces
    tr.write("to_rename.txt", "rename payload line 1\nrename payload line 2\n");
    tr.write("both_mod.txt", "base\n");
    tr.write("中文 目录/测试 文件.txt", "第一行\n");
    repo.stage_files(&["init.txt", "to_rename.txt", "both_mod.txt", "中文 目录/测试 文件.txt"])
        .unwrap();
    repo.commit("initial commit", CommitOptions::default())
        .unwrap();

    // Create staged rename, staged+unstaged modification, untracked nested file
    tr.git(&["mv", "to_rename.txt", "renamed file.txt"]);
    tr.write("both_mod.txt", "staged change\n");
    repo.stage_file("both_mod.txt").unwrap();
    tr.write("both_mod.txt", "worktree change\n");
    tr.write("中文 目录/测试 文件.txt", "第二行\n");

    let st = repo.status().unwrap();
    assert!(st.branch.oid.is_some());
    assert_eq!(st.branch.head.as_deref(), Some("main"));

    let renamed = st
        .entries
        .iter()
        .find(|e| e.path == "renamed file.txt")
        .expect("renamed entry");
    assert_eq!(renamed.orig_path.as_deref(), Some("to_rename.txt"));
    assert_eq!(renamed.staged, Some(FileChangeKind::Renamed));
    assert_eq!(renamed.unstaged, None);
    assert!(matches!(
        renamed.kind,
        EntryKind::RenamedOrCopied {
            score: 100,
            is_copy: false,
            ..
        }
    ));

    let both = st
        .entries
        .iter()
        .find(|e| e.path == "both_mod.txt")
        .expect("both_mod entry");
    assert_eq!(both.staged, Some(FileChangeKind::Modified));
    assert_eq!(both.unstaged, Some(FileChangeKind::Modified));
    assert!(both.is_staged() && both.is_unstaged());

    let utf8_entry = st
        .entries
        .iter()
        .find(|e| e.path == "中文 目录/测试 文件.txt")
        .expect("utf8 entry");
    assert_eq!(utf8_entry.staged, None);
    assert_eq!(utf8_entry.unstaged, Some(FileChangeKind::Modified));
}

#[test]
fn status_merge_conflict_and_conflict_stage_blobs() {
    let tr = TestRepo::new();
    let repo = tr.open();

    tr.write("conflict.txt", "base line\n");
    repo.stage_file("conflict.txt").unwrap();
    repo.commit("base", CommitOptions::default()).unwrap();

    repo.create_and_switch_branch("side", None).unwrap();
    tr.write("conflict.txt", "side change\n");
    repo.stage_file("conflict.txt").unwrap();
    repo.commit("side commit", CommitOptions::default())
        .unwrap();

    repo.switch_branch("main").unwrap();
    tr.write("conflict.txt", "main change\n");
    repo.stage_file("conflict.txt").unwrap();
    repo.commit("main commit", CommitOptions::default())
        .unwrap();

    // Trigger merge conflict
    let merge_out = tr.git_raw(&["merge", "side"]);
    assert!(!merge_out.status.success(), "expected merge conflict");

    let st = repo.status().unwrap();
    let conflicted: Vec<_> = st.conflicted_entries().collect();
    assert_eq!(conflicted.len(), 1);
    assert_eq!(conflicted[0].path, "conflict.txt");
    assert_eq!(
        conflicted[0].kind,
        EntryKind::Unmerged(ConflictKind::BothModified)
    );
    assert!(conflicted[0].is_conflicted());

    // Verify conflict stage blobs via persistent cat-file --batch
    assert_eq!(
        repo.read_index_stage_blob(1, "conflict.txt").unwrap(),
        Some(b"base line\n".to_vec())
    );
    assert_eq!(
        repo.read_index_stage_blob(2, "conflict.txt").unwrap(),
        Some(b"main change\n".to_vec())
    );
    assert_eq!(
        repo.read_index_stage_blob(3, "conflict.txt").unwrap(),
        Some(b"side change\n".to_vec())
    );
}

#[test]
fn status_ahead_behind_and_fetch_push_pull_against_bare_remote() {
    let workspace = TempDir::new().unwrap();
    let bare_path = workspace.path().join("remote.git");
    init_bare_repo(&bare_path);

    let clone_a_root = workspace.path().join("clone_a");
    let clone_b_root = workspace.path().join("clone_b");
    let hooks_a = workspace.path().join("hooks_a");
    let hooks_b = workspace.path().join("hooks_b");
    fs::create_dir_all(&clone_a_root).unwrap();
    fs::create_dir_all(&clone_b_root).unwrap();
    fs::create_dir_all(&hooks_a).unwrap();
    fs::create_dir_all(&hooks_b).unwrap();

    // Initialize clone A and push initial commit to bare remote
    let dir_a = TempDir::new().unwrap();
    let tr_a = TestRepo::from_existing(dir_a, clone_a_root.clone(), hooks_a, true);
    tr_a.git(&["remote", "add", "origin", bare_path.to_str().unwrap()]);
    tr_a.write("readme.md", "v1\n");
    let repo_a = tr_a.open();
    repo_a.stage_file("readme.md").unwrap();
    repo_a.commit("c1", CommitOptions::default()).unwrap();

    let mut push_progress = Vec::new();
    let push_out = repo_a
        .push(
            PushOptions {
                remote: Some("origin".into()),
                refspec: Some("main".into()),
                set_upstream: true,
                force_with_lease: false,
            },
            None,
            |line| push_progress.push(line.to_string()),
        )
        .unwrap();
    assert!(!push_out.stderr.is_empty() || !push_progress.is_empty());

    // Clone into clone B
    let out = Command::new("git")
        .args([
            "clone",
            bare_path.to_str().unwrap(),
            clone_b_root.to_str().unwrap(),
        ])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .output()
        .unwrap();
    assert!(out.status.success());

    let dir_b = TempDir::new().unwrap();
    let tr_b = TestRepo::from_existing(dir_b, clone_b_root, hooks_b, false);
    let repo_b = tr_b.open();

    // Clone A pushes 1 new commit
    tr_a.write("readme.md", "v2 from A\n");
    repo_a.stage_file("readme.md").unwrap();
    repo_a.commit("c2 from A", CommitOptions::default()).unwrap();
    repo_a
        .push(PushOptions::default(), None, |_| {})
        .unwrap();

    // Clone B creates 2 local commits on a different file, then fetches
    tr_b.write("b1.txt", "b1\n");
    repo_b.stage_file("b1.txt").unwrap();
    repo_b.commit("b1", CommitOptions::default()).unwrap();
    tr_b.write("b2.txt", "b2\n");
    repo_b.stage_file("b2.txt").unwrap();
    repo_b.commit("b2", CommitOptions::default()).unwrap();

    let mut fetch_lines = Vec::new();
    repo_b
        .fetch(FetchOptions::default(), None, |l| {
            fetch_lines.push(l.to_string())
        })
        .unwrap();
    assert!(!fetch_lines.is_empty());

    let st_b = repo_b.status().unwrap();
    assert_eq!(st_b.branch.head.as_deref(), Some("main"));
    assert_eq!(st_b.branch.upstream.as_deref(), Some("origin/main"));
    assert_eq!(st_b.branch.ahead, 2);
    assert_eq!(st_b.branch.behind, 1);

    // Check list_branches includes both local and remote branches
    let branches = repo_b.list_branches().unwrap();
    assert!(branches
        .iter()
        .any(|b| b.name == "main" && b.kind == BranchKind::Local && b.is_current));
    assert!(branches
        .iter()
        .any(|b| b.name == "origin/main" && b.kind == BranchKind::Remote));

    // Configure pull.rebase=false locally on clone B and test `pull`
    tr_b.git(&["config", "pull.rebase", "false"]);
    let mut pull_lines = Vec::new();
    repo_b
        .pull(None, |l| pull_lines.push(l.to_string()))
        .unwrap();
    assert_eq!(tr_b.read_bytes("readme.md"), b"v2 from A\n");
    let st_after_pull = repo_b.status().unwrap();
    assert_eq!(st_after_pull.branch.behind, 0);
    assert!(st_after_pull.branch.ahead >= 2);
}

#[test]
fn streaming_cancel_kills_running_push() {
    let workspace = TempDir::new().unwrap();
    let bare_path = workspace.path().join("slow_remote.git");
    init_bare_repo(&bare_path);

    // Install a slow pre-receive hook on the bare remote that signals start and sleeps
    let hook_path = bare_path.join("hooks/pre-receive");
    fs::write(
        &hook_path,
        "#!/bin/sh\necho 'HOOK_STARTED' >&2\nsleep 30\nexit 0\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let tr = TestRepo::new();
    tr.git(&["remote", "add", "origin", bare_path.to_str().unwrap()]);
    tr.write("a.txt", "hello\n");
    let repo = tr.open();
    repo.stage_file("a.txt").unwrap();
    repo.commit("init", CommitOptions::default()).unwrap();

    // 1. Pre-cancelled handle returns Cancelled immediately
    let pre_cancel = CancelHandle::new();
    pre_cancel.cancel();
    let err = repo
        .push(
            PushOptions {
                remote: Some("origin".into()),
                refspec: Some("main".into()),
                ..Default::default()
            },
            Some(&pre_cancel),
            |_| {},
        )
        .unwrap_err();
    assert!(matches!(err, GitError::Cancelled { .. }), "got: {err:?}");

    // 2. Cancel an active push once the remote hook starts running
    let cancel = CancelHandle::new();
    let cancel_clone = cancel.clone();
    let triggered = Arc::new(AtomicBool::new(false));
    let triggered_clone = triggered.clone();

    let start = Instant::now();
    let err = repo
        .push(
            PushOptions {
                remote: Some("origin".into()),
                refspec: Some("main".into()),
                ..Default::default()
            },
            Some(&cancel),
            move |line| {
                if line.contains("HOOK_STARTED") && !triggered_clone.swap(true, Ordering::SeqCst) {
                    cancel_clone.cancel();
                }
            },
        )
        .unwrap_err();

    let elapsed = start.elapsed();
    assert!(matches!(err, GitError::Cancelled { .. }), "got: {err:?}");
    assert!(
        triggered.load(Ordering::SeqCst),
        "expected HOOK_STARTED callback"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancellation took too long: {elapsed:?}"
    );
}

#[test]
fn log_paging_file_history_and_commit_details() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // Unborn repo returns empty page without error
    let empty_page = repo.log(&LogOptions::default()).unwrap();
    assert!(empty_page.commits.is_empty());
    assert!(!empty_page.has_more);

    // Commit 1 (root): create a.txt
    tr.write("a.txt", "v1\n");
    repo.stage_file("a.txt").unwrap();
    let c1 = repo.commit("c1 root", CommitOptions::default()).unwrap();

    // Commit 2: modify a.txt
    tr.write("a.txt", "v2\n");
    repo.stage_file("a.txt").unwrap();
    repo.commit("c2 edit a", CommitOptions::default()).unwrap();

    // Commit 3: unrelated file
    tr.write("other.txt", "other\n");
    repo.stage_file("other.txt").unwrap();
    repo.commit("c3 other", CommitOptions::default()).unwrap();

    // Commit 4: rename a.txt -> b.txt
    tr.git(&["mv", "a.txt", "b.txt"]);
    let c4 = repo
        .commit("c4 rename a to b", CommitOptions::default())
        .unwrap();

    // Commit 5: modify b.txt
    tr.write("b.txt", "v3\n");
    repo.stage_file("b.txt").unwrap();
    repo.commit("c5 edit b", CommitOptions::default()).unwrap();

    // Commit 6 & 7: branch + merge commit
    repo.create_and_switch_branch("feat", None).unwrap();
    tr.write("feat.txt", "feature\n");
    repo.stage_file("feat.txt").unwrap();
    repo.commit("c6 feat", CommitOptions::default()).unwrap();

    repo.switch_branch("main").unwrap();
    tr.write("main_only.txt", "main\n");
    repo.stage_file("main_only.txt").unwrap();
    repo.commit("c7 main", CommitOptions::default()).unwrap();

    tr.git(&["merge", "--no-ff", "feat", "-m", "c8 merge feat"]);

    // Verify paging (8 commits total)
    let p1 = repo.log(&LogOptions::paged(0, 3)).unwrap();
    assert_eq!(p1.commits.len(), 3);
    assert!(p1.has_more);
    assert_eq!(p1.commits[0].subject, "c8 merge feat");
    assert!(p1.commits[0].is_merge());

    let p2 = repo.log(&LogOptions::paged(3, 3)).unwrap();
    assert_eq!(p2.commits.len(), 3);
    assert!(p2.has_more);

    let p3 = repo.log(&LogOptions::paged(6, 3)).unwrap();
    assert_eq!(p3.commits.len(), 2);
    assert!(!p3.has_more);
    assert_eq!(p3.commits[1].oid, c1.oid);
    assert!(p3.commits[1].is_root());

    // File history with --follow tracks b.txt back through rename to a.txt (4 commits: c5, c4, c2, c1)
    let fh = repo.file_history("b.txt", 0, 20).unwrap();
    let subjects: Vec<&str> = fh.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(
        subjects,
        vec!["c5 edit b", "c4 rename a to b", "c2 edit a", "c1 root"]
    );

    // Commit detail: root commit
    let root_detail = repo.commit_detail(&c1.oid).unwrap();
    assert_eq!(root_detail.files.len(), 1);
    assert_eq!(root_detail.files[0].status, FileChangeKind::Added);
    assert_eq!(root_detail.files[0].path, "a.txt");
    let root_blobs = repo
        .commit_file_blobs(&root_detail, &root_detail.files[0])
        .unwrap();
    assert_eq!(root_blobs.old, None);
    assert_eq!(root_blobs.new, Some(b"v1\n".to_vec()));

    // Commit detail: rename commit
    let rename_detail = repo.commit_detail(&c4.oid).unwrap();
    assert_eq!(rename_detail.files.len(), 1);
    assert_eq!(rename_detail.files[0].status, FileChangeKind::Renamed);
    assert_eq!(rename_detail.files[0].orig_path.as_deref(), Some("a.txt"));
    assert_eq!(rename_detail.files[0].path, "b.txt");

    // Commit detail: merge commit diffed against first parent shows feat.txt added
    let merge_detail = repo.commit_detail("HEAD").unwrap();
    assert!(merge_detail.summary.is_merge());
    assert_eq!(merge_detail.files.len(), 1);
    assert_eq!(merge_detail.files[0].path, "feat.txt");
    assert_eq!(merge_detail.files[0].status, FileChangeKind::Added);
}

#[test]
fn cat_file_batch_reads_index_freshness_and_binary_detection() {
    let tr = TestRepo::new();
    let repo = tr.open();

    tr.write("text.txt", "hello world\n");
    tr.write_bytes("bin.dat", &[0x89, b'P', b'N', b'G', 0x00, 0x01, 0x02]);
    repo.stage_files(&["text.txt", "bin.dat"]).unwrap();
    let c1 = repo.commit("c1", CommitOptions::default()).unwrap();

    // Missing object returns Ok(None) and does not break persistent process
    assert_eq!(repo.read_head_blob("does_not_exist.txt").unwrap(), None);
    assert_eq!(repo.read_index_blob("does_not_exist.txt").unwrap(), None);

    // Valid reads on same persistent cat-file --batch process
    assert_eq!(
        repo.read_head_blob("text.txt").unwrap(),
        Some(b"hello world\n".to_vec())
    );
    assert_eq!(
        repo.read_index_blob("text.txt").unwrap(),
        Some(b"hello world\n".to_vec())
    );
    assert_eq!(
        repo.read_blob_at_rev(&c1.oid, "text.txt").unwrap(),
        Some(b"hello world\n".to_vec())
    );

    let bin = repo.read_head_blob("bin.dat").unwrap().unwrap();
    assert!(is_binary(&bin));
    assert!(!is_binary(b"hello UTF-8 \xe4\xb8\xad\xe6\x96\x87\n"));

    // Modify & stage EXTERNALLY (bypassing GitRepo) to prove index-stamp invalidation works!
    tr.write("text.txt", "updated externally\n");
    tr.git(&["add", "text.txt"]);
    assert_eq!(
        repo.read_index_blob("text.txt").unwrap(),
        Some(b"updated externally\n".to_vec())
    );
    assert_eq!(
        repo.read_head_blob("text.txt").unwrap(),
        Some(b"hello world\n".to_vec())
    );
}

fn numbered_lines(count: usize, eol: &str, trailing_eol: bool) -> String {
    let mut s = String::new();
    for i in 1..=count {
        s.push_str(&format!("line {i:02}"));
        if i < count || trailing_eol {
            s.push_str(eol);
        }
    }
    s
}

#[test]
fn hunk_stage_unstage_discard_among_multiple_hunks() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // 30 lines baseline
    let base = numbered_lines(30, "\n", true);
    tr.write("multi.txt", &base);
    repo.stage_file("multi.txt").unwrap();
    repo.commit("base 30 lines", CommitOptions::default())
        .unwrap();

    // Introduce 3 well-separated hunks with DIFFERENT line deltas:
    // Hunk 0 (near line 2): insert 3 extra lines (delta +3)
    // Hunk 1 (near line 15): modify line 15 (delta 0)
    // Hunk 2 (near line 28): delete lines 27 and 28 (delta -2)
    let mut lines: Vec<String> = (1..=30).map(|i| format!("line {i:02}\n")).collect();
    lines[1] = "line 02\ninserted A\ninserted B\ninserted C\n".to_string();
    lines[14] = "LINE 15 MODIFIED\n".to_string();
    lines[26] = String::new();
    lines[27] = String::new();
    let modified: String = lines.concat();
    tr.write("multi.txt", &modified);

    // Check layout has 3 hunks
    let blobs = repo.worktree_vs_index_blobs("multi.txt").unwrap();
    let layout = blobs.into_layout(DiffLayoutConfig::default());
    assert_eq!(layout.hunks().len(), 3);
    assert!(layout
        .side_by_side_rows()
        .iter()
        .any(|r| matches!(r, SideBySideRow::Collapsed(_))));

    // 1. Stage ONLY hunk 1 (middle hunk)
    repo.stage_hunk("multi.txt", 1, 3).unwrap();
    let index_after_h1 = String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(!index_after_h1.contains("inserted A"));
    assert!(index_after_h1.contains("LINE 15 MODIFIED\n"));
    assert!(index_after_h1.contains("line 27\n"));
    assert!(index_after_h1.contains("line 28\n"));

    // Remaining unstaged diff should have 2 hunks (hunk 0 insertion & hunk 1 deletion)
    let blobs2 = repo.worktree_vs_index_blobs("multi.txt").unwrap();
    let layout2 = blobs2.into_layout(DiffLayoutConfig::default());
    assert_eq!(layout2.hunks().len(), 2);

    // 2. Stage the second remaining hunk (deletion at bottom, shifted by +3 in worktree!)
    repo.stage_hunk("multi.txt", 1, 3).unwrap();
    let index_after_h2 = String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(!index_after_h2.contains("inserted A"));
    assert!(index_after_h2.contains("LINE 15 MODIFIED\n"));
    assert!(!index_after_h2.contains("line 27\n"));
    assert!(!index_after_h2.contains("line 28\n"));

    // 3. Stage the final remaining hunk (top insertion) -> worktree == index
    repo.stage_hunk("multi.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("multi.txt").unwrap().unwrap(),
        modified.as_bytes()
    );

    // 4. Now HEAD vs index has 3 hunks! Unstage ONLY hunk 2 (bottom deletion, shifted by +3!)
    repo.unstage_hunk("multi.txt", 2, 3).unwrap();
    let index_after_unstage_h2 =
        String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(index_after_unstage_h2.contains("inserted A\n"));
    assert!(index_after_unstage_h2.contains("LINE 15 MODIFIED\n"));
    assert!(index_after_unstage_h2.contains("line 27\n"));
    assert!(index_after_unstage_h2.contains("line 28\n"));

    // 5. Unstage hunk 0 (top insertion) -> ONLY middle modification remains staged!
    repo.unstage_hunk("multi.txt", 0, 3).unwrap();
    let index_after_unstage_h0 =
        String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(!index_after_unstage_h0.contains("inserted A"));
    assert!(index_after_unstage_h0.contains("LINE 15 MODIFIED\n"));
    assert!(index_after_unstage_h0.contains("line 27\n"));

    // 6. Unstage the last staged hunk -> index == HEAD; worktree still has all 3 changes!
    repo.unstage_hunk("multi.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("multi.txt").unwrap().unwrap(),
        base.as_bytes()
    );

    // 7. Discard ONLY hunk 2 (bottom deletion, shifted by +3!) from worktree
    repo.discard_hunk("multi.txt", 2, 3).unwrap();
    let wt_after_discard = String::from_utf8(tr.read_bytes("multi.txt")).unwrap();
    assert!(wt_after_discard.contains("inserted A\n"));
    assert!(wt_after_discard.contains("LINE 15 MODIFIED\n"));
    assert!(wt_after_discard.contains("line 27\n"));
    assert!(wt_after_discard.contains("line 28\n"));

    // 8. Multi-hunk selection: restore all 3 changes, stage hunks [0, 2] together skipping hunk 1
    tr.write("multi.txt", &modified);
    repo.stage_hunks("multi.txt", &[2, 0], 3).unwrap();
    let idx_multi = String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(idx_multi.contains("inserted A\n"));
    assert!(idx_multi.contains("line 15\n"));
    assert!(!idx_multi.contains("LINE 15 MODIFIED"));
    assert!(!idx_multi.contains("line 27\n"));

    // Unstage [0, 1] together -> back to HEAD
    repo.unstage_hunks("multi.txt", &[0, 1], 3).unwrap();
    assert_eq!(
        repo.read_index_blob("multi.txt").unwrap().unwrap(),
        base.as_bytes()
    );

    // Zero-context staging of middle hunk only
    repo.stage_hunk("multi.txt", 1, 0).unwrap();
    let idx_zero = String::from_utf8(repo.read_index_blob("multi.txt").unwrap().unwrap()).unwrap();
    assert!(!idx_zero.contains("inserted A"));
    assert!(idx_zero.contains("LINE 15 MODIFIED\n"));
    assert!(idx_zero.contains("line 27\n"));
}

#[test]
fn hunk_ops_no_newline_at_eof_edge_cases() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // Case 1: 4 lines with NO trailing newline; modify line 1 so line 4 (no-EOF-nl) is trailing context!
    tr.write("ctx_eof.txt", "line 1\nline 2\nline 3\nlast_no_nl");
    repo.stage_file("ctx_eof.txt").unwrap();
    repo.commit("c1", CommitOptions::default()).unwrap();

    tr.write("ctx_eof.txt", "LINE 1\nline 2\nline 3\nlast_no_nl");
    repo.stage_hunk("ctx_eof.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("ctx_eof.txt").unwrap().unwrap(),
        b"LINE 1\nline 2\nline 3\nlast_no_nl"
    );
    repo.unstage_hunk("ctx_eof.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("ctx_eof.txt").unwrap().unwrap(),
        b"line 1\nline 2\nline 3\nlast_no_nl"
    );
    repo.discard_hunk("ctx_eof.txt", 0, 3).unwrap();
    assert_eq!(
        tr.read_bytes("ctx_eof.txt"),
        b"line 1\nline 2\nline 3\nlast_no_nl"
    );

    // Case 2: 20 lines with NO trailing newline; modify hunk 0 (top) AND hunk 1 (last line, still no nl)
    let base_no_nl = numbered_lines(20, "\n", false);
    tr.write("two_eof.txt", &base_no_nl);
    repo.stage_file("two_eof.txt").unwrap();
    repo.commit("c2", CommitOptions::default()).unwrap();

    let mod_no_nl = base_no_nl
        .replacen("line 01", "LINE 01", 1)
        .replacen("line 20", "LINE 20", 1);
    assert!(!mod_no_nl.ends_with('\n'));
    tr.write("two_eof.txt", &mod_no_nl);

    // Stage ONLY hunk 1 (EOF without newline)
    repo.stage_hunk("two_eof.txt", 1, 3).unwrap();
    let idx = String::from_utf8(repo.read_index_blob("two_eof.txt").unwrap().unwrap()).unwrap();
    assert!(idx.starts_with("line 01\n"));
    assert!(idx.ends_with("LINE 20"));
    assert!(!idx.ends_with('\n'));

    // Unstage hunk 0 (which is the EOF hunk in HEAD..index)
    repo.unstage_hunk("two_eof.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("two_eof.txt").unwrap().unwrap(),
        base_no_nl.as_bytes()
    );

    // Case 3: Add trailing newline to a file that lacked one -> stage & unstage
    let mod_add_nl = format!("{base_no_nl}\n");
    tr.write("two_eof.txt", &mod_add_nl);
    repo.stage_hunk("two_eof.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("two_eof.txt").unwrap().unwrap(),
        mod_add_nl.as_bytes()
    );
    repo.unstage_hunk("two_eof.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("two_eof.txt").unwrap().unwrap(),
        base_no_nl.as_bytes()
    );

    // Case 4: Remove trailing newline from a file that had one -> stage, unstage, discard
    tr.write("has_nl.txt", "a\nb\nc\n");
    repo.stage_file("has_nl.txt").unwrap();
    repo.commit("c3", CommitOptions::default()).unwrap();
    tr.write("has_nl.txt", "a\nb\nc");
    repo.stage_hunk("has_nl.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("has_nl.txt").unwrap().unwrap(),
        b"a\nb\nc"
    );
    repo.unstage_hunk("has_nl.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("has_nl.txt").unwrap().unwrap(),
        b"a\nb\nc\n"
    );
    repo.discard_hunk("has_nl.txt", 0, 3).unwrap();
    assert_eq!(tr.read_bytes("has_nl.txt"), b"a\nb\nc\n");
}

#[test]
fn hunk_ops_preserve_crlf_and_crlf_without_eof_newline() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // CRLF file with 20 lines + trailing CRLF
    let base_crlf = numbered_lines(20, "\r\n", true);
    tr.write_bytes("win.txt", base_crlf.as_bytes());
    repo.stage_file("win.txt").unwrap();
    repo.commit("crlf base", CommitOptions::default()).unwrap();

    let mod_crlf = base_crlf
        .replacen("line 02\r\n", "LINE 02\r\nEXTRA CRLF\r\n", 1)
        .replacen("line 18\r\n", "LINE 18\r\n", 1);
    tr.write_bytes("win.txt", mod_crlf.as_bytes());

    // Stage ONLY hunk 1 (line 18) and verify exact CRLF bytes in index
    repo.stage_hunk("win.txt", 1, 3).unwrap();
    let expected_idx = base_crlf.replacen("line 18\r\n", "LINE 18\r\n", 1);
    assert_eq!(
        repo.read_index_blob("win.txt").unwrap().unwrap(),
        expected_idx.as_bytes()
    );

    // Unstage hunk 0 (line 18) -> back to exact CRLF baseline
    repo.unstage_hunk("win.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("win.txt").unwrap().unwrap(),
        base_crlf.as_bytes()
    );

    // Discard ONLY hunk 1 from worktree -> hunk 0 remains with exact CRLF
    repo.discard_hunk("win.txt", 1, 3).unwrap();
    let expected_wt = base_crlf.replacen("line 02\r\n", "LINE 02\r\nEXTRA CRLF\r\n", 1);
    assert_eq!(tr.read_bytes("win.txt"), expected_wt.as_bytes());

    // CRLF file WITHOUT trailing newline at EOF
    let base_crlf_no_nl = "first\r\nsecond\r\nlast_raw";
    tr.write_bytes("win_no_nl.txt", base_crlf_no_nl.as_bytes());
    repo.stage_file("win_no_nl.txt").unwrap();
    repo.commit("crlf no nl", CommitOptions::default()).unwrap();

    let mod_crlf_no_nl = "first\r\nsecond\r\nLAST_RAW";
    tr.write_bytes("win_no_nl.txt", mod_crlf_no_nl.as_bytes());
    repo.stage_hunk("win_no_nl.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("win_no_nl.txt").unwrap().unwrap(),
        mod_crlf_no_nl.as_bytes()
    );
    repo.unstage_hunk("win_no_nl.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("win_no_nl.txt").unwrap().unwrap(),
        base_crlf_no_nl.as_bytes()
    );
}

#[test]
fn hunk_ops_new_deleted_empty_and_utf8_files() {
    let tr = TestRepo::new();
    let repo = tr.open();

    // Commit a tracked empty file and a UTF-8 file with spaces
    tr.write("empty.txt", "");
    tr.write("中文 路径/测试 file.txt", &numbered_lines(15, "\n", true));
    tr.write("to_delete.txt", "bye 1\nbye 2\n");
    repo.stage_files(&["empty.txt", "中文 路径/测试 file.txt", "to_delete.txt"])
        .unwrap();
    repo.commit("init", CommitOptions::default()).unwrap();

    // 1. Tracked empty file -> non-empty -> stage & unstage hunk 0
    tr.write("empty.txt", "now has content\n");
    repo.stage_hunk("empty.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("empty.txt").unwrap().unwrap(),
        b"now has content\n"
    );
    repo.unstage_hunk("empty.txt", 0, 3).unwrap();
    assert_eq!(repo.read_index_blob("empty.txt").unwrap().unwrap(), b"");

    // 2. Untracked new file: stage_hunk(0) works via file fallback; discard_hunk refuses safely
    tr.write("brand_new.txt", "hello new\n");
    assert!(matches!(
        repo.discard_hunk("brand_new.txt", 0, 3),
        Err(GitError::InvalidArgument(_))
    ));
    repo.stage_hunk("brand_new.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("brand_new.txt").unwrap().unwrap(),
        b"hello new\n"
    );
    repo.unstage_hunk("brand_new.txt", 0, 3).unwrap();
    assert_eq!(repo.read_index_blob("brand_new.txt").unwrap(), None);

    // 3. Deleted tracked file: discard_hunk(0) restores, stage_hunk(0) stages deletion, unstage_hunk(0) unstages
    tr.remove("to_delete.txt");
    repo.discard_hunk("to_delete.txt", 0, 3).unwrap();
    assert_eq!(tr.read_bytes("to_delete.txt"), b"bye 1\nbye 2\n");

    tr.remove("to_delete.txt");
    repo.stage_hunk("to_delete.txt", 0, 3).unwrap();
    assert_eq!(repo.read_index_blob("to_delete.txt").unwrap(), None);
    repo.unstage_hunk("to_delete.txt", 0, 3).unwrap();
    assert_eq!(
        repo.read_index_blob("to_delete.txt").unwrap().unwrap(),
        b"bye 1\nbye 2\n"
    );

    // 4. UTF-8 path with spaces: stage only hunk 1 of 2
    let orig_utf8 = numbered_lines(15, "\n", true);
    let mod_utf8 = orig_utf8
        .replacen("line 01", "LINE 01", 1)
        .replacen("line 14", "LINE 14", 1);
    tr.write("中文 路径/测试 file.txt", &mod_utf8);
    repo.stage_hunk("中文 路径/测试 file.txt", 1, 3).unwrap();
    let idx_utf8 =
        String::from_utf8(repo.read_index_blob("中文 路径/测试 file.txt").unwrap().unwrap())
            .unwrap();
    assert!(idx_utf8.contains("line 01\n"));
    assert!(idx_utf8.contains("LINE 14\n"));

    // 5. Direct build_hunk_patch with FilePatchKind::NewFile & DeletedFile
    let new_patch = build_hunk_patch(
        "patched_new.txt",
        b"",
        b"created via patch\n",
        &[0],
        PatchOptions {
            context_lines: 3,
            direction: PatchDirection::Forward,
            kind: FilePatchKind::NewFile { mode: 0o100644 },
        },
    )
    .unwrap();
    let patch_text = String::from_utf8(new_patch).unwrap();
    assert!(patch_text.contains("new file mode 100644\n--- /dev/null\n+++ b/patched_new.txt\n"));

    let empty_new_patch = build_hunk_patch(
        "patched_empty.txt",
        b"",
        b"",
        &[],
        PatchOptions {
            context_lines: 3,
            direction: PatchDirection::Forward,
            kind: FilePatchKind::NewFile { mode: 0o100644 },
        },
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(empty_new_patch).unwrap(),
        "diff --git a/patched_empty.txt b/patched_empty.txt\nnew file mode 100644\n"
    );
}

#[test]
fn commit_amend_hooks_discard_and_branches() {
    let tr = TestRepo::new();
    let repo = tr.open();

    tr.write("a.txt", "hello\n");
    repo.stage_file("a.txt").unwrap();
    let c1 = repo
        .commit("first line\n\nbody paragraph", CommitOptions::default())
        .unwrap();
    assert_eq!(
        repo.last_commit_message().unwrap(),
        "first line\n\nbody paragraph"
    );

    // Amend commit message & add a file
    tr.write("b.txt", "world\n");
    repo.stage_file("b.txt").unwrap();
    let c1_amended = repo
        .commit(
            "amended subject\n\namended body",
            CommitOptions {
                amend: true,
                allow_empty: false,
            },
        )
        .unwrap();
    assert_ne!(c1.oid, c1_amended.oid);
    assert_eq!(
        repo.last_commit_message().unwrap(),
        "amended subject\n\namended body"
    );
    assert_eq!(repo.log(&LogOptions::default()).unwrap().commits.len(), 1);

    // Failing pre-commit hook stderr is returned verbatim
    let hook = tr.empty_hooks.join("pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\necho 'CUSTOM_HOOK_ERROR: lint failed on line 42' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    tr.write("c.txt", "trigger hook\n");
    repo.stage_file("c.txt").unwrap();
    let hook_err = repo.commit("should fail", CommitOptions::default()).unwrap_err();
    assert!(
        hook_err
            .stderr()
            .unwrap_or_default()
            .contains("CUSTOM_HOOK_ERROR: lint failed on line 42"),
        "expected verbatim hook stderr, got: {hook_err:?}"
    );
    fs::remove_file(&hook).unwrap();
    repo.unstage_file("c.txt").unwrap();

    // discard_file with explicit remove_if_untracked flag
    assert!(repo.discard_file("c.txt", false).is_err());
    assert!(tr.root.join("c.txt").exists());
    repo.discard_file("c.txt", true).unwrap();
    assert!(!tr.root.join("c.txt").exists());

    // discard_file on tracked file restores from index
    tr.write("a.txt", "dirty\n");
    repo.discard_file("a.txt", false).unwrap();
    assert_eq!(tr.read_bytes("a.txt"), b"hello\n");

    // Branch create, switch, and detached HEAD
    repo.create_and_switch_branch("feature/test", None).unwrap();
    assert_eq!(
        repo.current_branch().unwrap().as_deref(),
        Some("feature/test")
    );
    repo.switch_branch("main").unwrap();
    assert_eq!(repo.current_branch().unwrap().as_deref(), Some("main"));

    let branches = repo.list_branches().unwrap();
    assert_eq!(branches.len(), 2);
    assert!(branches.iter().any(|b| b.name == "main" && b.is_current));
    assert!(branches
        .iter()
        .any(|b| b.name == "feature/test" && !b.is_current));

    // Detached HEAD
    tr.git(&["checkout", "--detach", "HEAD"]);
    assert_eq!(repo.current_branch().unwrap(), None);
    assert!(repo.status().unwrap().branch.detached);
}

#[test]
fn blame_groups_authors_revisions_and_uncommitted_lines() {
    let tr = TestRepo::new();
    let repo = tr.open();

    tr.write("code.rs", "fn a() {}\nfn b() {}\n\nfn c() {}\n");
    repo.stage_file("code.rs").unwrap();
    tr.git(&["config", "user.name", "Alice"]);
    tr.git(&["config", "user.email", "alice@example.com"]);
    let c1 = repo.commit("add initial functions", CommitOptions::default()).unwrap();

    tr.write("code.rs", "fn a() {}\nfn b_v2() {}\n\nfn c() {}\n");
    repo.stage_file("code.rs").unwrap();
    tr.git(&["config", "user.name", "Bob"]);
    tr.git(&["config", "user.email", "bob@example.com"]);
    let c2 = repo.commit("update fn b", CommitOptions::default()).unwrap();

    // Uncommitted edit on line 4
    tr.write("code.rs", "fn a() {}\nfn b_v2() {}\n\nfn c_dirty() {}\n");

    // Blame worktree
    let blame_wt = repo.blame("code.rs", None).unwrap();
    assert_eq!(blame_wt.lines.len(), 4);
    assert_eq!(blame_wt.lines[0].author, "Alice");
    assert_eq!(blame_wt.lines[0].summary, "add initial functions");
    assert_eq!(blame_wt.lines[0].content, "fn a() {}");
    assert_eq!(blame_wt.lines[1].author, "Bob");
    assert_eq!(blame_wt.lines[1].commit_oid, c2.oid);
    assert_eq!(blame_wt.lines[2].author, "Alice");
    assert_eq!(blame_wt.lines[2].content, "");
    assert_eq!(blame_wt.lines[3].author, "Not Committed Yet");

    assert_eq!(blame_wt.groups.len(), 4);
    assert_eq!(blame_wt.groups[0].line_range, 0..1);
    assert_eq!(blame_wt.groups[0].commit.oid, c1.oid);
    assert_eq!(blame_wt.groups[1].line_range, 1..2);
    assert_eq!(blame_wt.groups[1].commit.oid, c2.oid);
    assert_eq!(blame_wt.groups[2].line_range, 2..3);
    assert_eq!(blame_wt.groups[2].commit.oid, c1.oid);
    assert_eq!(blame_wt.groups[3].line_range, 3..4);
    assert!(blame_wt.groups[3].commit.is_uncommitted);

    // Blame at HEAD merges lines 3 & 4 back under Alice
    let blame_head = repo.blame("code.rs", Some("HEAD")).unwrap();
    assert_eq!(blame_head.groups.len(), 3);
    assert_eq!(blame_head.groups[2].line_range, 2..4);
    assert_eq!(blame_head.groups[2].commit.author, "Alice");
    assert_eq!(blame_head.groups[2].commit.author_mail, "alice@example.com");
}

#[test]
fn oversized_files_are_refused_before_loading() {
    let tr = TestRepo::new();
    let repo = tr.open();
    let limit = MAX_DIFF_FILE_BYTES as usize;
    let big_line = "x".repeat(1023) + "\n";
    let big = big_line.repeat(limit / big_line.len() + 1);
    assert!(big.len() > limit);

    tr.write("small.txt", "a\n");
    tr.write("big.txt", "a\n");
    repo.stage_file("small.txt").unwrap();
    repo.stage_file("big.txt").unwrap();
    repo.commit("init", CommitOptions::default()).unwrap();

    let assert_too_large = |res: Result<(), GitError>, what: &str| match res {
        Err(GitError::FileTooLarge { path, size, limit: l }) => {
            assert_eq!(path, "big.txt", "{what}");
            assert_eq!(size, big.len() as u64, "{what}");
            assert_eq!(l, MAX_DIFF_FILE_BYTES, "{what}");
        }
        other => panic!("{what}: expected FileTooLarge, got {other:?}"),
    };

    // Worktree too large: unstaged diff, hunk staging / discarding and worktree blame refuse.
    tr.write("big.txt", &big);
    assert_too_large(repo.worktree_vs_index_blobs("big.txt").map(drop), "worktree diff");
    assert_too_large(repo.stage_hunks("big.txt", &[0], 3), "stage hunks");
    assert_too_large(repo.discard_hunks("big.txt", &[0], 3), "discard hunks");
    assert_too_large(repo.blame("big.txt", None).map(drop), "worktree blame");
    assert_eq!(tr.read_bytes("big.txt").len(), big.len());

    // Index too large: staged diff and unstage refuse; committed version is too large too.
    repo.stage_file("big.txt").unwrap();
    assert_eq!(repo.object_size(":big.txt").unwrap(), Some(big.len() as u64));
    assert_too_large(repo.index_vs_head_blobs("big.txt").map(drop), "staged diff");
    assert_too_large(repo.unstage_hunks("big.txt", &[0], 3), "unstage hunks");
    let c2 = repo.commit("grow", CommitOptions::default()).unwrap();
    let detail = repo.commit_detail(&c2.oid).unwrap();
    let file = detail.files.iter().find(|f| f.path == "big.txt").unwrap();
    assert_too_large(repo.commit_file_blobs(&detail, file).map(drop), "commit diff");
    assert_too_large(repo.blame("big.txt", Some("HEAD")).map(drop), "blame at HEAD");

    // Small files are unaffected; missing objects report no size.
    tr.write("small.txt", "a\nb\n");
    let blobs = repo.worktree_vs_index_blobs("small.txt").unwrap();
    assert_eq!(blobs.old.as_deref(), Some(&b"a\n"[..]));
    assert!(repo.blame("small.txt", None).is_ok());
    assert_eq!(repo.object_size("HEAD:missing.txt").unwrap(), None);
}

#[test]
fn gutter_markers_against_index_matches_live_edits() {
    let tr = TestRepo::new();
    let repo = tr.open();

    tr.write("edit.rs", "a\nb\nc\nd\n");
    repo.stage_file("edit.rs").unwrap();

    // Live buffer deletes "a", modifies "c" -> "C", adds "e" at end
    let markers = repo
        .gutter_markers_against_index("edit.rs", "b\nC\nd\ne\n")
        .unwrap();
    assert_eq!(
        markers,
        vec![
            GutterMarker::Deleted {
                after_line: None,
                boundary_index: 0,
                deleted_line_count: 1,
            },
            GutterMarker::Modified { lines: 1..2 },
            GutterMarker::Added { lines: 3..4 },
        ]
    );
}

#[test]
fn concurrent_writes_are_serialized_without_index_lock_races() {
    let tr = TestRepo::new();
    for i in 0..8 {
        tr.write(&format!("f{i}.txt"), &format!("content {i}\n"));
    }

    // Open two independent GitRepo handles to the same repository and stage files
    // concurrently from 8 threads while reading status and blobs.
    let repo1 = tr.open();
    let repo2 = tr.open();

    std::thread::scope(|s| {
        for i in 0..8 {
            let r = if i % 2 == 0 {
                repo1.clone()
            } else {
                repo2.clone()
            };
            s.spawn(move || {
                r.stage_file(&format!("f{i}.txt")).unwrap();
                let _ = r.status().unwrap();
                let blob = r.read_index_blob(&format!("f{i}.txt")).unwrap();
                assert_eq!(blob, Some(format!("content {i}\n").into_bytes()));
            });
        }
    });

    let st = repo1.status().unwrap();
    assert_eq!(st.staged_entries().count(), 8);
}

#[test]
fn list_remotes_handles_empty_single_and_multiple_remotes() {
    let tr = TestRepo::new();
    let repo = tr.open();

    assert!(repo.list_remotes().unwrap().is_empty());

    tr.git(&["remote", "add", "upstream", "https://example.com/upstream.git"]);
    assert_eq!(repo.list_remotes().unwrap(), vec!["upstream".to_string()]);

    tr.git(&["remote", "add", "fork", "https://example.com/fork.git"]);
    let mut remotes = repo.list_remotes().unwrap();
    remotes.sort();
    assert_eq!(remotes, vec!["fork".to_string(), "upstream".to_string()]);
}
