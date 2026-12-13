use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};

use crate::error::GitError;

/// Configuration for spawning `git` commands.
#[derive(Debug, Clone)]
pub struct GitConfig {
    /// Path or executable name of the `git` binary (defaults to `"git"`).
    pub git_binary: PathBuf,
    /// Additional environment variables applied to every spawned `git` process.
    ///
    /// Useful for hermetic test environments (e.g. `GIT_CONFIG_GLOBAL=/dev/null`,
    /// `GIT_CONFIG_NOSYSTEM=1`).
    pub extra_env: Vec<(OsString, OsString)>,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            git_binary: PathBuf::from("git"),
            extra_env: Vec::new(),
        }
    }
}

impl GitConfig {
    /// Creates a default config using `"git"` from `PATH`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Overrides the `git` executable path.
    pub fn with_git_binary(mut self, binary: impl Into<PathBuf>) -> Self {
        self.git_binary = binary.into();
        self
    }

    /// Appends an environment variable passed to every spawned `git` process.
    pub fn with_env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.extra_env.push((key.into(), value.into()));
        self
    }
}

/// Raw captured stdout/stderr bytes from a completed `git` subprocess.
#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// Lossy UTF-8 decoding of stdout.
    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// Lossy UTF-8 decoding of stderr.
    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// Thread-safe handle to cancel a running streaming `git` operation (`fetch`, `pull`, `push`).
///
/// Calling [`CancelHandle::cancel`] from any thread immediately kills the active `git`
/// subprocess (and its entire process group on Unix, terminating child helpers like
/// `ssh` or `git-remote-http`). Safe to call before, during, or after command execution.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle {
    inner: Arc<CancelInner>,
}

#[derive(Debug, Default)]
struct CancelInner {
    cancelled: AtomicBool,
    active_pid: Mutex<Option<u32>>,
}

impl CancelHandle {
    /// Creates a new, uncancelled handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the associated operation and terminates any running child process.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        let guard = self
            .inner
            .active_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(pid) = *guard {
            kill_process_tree(pid);
        }
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::SeqCst)
    }

    fn register_pid(&self, pid: u32) -> bool {
        let mut guard = self
            .inner
            .active_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.inner.cancelled.load(Ordering::SeqCst) {
            kill_process_tree(pid);
            return false;
        }
        *guard = Some(pid);
        true
    }

    fn clear_pid(&self) {
        let mut guard = self
            .inner
            .active_pid
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }
}

#[cfg(unix)]
fn kill_process_tree(pid: u32) {
    let pgid = -(pid as libc::pid_t);
    unsafe {
        // Kill the child's entire process group (created via setpgid(0, 0)),
        // plus the direct pid as a fallback.
        libc::kill(pgid, libc::SIGKILL);
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_process_tree(_pid: u32) {
    // Non-Unix platforms fall back to cancelling before spawn or via child kill.
}

/// Checks whether the default `git` binary is available and returns its version line.
pub fn check_git_available() -> Result<String, GitError> {
    check_git_available_with_config(&GitConfig::default())
}

/// Checks whether the configured `git` binary is available and returns its version line.
pub fn check_git_available_with_config(config: &GitConfig) -> Result<String, GitError> {
    let mut cmd = Command::new(&config.git_binary);
    cmd.arg("--version")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &config.extra_env {
        cmd.env(k, v);
    }

    let output = cmd.output().map_err(map_spawn_error)?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            command: "git --version".to_string(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamLock {
    /// Holds the per-repo `write_lock` (for operations touching index/worktree, e.g. `pull`).
    Write,
    /// Holds the per-repo `remote_lock` (for ref-only remote ops, e.g. `fetch`, `push`).
    Remote,
}

/// Process-wide registry of per-repository locks keyed by canonical `git_dir`, ensuring
/// write serialization even if multiple `GitRepo` handles are opened for the same repo.
struct RepoLocks {
    write_lock: Arc<Mutex<()>>,
    remote_lock: Arc<Mutex<()>>,
}

static REPO_LOCK_REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Weak<RepoLocks>>>> = OnceLock::new();

fn acquire_repo_locks(git_dir: &Path) -> Arc<RepoLocks> {
    let key = std::fs::canonicalize(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
    let registry = REPO_LOCK_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = registry.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    // Opportunistically prune dead weak entries.
    map.retain(|_, v| v.strong_count() > 0);
    let locks = Arc::new(RepoLocks {
        write_lock: Arc::new(Mutex::new(())),
        remote_lock: Arc::new(Mutex::new(())),
    });
    map.insert(key, Arc::downgrade(&locks));
    locks
}

/// Low-level `git` CLI runner bound to a discovered repository worktree.
#[derive(Clone)]
pub(crate) struct GitRunner {
    worktree_root: PathBuf,
    git_dir: PathBuf,
    config: GitConfig,
    locks: Arc<RepoLocks>,
}

impl std::fmt::Debug for GitRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitRunner")
            .field("worktree_root", &self.worktree_root)
            .field("git_dir", &self.git_dir)
            .field("git_binary", &self.config.git_binary)
            .finish()
    }
}

impl GitRunner {
    /// Discovers the repository worktree root and `.git` directory containing `path`.
    pub(crate) fn discover(path: &Path, config: GitConfig) -> Result<Self, GitError> {
        let start_dir = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        if !start_dir.exists() {
            return Err(GitError::NotARepository {
                path: path.to_path_buf(),
            });
        }

        let mut cmd = Command::new(&config.git_binary);
        cmd.current_dir(start_dir)
            .args(["rev-parse", "--show-toplevel", "--git-dir"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &config.extra_env {
            cmd.env(k, v);
        }

        let output = cmd.output().map_err(map_spawn_error)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let lower = stderr.to_ascii_lowercase();
            if lower.contains("not a git repository") || lower.contains("must be run in a work tree")
            {
                return Err(GitError::NotARepository {
                    path: path.to_path_buf(),
                });
            }
            return Err(GitError::CommandFailed {
                command: "git rev-parse --show-toplevel --git-dir".to_string(),
                exit_code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr,
            });
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut lines = stdout.lines();
        let toplevel_str = lines.next().ok_or_else(|| GitError::ParseError {
            context: "rev-parse".into(),
            message: "missing --show-toplevel line".into(),
        })?;
        let git_dir_str = lines.next().ok_or_else(|| GitError::ParseError {
            context: "rev-parse".into(),
            message: "missing --git-dir line".into(),
        })?;

        let worktree_root = PathBuf::from(toplevel_str);
        let raw_git_dir = PathBuf::from(git_dir_str);
        let git_dir = if raw_git_dir.is_absolute() {
            raw_git_dir
        } else {
            start_dir.join(raw_git_dir)
        };

        let locks = acquire_repo_locks(&git_dir);

        Ok(Self {
            worktree_root,
            git_dir,
            config,
            locks,
        })
    }

    pub(crate) fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    pub(crate) fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    pub(crate) fn config(&self) -> &GitConfig {
        &self.config
    }

    pub(crate) fn lock_write(&self) -> MutexGuard<'_, ()> {
        self.locks
            .write_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn build_command<I, S>(&self, args: I, is_read: bool) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut cmd = Command::new(&self.config.git_binary);
        cmd.current_dir(&self.worktree_root)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        if is_read {
            cmd.env("GIT_OPTIONAL_LOCKS", "0");
        }
        for (k, v) in &self.config.extra_env {
            cmd.env(k, v);
        }
        cmd
    }

    /// Runs a read-only `git` command with `GIT_OPTIONAL_LOCKS=0`.
    pub(crate) fn run_read<I, S>(&self, args: I) -> Result<CommandOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args_vec: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let (code, output) = self.run_raw(&args_vec, true, None)?;
        if code == Some(0) {
            Ok(output)
        } else {
            Err(command_failed(&args_vec, code, output))
        }
    }

    /// Runs a read-only `git` command and returns `(exit_code, output)` without treating
    /// non-zero exit codes as an immediate error.
    pub(crate) fn run_read_status<I, S>(&self, args: I) -> Result<(Option<i32>, CommandOutput), GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args_vec: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        self.run_raw(&args_vec, true, None)
    }

    /// Runs a write `git` command serialized under the repository's write mutex.
    pub(crate) fn run_write<I, S>(&self, args: I) -> Result<CommandOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let _guard = self.lock_write();
        self.run_write_locked(&_guard, args)
    }

    /// Runs a write `git` command when the caller already holds the repository write mutex.
    pub(crate) fn run_write_locked<I, S>(
        &self,
        _guard: &MutexGuard<'_, ()>,
        args: I,
    ) -> Result<CommandOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args_vec: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let (code, output) = self.run_raw(&args_vec, false, None)?;
        if code == Some(0) {
            Ok(output)
        } else {
            Err(command_failed(&args_vec, code, output))
        }
    }

    /// Runs a write `git` command with stdin while the caller already holds the write mutex.
    pub(crate) fn run_write_with_stdin_locked<I, S>(
        &self,
        _guard: &MutexGuard<'_, ()>,
        args: I,
        stdin_bytes: &[u8],
    ) -> Result<CommandOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args_vec: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        let (code, output) = self.run_raw(&args_vec, false, Some(stdin_bytes))?;
        if code == Some(0) {
            Ok(output)
        } else {
            Err(command_failed(&args_vec, code, output))
        }
    }

    fn run_raw(
        &self,
        args: &[OsString],
        is_read: bool,
        stdin_bytes: Option<&[u8]>,
    ) -> Result<(Option<i32>, CommandOutput), GitError> {
        let mut cmd = self.build_command(args, is_read);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        if let Some(input) = stdin_bytes {
            cmd.stdin(Stdio::piped());
            let mut child = cmd.spawn().map_err(map_spawn_error)?;
            let mut child_stdin = child.stdin.take();
            let mut child_stdout = child.stdout.take();
            let mut child_stderr = child.stderr.take();

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();

            // Write stdin and drain stdout & stderr concurrently to prevent OS pipe deadlocks.
            let (write_res, stdout_res, stderr_res) = std::thread::scope(|s| {
                let writer = s.spawn(move || -> io::Result<()> {
                    if let Some(mut pipe) = child_stdin.take() {
                        match pipe.write_all(input) {
                            Ok(()) => {}
                            // Child may exit early (e.g. invalid patch) and close stdin;
                            // ignore BrokenPipe so we report git's actual stderr error.
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(())
                });

                let out_reader = s.spawn(|| -> io::Result<()> {
                    if let Some(mut pipe) = child_stdout.take() {
                        pipe.read_to_end(&mut stdout)?;
                    }
                    Ok(())
                });

                let err_res = if let Some(mut pipe) = child_stderr.take() {
                    pipe.read_to_end(&mut stderr).map(|_| ())
                } else {
                    Ok(())
                };

                let w_res = writer.join().unwrap_or_else(|_| {
                    Err(io::Error::other("stdin writer thread panicked"))
                });
                let o_res = out_reader.join().unwrap_or_else(|_| {
                    Err(io::Error::other("stdout reader thread panicked"))
                });

                (w_res, o_res, err_res)
            });

            let status = child.wait()?;
            write_res?;
            stdout_res?;
            stderr_res?;

            Ok((status.code(), CommandOutput { stdout, stderr }))
        } else {
            cmd.stdin(Stdio::null());
            let output = cmd.output().map_err(map_spawn_error)?;
            Ok((
                output.status.code(),
                CommandOutput {
                    stdout: output.stdout,
                    stderr: output.stderr,
                },
            ))
        }
    }

    /// Spawns a `git` command with live stderr progress streaming (splitting on `\r` and `\n`)
    /// and cancellation support via `cancel`.
    pub(crate) fn run_streaming<I, S, F>(
        &self,
        args: I,
        lock_kind: StreamLock,
        cancel: Option<&CancelHandle>,
        mut on_progress: F,
    ) -> Result<CommandOutput, GitError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
        F: FnMut(&str),
    {
        let args_vec: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();

        if let Some(c) = cancel
            && c.is_cancelled()
        {
            return Err(GitError::Cancelled {
                command: format_command(&args_vec),
            });
        }

        let _guard = match lock_kind {
            StreamLock::Write => self
                .locks
                .write_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
            StreamLock::Remote => self
                .locks
                .remote_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        };

        if let Some(c) = cancel
            && c.is_cancelled()
        {
            return Err(GitError::Cancelled {
                command: format_command(&args_vec),
            });
        }

        let mut cmd = self.build_command(&args_vec, false);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put git in its own process group so cancelling kills ssh / remote helpers too.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }

        let mut child = cmd.spawn().map_err(map_spawn_error)?;
        let pid = child.id();

        if let Some(c) = cancel
            && !c.register_pid(pid)
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(GitError::Cancelled {
                command: format_command(&args_vec),
            });
        }

        let mut child_stdout = child.stdout.take();
        let mut child_stderr = child.stderr.take();
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let (stdout_res, stderr_res) = std::thread::scope(|s| {
            let out_handle = s.spawn(|| -> io::Result<()> {
                if let Some(mut pipe) = child_stdout.take() {
                    pipe.read_to_end(&mut stdout)?;
                }
                Ok(())
            });

            let err_res = if let Some(mut pipe) = child_stderr.take() {
                stream_stderr_lines(&mut pipe, &mut stderr, &mut on_progress)
            } else {
                Ok(())
            };

            let out_res = out_handle.join().unwrap_or_else(|_| {
                Err(io::Error::other("stdout reader thread panicked"))
            });
            (out_res, err_res)
        });

        let status = child.wait()?;
        if let Some(c) = cancel {
            c.clear_pid();
        }

        if let Some(c) = cancel
            && c.is_cancelled()
        {
            return Err(GitError::Cancelled {
                command: format_command(&args_vec),
            });
        }

        stdout_res?;
        stderr_res?;

        let output = CommandOutput { stdout, stderr };
        if status.success() {
            Ok(output)
        } else {
            Err(command_failed(&args_vec, status.code(), output))
        }
    }
}

/// Reads stderr incrementally, preserving raw bytes in `raw_stderr` while emitting
/// each `\r`- or `\n`-delimited progress line immediately to `on_progress`.
fn stream_stderr_lines<R: Read, F: FnMut(&str)>(
    reader: &mut R,
    raw_stderr: &mut Vec<u8>,
    on_progress: &mut F,
) -> io::Result<()> {
    let mut chunk = [0u8; 4096];
    let mut line_buf = Vec::new();

    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        let slice = &chunk[..n];
        raw_stderr.extend_from_slice(slice);

        for &b in slice {
            if b == b'\r' || b == b'\n' {
                if !line_buf.is_empty() {
                    let line = String::from_utf8_lossy(&line_buf);
                    on_progress(line.as_ref());
                    line_buf.clear();
                }
            } else {
                line_buf.push(b);
            }
        }
    }

    if !line_buf.is_empty() {
        let line = String::from_utf8_lossy(&line_buf);
        on_progress(line.as_ref());
    }

    Ok(())
}

pub(crate) fn map_spawn_error(err: io::Error) -> GitError {
    if err.kind() == io::ErrorKind::NotFound {
        GitError::GitNotFound
    } else {
        GitError::Io(err)
    }
}

fn format_command(args: &[OsString]) -> String {
    let mut out = String::from("git");
    for arg in args {
        out.push(' ');
        out.push_str(&arg.to_string_lossy());
    }
    out
}

fn command_failed(args: &[OsString], exit_code: Option<i32>, output: CommandOutput) -> GitError {
    GitError::CommandFailed {
        command: format_command(args),
        exit_code,
        stdout: output.stdout_string(),
        stderr: output.stderr_string(),
    }
}
