use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::error::GitError;
use crate::runner::{GitRunner, map_spawn_error};

/// Number of leading bytes scanned for NUL to classify a blob as binary
/// (matches git's `FIRST_FEW_BYTES = 8000` in `xdiff-interface.c`).
const BINARY_CHECK_BYTES: usize = 8000;

/// Returns `true` if `data` appears to be binary (contains a NUL byte in the first 8000 bytes).
pub fn is_binary(data: &[u8]) -> bool {
    let prefix = &data[..data.len().min(BINARY_CHECK_BYTES)];
    prefix.contains(&0)
}

/// A git object read from `git cat-file --batch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobObject {
    /// Full 40-character (or SHA-256) hex object ID.
    pub oid: String,
    /// Git object type (e.g. `"blob"`, `"tree"`, `"commit"`).
    pub object_type: String,
    /// Raw object contents.
    pub data: Vec<u8>,
}

impl BlobObject {
    /// Returns `true` if the object content appears to be binary.
    pub fn is_binary(&self) -> bool {
        is_binary(&self.data)
    }
}

/// Snapshot of `.git/index` metadata used to detect external or internal index updates.
///
/// `git cat-file --batch` caches the parsed index file in memory for its lifetime, so
/// whenever `.git/index` changes (atomically replaced by git via rename), we restart
/// the batch process before answering index queries (`:path`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
}

fn read_index_stamp(git_dir: &Path) -> Option<IndexStamp> {
    let meta = fs::metadata(git_dir.join("index")).ok()?;
    #[cfg(unix)]
    let ino = {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    };
    Some(IndexStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino,
    })
}

struct CatFileProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    /// Index file stamp observed when this process was spawned (or when index was first loaded).
    index_stamp: Option<IndexStamp>,
    /// Whether this process has served an index (`:...`) query and may hold cached index state.
    loaded_index: bool,
}

impl CatFileProcess {
    fn spawn(runner: &GitRunner) -> Result<Self, GitError> {
        let index_stamp = read_index_stamp(runner.git_dir());
        let mut cmd = runner.build_command(["cat-file", "--batch"], true);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(map_spawn_error)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("failed to capture cat-file stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture cat-file stdout"))?;

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            index_stamp,
            loaded_index: false,
        })
    }

    fn query(&mut self, spec: &str) -> Result<Option<BlobObject>, QueryError> {
        if spec.starts_with(':') {
            self.loaded_index = true;
        }

        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| QueryError::BrokenPipe(io::Error::other("cat-file stdin closed")))?;

        writeln!(stdin, "{spec}").map_err(QueryError::BrokenPipe)?;
        stdin.flush().map_err(QueryError::BrokenPipe)?;

        let mut header = String::new();
        let n = self
            .stdout
            .read_line(&mut header)
            .map_err(QueryError::BrokenPipe)?;
        if n == 0 {
            return Err(QueryError::BrokenPipe(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cat-file --batch exited unexpectedly",
            )));
        }

        let trimmed = header.trim_end_matches(['\r', '\n']);

        // Missing or excluded object: "<spec> missing"
        if let Some(rest) = trimmed.strip_prefix(spec)
            && (rest == " missing" || rest == " excluded")
        {
            return Ok(None);
        }
        if trimmed.ends_with(" missing") && trimmed.len() > " missing".len() {
            // Double check it's not a valid "<oid> <type> <size>" line (whose 3rd token is numeric).
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 3 || parts[2].parse::<usize>().is_err() {
                return Ok(None);
            }
        }
        if trimmed.ends_with(" ambiguous") {
            return Err(QueryError::Protocol(format!(
                "ambiguous object specification `{spec}`"
            )));
        }

        let mut parts = trimmed.split_whitespace();
        let oid = parts
            .next()
            .ok_or_else(|| QueryError::Protocol(format!("malformed header: {trimmed}")))?;
        let object_type = parts
            .next()
            .ok_or_else(|| QueryError::Protocol(format!("malformed header: {trimmed}")))?;
        let size_str = parts
            .next()
            .ok_or_else(|| QueryError::Protocol(format!("malformed header: {trimmed}")))?;
        let size: usize = size_str
            .parse()
            .map_err(|_| QueryError::Protocol(format!("invalid object size `{size_str}`")))?;

        let mut data = vec![0u8; size];
        self.stdout
            .read_exact(&mut data)
            .map_err(QueryError::BrokenPipe)?;

        // Every object payload is terminated by a single LF.
        let mut nl = [0u8; 1];
        self.stdout
            .read_exact(&mut nl)
            .map_err(QueryError::BrokenPipe)?;
        if nl[0] != b'\n' {
            return Err(QueryError::Protocol(
                "missing trailing newline after cat-file payload".into(),
            ));
        }

        Ok(Some(BlobObject {
            oid: oid.to_string(),
            object_type: object_type.to_string(),
            data,
        }))
    }
}

impl Drop for CatFileProcess {
    fn drop(&mut self) {
        // Closing stdin signals `git cat-file --batch` to exit cleanly.
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

enum QueryError {
    BrokenPipe(io::Error),
    Protocol(String),
}

/// Persistent, lazy-started `git cat-file --batch` reader.
///
/// Thread-safe via an internal mutex; restarts automatically if the child dies or if
/// `.git/index` changes between index queries.
pub(crate) struct BlobReader {
    runner: GitRunner,
    process: Mutex<Option<CatFileProcess>>,
}

impl BlobReader {
    pub(crate) fn new(runner: GitRunner) -> Self {
        Self {
            runner,
            process: Mutex::new(None),
        }
    }

    /// Drops the active `cat-file --batch` process so the next query starts fresh.
    pub(crate) fn invalidate(&self) {
        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    /// Reads any git object by rev/object spec (e.g. `HEAD:src/main.rs`, `:Cargo.toml`,
    /// `<sha>:path`). Returns `Ok(None)` when the object does not exist.
    pub(crate) fn read_object(&self, spec: &str) -> Result<Option<BlobObject>, GitError> {
        if spec.is_empty() || spec.contains(['\n', '\r', '\0']) {
            return Err(GitError::InvalidArgument(format!(
                "invalid git object spec: {spec:?}"
            )));
        }

        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());

        // If querying the index (`:...`), verify `.git/index` has not changed since the
        // persistent cat-file process loaded it.
        if spec.starts_with(':')
            && let Some(proc) = guard.as_ref()
        {
            let current_stamp = read_index_stamp(self.runner.git_dir());
            if proc.loaded_index && current_stamp != proc.index_stamp {
                *guard = None;
            }
        }

        // Try once with the existing (or lazily spawned) process; on I/O failure restart once.
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(CatFileProcess::spawn(&self.runner)?);
            }
            let proc = guard.as_mut().expect("process just spawned");
            match proc.query(spec) {
                Ok(obj) => return Ok(obj),
                Err(QueryError::BrokenPipe(io_err)) => {
                    *guard = None;
                    if attempt == 1 {
                        return Err(GitError::Io(io_err));
                    }
                }
                Err(QueryError::Protocol(msg)) => {
                    *guard = None;
                    return Err(GitError::ParseError {
                        context: "cat-file --batch".into(),
                        message: msg,
                    });
                }
            }
        }

        unreachable!("loop always returns on attempt 0 or 1")
    }

    /// Reads a blob by object spec, returning `Ok(None)` if missing or not a blob.
    pub(crate) fn read_blob(&self, spec: &str) -> Result<Option<Vec<u8>>, GitError> {
        match self.read_object(spec)? {
            Some(obj) if obj.object_type == "blob" => Ok(Some(obj.data)),
            _ => Ok(None),
        }
    }
}
