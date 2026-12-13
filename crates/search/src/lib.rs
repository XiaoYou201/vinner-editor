//! UI-agnostic global workspace text search backend for `vinner-editor`.
//!
//! Built on ripgrep's core libraries (`ignore`, `grep-searcher`, `grep-regex`):
//!
//! - Parallel directory traversal via `ignore::WalkBuilder::build_parallel`, respecting
//!   `.gitignore`, `.ignore`, `.git/info/exclude`, and global gitignore while always
//!   skipping `.git`.
//! - Safe non-mmap line searching (`BinaryDetection::quit(0x00)` + BOM sniffing so
//!   UTF-16LE/BE files with BOM are searchable while binary files are skipped).
//! - Per-file grouped streaming via a serialized callback [`search`] (zero extra thread
//!   overhead and exact race-free enforcement of `max_results`), plus convenience
//!   [`search_channel`] (channel-based streaming with automatic cancellation on receiver
//!   drop) and [`search_collect`] (sorted results).
//! - Cooperative cancellation via [`CancelHandle`] (`Arc<AtomicBool>`) checked both in
//!   walker threads and mid-file inside `grep_searcher::Sink`.

mod globs;
mod trim;

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;

use grep_matcher::{LineTerminator, Matcher};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkBuilder, WalkState};
use thiserror::Error;

use crate::globs::GlobFilter;
use crate::trim::{build_trimmed_line_match, strip_line_ending};

/// Default maximum total matching lines across all files before truncating (10,000).
pub const DEFAULT_MAX_RESULTS: usize = 10_000;

/// Default maximum matching lines emitted per file before truncating that file (500).
pub const DEFAULT_MAX_MATCHES_PER_FILE: usize = 500;

/// Default maximum file size scanned in bytes (10 MiB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Default maximum byte length of each [`LineMatch::line_text`] preview snippet (256 bytes).
pub const DEFAULT_MAX_LINE_BYTES: usize = 256;

/// Errors returned before or during workspace text search.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SearchError {
    /// Regular expression failed to parse or compile.
    #[error("invalid regex {pattern:?}: {message}")]
    InvalidRegex { pattern: String, message: String },
    /// Include or exclude glob pattern failed to compile.
    #[error("invalid glob {pattern:?}: {message}")]
    InvalidGlob { pattern: String, message: String },
    /// Filesystem I/O error on the search root.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Case-sensitivity mode for [`SearchQuery`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CaseSensitivity {
    /// Exact case match.
    Sensitive,
    /// Case-insensitive Unicode match.
    Insensitive,
    /// Case-insensitive unless the pattern contains an uppercase character
    /// (ripgrep `--smart-case`).
    #[default]
    Smart,
}

/// Parameters controlling a workspace text search.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchQuery {
    /// Text or regex pattern to search for. Empty pattern returns an empty summary immediately.
    pub pattern: String,
    /// Interpret [`Self::pattern`] as a regular expression rather than a literal string.
    pub is_regex: bool,
    /// Case matching mode (`Sensitive`, `Insensitive`, or `Smart`; default: `Smart`).
    pub case_sensitivity: CaseSensitivity,
    /// Require matches to occur on word boundaries (ripgrep `--word-regexp`).
    pub whole_word: bool,
    /// Glob patterns restricting which files are searched (empty = all non-ignored files).
    pub include_globs: Vec<String>,
    /// Glob patterns excluding files or directories from search.
    pub exclude_globs: Vec<String>,
    /// Maximum total matching lines emitted across all files (`None` = unlimited).
    pub max_results: Option<usize>,
    /// Maximum matching lines emitted per file (`None` = unlimited).
    pub max_matches_per_file: Option<usize>,
    /// Skip files strictly larger than this byte size (`None` = unlimited).
    pub max_file_size: Option<u64>,
    /// Maximum length in UTF-8 bytes for each [`LineMatch::line_text`] snippet (`None` = full line).
    pub max_line_bytes: Option<usize>,
    /// Respect `.gitignore`, `.ignore`, `.git/info/exclude`, and global gitignore (default: `true`).
    pub respect_gitignore: bool,
    /// Consult global gitignore when [`Self::respect_gitignore`] is `true` (default: `true`).
    pub git_global: bool,
    /// Include hidden dotfiles / dot-directories other than `.git` (default: `false`).
    pub search_hidden: bool,
    /// Optional worker thread count (`None` = automatic).
    pub threads: Option<usize>,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            pattern: String::new(),
            is_regex: false,
            case_sensitivity: CaseSensitivity::Smart,
            whole_word: false,
            include_globs: Vec::new(),
            exclude_globs: Vec::new(),
            max_results: Some(DEFAULT_MAX_RESULTS),
            max_matches_per_file: Some(DEFAULT_MAX_MATCHES_PER_FILE),
            max_file_size: Some(DEFAULT_MAX_FILE_SIZE),
            max_line_bytes: Some(DEFAULT_MAX_LINE_BYTES),
            respect_gitignore: true,
            git_global: true,
            search_hidden: false,
            threads: None,
        }
    }
}

impl SearchQuery {
    /// Creates a new literal smart-case search query for `pattern` with sensible defaults.
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            ..Self::default()
        }
    }

    /// Enables or disables regular expression syntax.
    pub fn regex(mut self, yes: bool) -> Self {
        self.is_regex = yes;
        self
    }

    /// Sets explicit case sensitivity (`true` -> `Sensitive`, `false` -> `Insensitive`).
    pub fn case_sensitive(mut self, yes: bool) -> Self {
        self.case_sensitivity = if yes {
            CaseSensitivity::Sensitive
        } else {
            CaseSensitivity::Insensitive
        };
        self
    }

    /// Enables smart-case matching (insensitive unless pattern has an uppercase letter).
    pub fn smart_case(mut self) -> Self {
        self.case_sensitivity = CaseSensitivity::Smart;
        self
    }

    /// Sets [`Self::case_sensitivity`].
    pub fn case_sensitivity(mut self, mode: CaseSensitivity) -> Self {
        self.case_sensitivity = mode;
        self
    }

    /// Enables or disables whole-word matching.
    pub fn whole_word(mut self, yes: bool) -> Self {
        self.whole_word = yes;
        self
    }

    /// Sets include glob patterns (e.g. `["*.rs", "src/**/*.toml"]`).
    pub fn include_globs<I, S>(mut self, globs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.include_globs = globs.into_iter().map(Into::into).collect();
        self
    }

    /// Sets exclude glob patterns (e.g. `["*.lock", "vendor/**"]`).
    pub fn exclude_globs<I, S>(mut self, globs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exclude_globs = globs.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the global cap on total emitted line matches.
    pub fn max_results(mut self, limit: Option<usize>) -> Self {
        self.max_results = limit;
        self
    }

    /// Sets the per-file cap on emitted line matches.
    pub fn max_matches_per_file(mut self, limit: Option<usize>) -> Self {
        self.max_matches_per_file = limit;
        self
    }

    /// Sets the maximum file size in bytes to scan.
    pub fn max_file_size(mut self, bytes: Option<u64>) -> Self {
        self.max_file_size = bytes;
        self
    }

    /// Sets the maximum byte length of trimmed line previews.
    pub fn max_line_bytes(mut self, bytes: Option<usize>) -> Self {
        self.max_line_bytes = bytes;
        self
    }

    /// Configures whether `.gitignore` and related ignore files are respected.
    pub fn respect_gitignore(mut self, yes: bool) -> Self {
        self.respect_gitignore = yes;
        self
    }

    /// Configures whether global gitignore is consulted.
    pub fn git_global(mut self, yes: bool) -> Self {
        self.git_global = yes;
        self
    }

    /// Configures whether hidden dotfiles / directories (excluding `.git`) are searched.
    pub fn search_hidden(mut self, yes: bool) -> Self {
        self.search_hidden = yes;
        self
    }

    /// Sets the worker thread count for parallel traversal.
    pub fn threads(mut self, count: Option<usize>) -> Self {
        self.threads = count;
        self
    }
}

/// Cooperative cancellation handle backed by `Arc<AtomicBool>`.
///
/// Cheap to clone and safe to share across threads. Calling [`CancelHandle::cancel`]
/// causes parallel walker threads and active file searchers to stop promptly.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle {
    cancelled: Arc<AtomicBool>,
}

impl CancelHandle {
    /// Creates an active (non-cancelled) handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing `Arc<AtomicBool>` cancellation flag.
    pub fn from_flag(cancelled: Arc<AtomicBool>) -> Self {
        Self { cancelled }
    }

    /// Returns a reference to the underlying `Arc<AtomicBool>` flag.
    pub fn as_flag(&self) -> &Arc<AtomicBool> {
        &self.cancelled
    }

    /// Signals cancellation to all worker threads observing this handle.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Returns `true` if [`Self::cancel`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// A single matching line within a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineMatch {
    /// 1-based line number in the file.
    pub line_number: u64,
    /// Displayed line text (line ending stripped, optionally trimmed around the first
    /// match to at most [`SearchQuery::max_line_bytes`] UTF-8 bytes).
    pub line_text: String,
    /// UTF-8 byte ranges of all matches within [`Self::line_text`].
    ///
    /// Every range satisfies `start <= end <= line_text.len()` with both endpoints on
    /// valid UTF-8 character boundaries of `line_text`. Add [`Self::byte_offset`] to
    /// convert to byte columns in the original untrimmed line.
    pub match_ranges: Vec<Range<usize>>,
    /// UTF-8 byte offset into the original (untrimmed) line where [`Self::line_text`]
    /// starts (`0` when the line was not left-trimmed).
    pub byte_offset: usize,
    /// `true` if characters before [`Self::line_text`] were trimmed.
    pub trimmed_start: bool,
    /// `true` if characters after [`Self::line_text`] were trimmed.
    pub trimmed_end: bool,
}

impl LineMatch {
    /// Iterates over all match byte ranges expressed in the original (untrimmed) line.
    pub fn original_match_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let offset = self.byte_offset;
        self.match_ranges
            .iter()
            .map(move |r| (r.start + offset)..(r.end + offset))
    }

    /// Returns the 0-based UTF-8 byte column of the first match in the original line.
    pub fn first_column_bytes(&self) -> Option<usize> {
        self.match_ranges.first().map(|r| self.byte_offset + r.start)
    }
}

/// All matches found in a single file, streamed as one grouped batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatches {
    /// Full path on disk.
    pub path: PathBuf,
    /// Workspace-relative path using forward slashes (`/`).
    pub rel_path: String,
    /// Matching lines in ascending [`LineMatch::line_number`] order.
    pub matches: Vec<LineMatch>,
    /// `true` if additional matches in this file were omitted because
    /// [`SearchQuery::max_matches_per_file`] or [`SearchQuery::max_results`] was hit.
    pub truncated: bool,
}

/// Summary statistics returned when [`search`] finishes (or stops early).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchSummary {
    /// Number of files with at least one emitted match.
    pub matched_files: usize,
    /// Total number of emitted [`LineMatch`] entries across all files.
    pub total_matches: usize,
    /// Number of candidate files scanned by the searcher.
    pub files_searched: usize,
    /// Number of files skipped because they exceeded [`SearchQuery::max_file_size`].
    pub files_skipped_too_large: usize,
    /// `true` if any matches were omitted due to [`SearchQuery::max_results`] or
    /// [`SearchQuery::max_matches_per_file`].
    pub truncated: bool,
    /// `true` if the search stopped early because [`CancelHandle::cancel`] was called.
    pub cancelled: bool,
}

/// Collected search results returned by [`search_collect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResults {
    /// Matched files sorted deterministically by [`FileMatches::rel_path`].
    pub files: Vec<FileMatches>,
    /// Aggregate search statistics.
    pub summary: SearchSummary,
}

/// Searches `root` in parallel and streams per-file grouped [`FileMatches`] to `on_file`.
///
/// ## Streaming Design Choice
///
/// This primary API uses a serialized `FnMut(FileMatches) + Send` callback rather than
/// spawning an extra channel thread:
///
/// 1. Worker threads from `ignore`'s parallel walker search files completely lock-free
///    and only acquire a brief mutex when a file produces matches to enforce
///    [`SearchQuery::max_results`] accurately and invoke `on_file`.
/// 2. Zero extra threads or unbounded channel buffers are created; UI background tasks
///    can forward directly into an async channel or state batcher.
/// 3. For callers that want a detached background thread returning a `Receiver<FileMatches>`,
///    use [`search_channel`].
pub fn search<F>(
    root: impl AsRef<Path>,
    query: &SearchQuery,
    cancel: Option<&CancelHandle>,
    on_file: F,
) -> Result<SearchSummary, SearchError>
where
    F: FnMut(FileMatches) + Send,
{
    let prepared = PreparedSearch::new(root.as_ref(), query)?;
    Ok(prepared.run(cancel, on_file))
}

/// Convenience wrapper around [`search`] that collects all [`FileMatches`] (sorted by
/// [`FileMatches::rel_path`]) together with [`SearchSummary`].
pub fn search_collect(
    root: impl AsRef<Path>,
    query: &SearchQuery,
    cancel: Option<&CancelHandle>,
) -> Result<SearchResults, SearchError> {
    let mut files = Vec::new();
    let summary = search(root, query, cancel, |fm| files.push(fm))?;
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(SearchResults { files, summary })
}

/// Channel-based streaming convenience wrapper around [`search`].
///
/// Validates `root`, regex syntax, and globs synchronously on the calling thread (so
/// invalid queries return [`Err`] immediately), then runs the parallel search on a
/// background thread and streams [`FileMatches`] through the returned receiver.
///
/// Dropping the receiver automatically cancels the in-flight search.
pub fn search_channel(
    root: impl AsRef<Path>,
    query: &SearchQuery,
    cancel: Option<CancelHandle>,
) -> Result<(mpsc::Receiver<FileMatches>, thread::JoinHandle<SearchSummary>), SearchError> {
    let prepared = PreparedSearch::new(root.as_ref(), query)?;
    let cancel_handle = cancel.unwrap_or_default();
    let (tx, rx) = mpsc::channel();

    let handle = thread::Builder::new()
        .name("vinner-search".into())
        .spawn(move || {
            let cancel_for_cb = cancel_handle.clone();
            prepared.run(Some(&cancel_handle), move |fm| {
                if tx.send(fm).is_err() {
                    cancel_for_cb.cancel();
                }
            })
        })
        .map_err(|source| SearchError::Io {
            path: root.as_ref().to_path_buf(),
            source,
        })?;

    Ok((rx, handle))
}

struct PreparedSearch {
    root: PathBuf,
    matcher: Option<RegexMatcher>,
    globs: Arc<GlobFilter>,
    query: SearchQuery,
}

impl PreparedSearch {
    fn new(root: &Path, query: &SearchQuery) -> Result<Self, SearchError> {
        // Validate root path upfront.
        fs::metadata(root).map_err(|source| SearchError::Io {
            path: root.to_path_buf(),
            source,
        })?;

        // Always validate globs even if pattern is empty so UI sees glob errors immediately.
        let globs = Arc::new(GlobFilter::compile(
            &query.include_globs,
            &query.exclude_globs,
        )?);

        let matcher = if query.pattern.is_empty() {
            None
        } else {
            Some(build_matcher(query)?)
        };

        let root = canonicalize_or_keep(root);
        Ok(Self {
            root,
            matcher,
            globs,
            query: query.clone(),
        })
    }

    fn run<F>(&self, cancel: Option<&CancelHandle>, on_file: F) -> SearchSummary
    where
        F: FnMut(FileMatches) + Send,
    {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            return SearchSummary {
                cancelled: true,
                ..SearchSummary::default()
            };
        }

        let Some(ref matcher) = self.matcher else {
            return SearchSummary::default();
        };

        let shared = Arc::new(SharedState {
            root: self.root.clone(),
            matcher: matcher.clone(),
            globs: Arc::clone(&self.globs),
            cancel: cancel.cloned(),
            max_results: self.query.max_results,
            max_matches_per_file: self.query.max_matches_per_file,
            max_file_size: self.query.max_file_size,
            max_line_bytes: self.query.max_line_bytes,
            limit_reached: AtomicBool::new(false),
            files_searched: AtomicUsize::new(0),
            files_skipped_too_large: AtomicUsize::new(0),
            sink: Mutex::new(EmitState {
                on_file,
                matched_files: 0,
                total_matches: 0,
                truncated: false,
            }),
        });

        let wb = build_walker(&self.root, &self.query, Arc::clone(&self.globs));
        let mut builder = SearchVisitorBuilder {
            shared: Arc::clone(&shared),
        };
        wb.build_parallel().visit(&mut builder);

        let cancelled = cancel.is_some_and(CancelHandle::is_cancelled);
        let emit = shared.sink.lock().unwrap_or_else(|e| e.into_inner());
        SearchSummary {
            matched_files: emit.matched_files,
            total_matches: emit.total_matches,
            files_searched: shared.files_searched.load(Ordering::Relaxed),
            files_skipped_too_large: shared.files_skipped_too_large.load(Ordering::Relaxed),
            truncated: emit.truncated,
            cancelled,
        }
    }
}

struct EmitState<F> {
    on_file: F,
    matched_files: usize,
    total_matches: usize,
    truncated: bool,
}

struct SharedState<F> {
    root: PathBuf,
    matcher: RegexMatcher,
    globs: Arc<GlobFilter>,
    cancel: Option<CancelHandle>,
    max_results: Option<usize>,
    max_matches_per_file: Option<usize>,
    max_file_size: Option<u64>,
    max_line_bytes: Option<usize>,
    limit_reached: AtomicBool,
    files_searched: AtomicUsize,
    files_skipped_too_large: AtomicUsize,
    sink: Mutex<EmitState<F>>,
}

impl<F: FnMut(FileMatches) + Send> SharedState<F> {
    #[inline]
    fn should_stop(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelHandle::is_cancelled)
            || self.limit_reached.load(Ordering::Acquire)
    }

    fn emit_file(&self, path: PathBuf, rel_path: String, mut matches: Vec<LineMatch>, mut file_truncated: bool) {
        if self.cancel.as_ref().is_some_and(CancelHandle::is_cancelled) {
            return;
        }

        let mut guard = self.sink.lock().unwrap_or_else(|e| e.into_inner());
        if self.cancel.as_ref().is_some_and(CancelHandle::is_cancelled) {
            return;
        }

        if file_truncated {
            guard.truncated = true;
        }

        if matches.is_empty() {
            return;
        }

        if let Some(max_total) = self.max_results {
            let remaining = max_total.saturating_sub(guard.total_matches);
            if remaining == 0 {
                guard.truncated = true;
                self.limit_reached.store(true, Ordering::Release);
                return;
            }
            if matches.len() > remaining {
                matches.truncate(remaining);
                file_truncated = true;
                guard.truncated = true;
                self.limit_reached.store(true, Ordering::Release);
            } else if matches.len() == remaining && file_truncated {
                guard.truncated = true;
                self.limit_reached.store(true, Ordering::Release);
            }
        }

        guard.matched_files += 1;
        guard.total_matches += matches.len();
        (guard.on_file)(FileMatches {
            path,
            rel_path,
            matches,
            truncated: file_truncated,
        });
    }
}

struct SearchVisitorBuilder<F> {
    shared: Arc<SharedState<F>>,
}

impl<'s, F: FnMut(FileMatches) + Send + 's> ParallelVisitorBuilder<'s> for SearchVisitorBuilder<F> {
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        let searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .line_number(true)
            .line_terminator(LineTerminator::byte(b'\n'))
            .bom_sniffing(true)
            .build();

        Box::new(SearchVisitor {
            shared: Arc::clone(&self.shared),
            searcher,
        })
    }
}

struct SearchVisitor<F> {
    shared: Arc<SharedState<F>>,
    searcher: Searcher,
}

impl<F: FnMut(FileMatches) + Send> ParallelVisitor for SearchVisitor<F> {
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        if self.shared.should_stop() {
            return WalkState::Quit;
        }

        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                tracing::debug!(error = %err, "skipping unreadable directory entry");
                return WalkState::Continue;
            }
        };

        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            return WalkState::Continue;
        }

        let path = entry.path();
        let rel_path_os = path.strip_prefix(&self.shared.root).unwrap_or(path);

        if !self.shared.globs.is_included(rel_path_os) {
            return WalkState::Continue;
        }

        if let Some(max_size) = self.shared.max_file_size {
            match entry.metadata() {
                Ok(meta) if meta.len() > max_size => {
                    self.shared
                        .files_skipped_too_large
                        .fetch_add(1, Ordering::Relaxed);
                    return WalkState::Continue;
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::debug!(path = %path.display(), error = %err, "skipping file with unreadable metadata");
                    return WalkState::Continue;
                }
            }
        }

        self.shared.files_searched.fetch_add(1, Ordering::Relaxed);

        let mut sink = FileSink {
            matcher: &self.shared.matcher,
            cancel: self.shared.cancel.as_ref(),
            limit_reached: &self.shared.limit_reached,
            max_matches_per_file: self.shared.max_matches_per_file,
            max_line_bytes: self.shared.max_line_bytes,
            matches: Vec::new(),
            truncated: false,
        };

        if let Err(err) = self
            .searcher
            .search_path(&self.shared.matcher, path, &mut sink)
        {
            tracing::debug!(path = %path.display(), error = %err, "skipping file with search I/O error");
            return if self.shared.should_stop() {
                WalkState::Quit
            } else {
                WalkState::Continue
            };
        }

        if !sink.matches.is_empty() || sink.truncated {
            let rel_path = path_to_forward_slash(rel_path_os, path);
            self.shared
                .emit_file(path.to_path_buf(), rel_path, sink.matches, sink.truncated);
        }

        if self.shared.should_stop() {
            WalkState::Quit
        } else {
            WalkState::Continue
        }
    }
}

struct FileSink<'a> {
    matcher: &'a RegexMatcher,
    cancel: Option<&'a CancelHandle>,
    limit_reached: &'a AtomicBool,
    max_matches_per_file: Option<usize>,
    max_line_bytes: Option<usize>,
    matches: Vec<LineMatch>,
    truncated: bool,
}

impl Sink for FileSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _searcher: &Searcher, mat: &SinkMatch<'_>) -> Result<bool, io::Error> {
        if self.cancel.is_some_and(CancelHandle::is_cancelled)
            || self.limit_reached.load(Ordering::Acquire)
        {
            return Ok(false);
        }

        if let Some(max_per_file) = self.max_matches_per_file
            && self.matches.len() >= max_per_file
        {
            self.truncated = true;
            return Ok(false);
        }

        let line_number = mat.line_number().unwrap_or(0);
        let raw_line = strip_line_ending(mat.bytes());
        let line_match = extract_line_match(self.matcher, line_number, raw_line, self.max_line_bytes);
        self.matches.push(line_match);
        Ok(true)
    }
}

fn extract_line_match(
    matcher: &RegexMatcher,
    line_number: u64,
    raw_line: &[u8],
    max_line_bytes: Option<usize>,
) -> LineMatch {
    let line_cow = String::from_utf8_lossy(raw_line);
    let line_str: &str = line_cow.as_ref();
    let mut ranges: Vec<Range<usize>> = Vec::new();

    // Find all non-overlapping match byte ranges on the UTF-8 line string so every
    // range is guaranteed to index validly into `line_str`.
    let _ = matcher.find_iter(line_str.as_bytes(), |m| {
        ranges.push(m.start()..m.end());
        true
    });

    build_trimmed_line_match(line_number, line_str, ranges, max_line_bytes)
}

fn build_matcher(query: &SearchQuery) -> Result<RegexMatcher, SearchError> {
    let mut builder = RegexMatcherBuilder::new();
    builder
        .fixed_strings(!query.is_regex)
        .word(query.whole_word)
        .multi_line(true)
        .crlf(true)
        .line_terminator(Some(b'\n'))
        .ban_byte(Some(b'\x00'));

    match query.case_sensitivity {
        CaseSensitivity::Sensitive => {
            builder.case_insensitive(false).case_smart(false);
        }
        CaseSensitivity::Insensitive => {
            builder.case_insensitive(true).case_smart(false);
        }
        CaseSensitivity::Smart => {
            builder.case_insensitive(false).case_smart(true);
        }
    }

    builder
        .build(&query.pattern)
        .map_err(|err| SearchError::InvalidRegex {
            pattern: query.pattern.clone(),
            message: err.to_string(),
        })
}

fn build_walker(root: &Path, query: &SearchQuery, globs: Arc<GlobFilter>) -> WalkBuilder {
    let mut wb = WalkBuilder::new(root);
    wb.hidden(!query.search_hidden);
    wb.follow_links(false);

    if let Some(threads) = query.threads {
        wb.threads(threads.max(1));
    }

    if query.respect_gitignore {
        let in_git = is_inside_git_repo(root);
        wb.git_ignore(true)
            .git_exclude(true)
            .git_global(query.git_global)
            .ignore(true)
            .require_git(in_git)
            .parents(in_git);
    } else {
        wb.standard_filters(false);
        wb.hidden(!query.search_hidden);
    }

    let filter_root = root.to_path_buf();
    wb.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_name() == OsStr::new(".git") {
            return false;
        }
        let rel = entry
            .path()
            .strip_prefix(&filter_root)
            .unwrap_or_else(|_| entry.path());
        !globs.is_excluded(rel)
    });

    wb
}

fn is_inside_git_repo(root: &Path) -> bool {
    let mut cur = Some(root);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return true;
        }
        cur = dir.parent();
    }
    false
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn path_to_forward_slash(rel_path: &Path, fallback_full: &Path) -> String {
    let target = if rel_path.as_os_str().is_empty() {
        fallback_full
            .file_name()
            .map(Path::new)
            .unwrap_or(fallback_full)
    } else {
        rel_path
    };
    let s = target.to_string_lossy();
    if std::path::MAIN_SEPARATOR == '/' {
        s.into_owned()
    } else {
        s.replace(std::path::MAIN_SEPARATOR, "/")
    }
}
