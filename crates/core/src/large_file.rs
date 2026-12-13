//! Read-only access to text files too large to load into an editor buffer.
//!
//! Memory use does not grow with the file: rows are read on demand through a small block
//! cache, a background pass builds a sparse line index (one cumulative newline count per
//! [`INDEX_CHUNK_BYTES`]), and search streams the file in blocks. Positional reads are used
//! rather than `mmap` because a mapped file truncated by another process (log rotation, a
//! rewrite) faults the reader with `SIGBUS`.
//!
//! Rows end at every `\n`. A line that runs on for [`MAX_ROW_BYTES`] without one is also
//! split at the next multiple of [`MAX_ROW_BYTES`] in absolute file offsets (a boundary with
//! no `\n` in the [`MAX_ROW_BYTES`] before it), so rows are at most twice that long and
//! stepping one row forward or backward reads a bounded window, however long the line is.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use encoding_rs::Encoding;
use memchr::memmem;

use crate::document::{
    BINARY_SNIFF_BYTES, TextEncoding, UTF8_BOM, UTF16_BE_BOM, UTF16_LE_BOM, detect_legacy_encoding,
    is_binary_sniff,
};

/// Lines longer than this are split into rows at absolute multiples of it.
pub const MAX_ROW_BYTES: u64 = 16 * 1024;

/// Granularity of [`LineIndex`]: one cumulative newline count per chunk.
pub const INDEX_CHUNK_BYTES: u64 = 1024 * 1024;

/// Longest search needle, in bytes after encoding.
pub const MAX_FIND_BYTES: usize = 4096;

const BLOCK_BYTES: u64 = 64 * 1024;
const CACHE_BLOCKS: usize = 32;
const ENCODING_SAMPLE_BYTES: u64 = 64 * 1024;
const SEARCH_BLOCK_BYTES: u64 = 4 * 1024 * 1024;

/// Result of [`LargeFile::open`].
pub enum LargeFileOpen {
    Text(LargeFile),
    Binary,
    /// Text whose encoding is not ASCII-compatible (UTF-16), so lines cannot be found by
    /// scanning for `\n` bytes.
    UnsupportedEncoding(TextEncoding),
}

/// One display row: a whole line, or a [`MAX_ROW_BYTES`] piece of a longer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// File offset of the first byte.
    pub start: u64,
    /// End of the row's bytes, excluding the terminating `\n`.
    pub end: u64,
    /// Start of the following row; `None` for the last row.
    pub next: Option<u64>,
    /// The row continues a line split at a [`MAX_ROW_BYTES`] boundary.
    pub continuation: bool,
}

impl Row {
    /// Whether the row is terminated by a `\n`.
    pub fn ends_line(&self) -> bool {
        self.next == Some(self.end + 1)
    }
}

/// A read-only text file accessed by byte offset.
pub struct LargeFile {
    path: PathBuf,
    file: File,
    len: u64,
    encoding: TextEncoding,
    decoder: &'static Encoding,
    bom_len: u64,
    cache: Mutex<BlockCache>,
}

impl LargeFile {
    /// Opens `path`, sniffing for binary content and detecting the encoding from the first
    /// 64 KiB unless `encoding_override` is given.
    pub fn open(path: &Path, encoding_override: Option<TextEncoding>) -> io::Result<LargeFileOpen> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut sample = vec![0; ENCODING_SAMPLE_BYTES.min(len) as usize];
        let n = read_full_at(&file, &mut sample, 0)?;
        sample.truncate(n);

        let encoding = match encoding_override {
            Some(enc) => enc.base_encoding(),
            None => {
                if is_binary_sniff(&sample[..sample.len().min(BINARY_SNIFF_BYTES)]) {
                    return Ok(LargeFileOpen::Binary);
                }
                if sample.starts_with(&UTF16_LE_BOM) {
                    TextEncoding::Utf16Le
                } else if sample.starts_with(&UTF16_BE_BOM) {
                    TextEncoding::Utf16Be
                } else if sample.starts_with(&UTF8_BOM) || is_utf8_prefix(&sample) {
                    TextEncoding::Utf8
                } else {
                    TextEncoding::from_encoding_rs(detect_legacy_encoding(&sample))
                }
            }
        };
        let Some(decoder) = encoding
            .to_encoding_rs()
            .filter(|e| e.is_ascii_compatible())
        else {
            return Ok(LargeFileOpen::UnsupportedEncoding(encoding));
        };
        let bom_len = if decoder == encoding_rs::UTF_8 && sample.starts_with(&UTF8_BOM) {
            UTF8_BOM.len() as u64
        } else {
            0
        };

        Ok(LargeFileOpen::Text(Self {
            path: path.to_path_buf(),
            file,
            len,
            encoding,
            decoder,
            bom_len,
            cache: Mutex::new(BlockCache::default()),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// File size when it was opened.
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn encoding(&self) -> TextEncoding {
        self.encoding
    }

    fn is_utf8(&self) -> bool {
        self.decoder == encoding_rs::UTF_8
    }

    /// The row starting at `start` (which must be a row start, e.g. from [`Self::row`],
    /// [`Self::prev_row_start`], or [`Self::row_start_at_or_before`]).
    pub fn row(&self, start: u64) -> Row {
        let start = start.min(self.len);
        let floor = start / MAX_ROW_BYTES * MAX_ROW_BYTES;
        let boundary = floor + MAX_ROW_BYTES;
        let scan_end = (boundary + MAX_ROW_BYTES).min(self.len);
        // From one byte before `start` (to see whether a `\n` precedes it) and at least from
        // `floor` (to see whether the line has run on long enough to split at `boundary`).
        let base = floor.saturating_sub(1);
        let window = self.read(base..scan_end);
        let read_end = base + window.len() as u64;
        let continuation = start > 0 && window.get((start - 1 - base) as usize) != Some(&b'\n');
        let newline = window
            .get((start - base) as usize..)
            .and_then(|body| memchr::memchr(b'\n', body))
            .map(|i| start + i as u64);

        let (end, next) = match newline {
            Some(q) if q < boundary => (q, Some(q + 1)),
            _ if boundary < read_end && no_newline_before(&window, base, boundary) => {
                (boundary, Some(boundary))
            }
            Some(q) => (q, Some(q + 1)),
            None => {
                let end = read_end.max(start);
                // A short read (file shrank) ends the rows instead of looping on empty ones.
                let complete = read_end == scan_end;
                (end, (complete && end < self.len).then_some(end))
            }
        };
        Row {
            start,
            end,
            next,
            continuation,
        }
    }

    /// Start of the row before the one starting at `start`.
    pub fn prev_row_start(&self, start: u64) -> Option<u64> {
        let start = start.min(self.len);
        if start == 0 {
            return None;
        }
        // The previous row is at most `2 * MAX_ROW_BYTES` long, and deciding whether a
        // boundary splits it needs the `MAX_ROW_BYTES` before that boundary.
        let last_boundary = (start - 1) / MAX_ROW_BYTES * MAX_ROW_BYTES;
        let base = last_boundary.saturating_sub(2 * MAX_ROW_BYTES);
        let window = self.read(base..start - 1);
        let after_newline = memchr::memrchr(b'\n', &window).map_or(0, |i| base + i as u64 + 1);
        let mut boundary = last_boundary;
        while boundary > after_newline && boundary >= base + MAX_ROW_BYTES {
            if no_newline_before(&window, base, boundary) {
                return Some(boundary);
            }
            boundary -= MAX_ROW_BYTES;
        }
        Some(after_newline)
    }

    /// Start of the row containing byte `offset`.
    pub fn row_start_at_or_before(&self, offset: u64) -> u64 {
        let offset = offset.min(self.len);
        if self.is_row_start(offset) {
            offset
        } else {
            self.prev_row_start(offset).unwrap_or(0)
        }
    }

    /// Start of the row `n` rows before `start` (stopping at the first row).
    pub fn rows_before(&self, mut start: u64, n: usize) -> u64 {
        for _ in 0..n {
            match self.prev_row_start(start) {
                Some(prev) => start = prev,
                None => break,
            }
        }
        start
    }

    pub fn last_row_start(&self) -> u64 {
        self.row_start_at_or_before(self.len)
    }

    fn is_row_start(&self, offset: u64) -> bool {
        if offset == 0 || self.read(offset - 1..offset).first() == Some(&b'\n') {
            return true;
        }
        if !offset.is_multiple_of(MAX_ROW_BYTES) || offset >= self.len {
            return false;
        }
        let base = offset - MAX_ROW_BYTES;
        no_newline_before(&self.read(base..offset), base, offset)
    }

    /// Byte range of `row` decoded for display: skips a leading BOM, keeps a UTF-8 character
    /// split by a [`MAX_ROW_BYTES`] boundary whole in the row where it starts, and drops the
    /// `\r` of a `\r\n` line ending.
    pub fn display_range(&self, row: &Row) -> Range<u64> {
        let mut start = row.start.max(self.bom_len);
        let mut end = row.end;
        if self.is_utf8() {
            if row.continuation {
                let head = self.read(start..(start + 3).min(end));
                start += head
                    .iter()
                    .take_while(|&&b| is_utf8_continuation(b))
                    .count() as u64;
            }
            if row.next == Some(row.end) {
                let tail = self.read(end..(end + 3).min(self.len));
                end += tail
                    .iter()
                    .take_while(|&&b| is_utf8_continuation(b))
                    .count() as u64;
            }
        }
        if row.ends_line() && end > start && self.read(end - 1..end).first() == Some(&b'\r') {
            end -= 1;
        }
        start.min(end)..end
    }

    /// Decoded text of the row, with the adjustments of [`Self::display_range`].
    pub fn row_text(&self, row: &Row) -> String {
        self.decode(self.display_range(row))
    }

    /// Decodes `range` (lossily) with the file's encoding.
    pub fn decode(&self, range: Range<u64>) -> String {
        let bytes = self.read(range);
        if self.is_utf8() {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            self.decoder
                .decode_without_bom_handling(&bytes)
                .0
                .into_owned()
        }
    }

    /// Text of the whole line containing the row at `row_start`, reading at most `max_bytes`.
    /// Returns the text and whether it was cut short.
    pub fn line_text(&self, row_start: u64, max_bytes: u64) -> (String, bool) {
        let mut start = row_start;
        let mut row = self.row(start);
        while row.continuation && row_start - start < max_bytes {
            match self.prev_row_start(start) {
                Some(prev) => {
                    start = prev;
                    row = self.row(start);
                }
                None => break,
            }
        }
        let mut truncated = row.continuation;
        let mut last = row;
        while !last.ends_line() {
            match last.next {
                Some(next) if next - start < max_bytes => last = self.row(next),
                Some(_) => {
                    truncated = true;
                    break;
                }
                None => break,
            }
        }
        let first = self.display_range(&self.row(start));
        let tail = self.display_range(&last);
        (
            self.decode(first.start..tail.end.max(first.start)),
            truncated,
        )
    }

    /// Number of `\n` bytes in `range`, read without going through the row cache.
    pub fn count_newlines(&self, range: Range<u64>) -> io::Result<u64> {
        let end = range.end.min(self.len);
        let mut pos = range.start.min(end);
        let mut buf = vec![0u8; (end - pos).min(INDEX_CHUNK_BYTES) as usize];
        let mut count = 0;
        while pos < end {
            let want = ((end - pos) as usize).min(buf.len());
            let n = read_full_at(&self.file, &mut buf[..want], pos)?;
            if n == 0 {
                break;
            }
            count += count_newlines(&buf[..n]);
            pos += n as u64;
        }
        Ok(count)
    }

    /// Searches for `query` starting at byte `from`, wrapping around the file once.
    ///
    /// Forward finds the first match starting at or after `from`; backward finds the last
    /// match starting before `from`. `progress` accumulates bytes scanned and `cancel` stops
    /// the scan between blocks.
    pub fn find(
        &self,
        query: &FindQuery,
        from: u64,
        direction: FindDirection,
        progress: &AtomicU64,
        cancel: &AtomicBool,
    ) -> io::Result<FindOutcome> {
        let mut needle = match self.encode_query(&query.text) {
            Ok(bytes) => bytes,
            Err(message) => return Ok(FindOutcome::InvalidQuery(message)),
        };
        if !query.match_case {
            needle.make_ascii_lowercase();
        }
        let n = needle.len() as u64;
        let from = from.min(self.len);
        let mut scanner = Scanner {
            file: self,
            forward: memmem::Finder::new(&needle).into_owned(),
            backward: memmem::FinderRev::new(&needle).into_owned(),
            needle_len: n,
            fold_case: !query.match_case,
            buf: Vec::new(),
            progress,
            cancel,
        };
        let before_from = 0..(from + n - 1).min(self.len);
        let after_from = from..self.len;
        let (first, rest) = match direction {
            FindDirection::Forward => (after_from, before_from),
            FindDirection::Backward => (before_from, after_from),
        };
        let mut scan = |region| match direction {
            FindDirection::Forward => scanner.forward(region),
            FindDirection::Backward => scanner.backward(region),
        };
        let hit = match scan(first)? {
            Some(start) => Some((start, false)),
            None if cancel.load(Ordering::Relaxed) => None,
            None => scan(rest)?.map(|start| (start, true)),
        };
        Ok(match hit {
            Some((start, wrapped)) => FindOutcome::Found {
                range: start..start + n,
                wrapped,
            },
            None if cancel.load(Ordering::Relaxed) => FindOutcome::Cancelled,
            None => FindOutcome::NotFound,
        })
    }

    fn encode_query(&self, text: &str) -> Result<Vec<u8>, String> {
        if text.is_empty() {
            return Err("Empty search".to_string());
        }
        let bytes = if self.is_utf8() {
            text.as_bytes().to_vec()
        } else {
            let (bytes, _, unmappable) = self.decoder.encode(text);
            if unmappable {
                return Err(format!(
                    "Search text is not representable in {}",
                    self.encoding
                ));
            }
            bytes.into_owned()
        };
        if bytes.len() > MAX_FIND_BYTES {
            return Err(format!("Search text is longer than {MAX_FIND_BYTES} bytes"));
        }
        Ok(bytes)
    }

    /// Reads `range` (clamped to the file) through the block cache. Stops early at a read
    /// error or if the file has shrunk.
    fn read(&self, range: Range<u64>) -> Vec<u8> {
        let end = range.end.min(self.len);
        let mut pos = range.start.min(end);
        let mut out = Vec::with_capacity((end - pos) as usize);
        let mut cache = lock(&self.cache);
        while pos < end {
            let index = pos / BLOCK_BYTES;
            let block = cache.block(&self.file, index);
            let within = (pos - index * BLOCK_BYTES) as usize;
            if within >= block.len() {
                break;
            }
            let take = (block.len() - within).min((end - pos) as usize);
            out.extend_from_slice(&block[within..within + take]);
            pos += take as u64;
        }
        out
    }
}

/// Literal text search options for [`LargeFile::find`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindQuery {
    pub text: String,
    /// When false, ASCII letters match regardless of case.
    pub match_case: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindDirection {
    Forward,
    Backward,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FindOutcome {
    Found { range: Range<u64>, wrapped: bool },
    NotFound,
    Cancelled,
    InvalidQuery(String),
}

struct Scanner<'a> {
    file: &'a LargeFile,
    forward: memmem::Finder<'static>,
    backward: memmem::FinderRev<'static>,
    needle_len: u64,
    fold_case: bool,
    buf: Vec<u8>,
    progress: &'a AtomicU64,
    cancel: &'a AtomicBool,
}

impl Scanner<'_> {
    /// First match lying entirely inside `region`.
    fn forward(&mut self, region: Range<u64>) -> io::Result<Option<u64>> {
        let n = self.needle_len;
        let mut pos = region.start;
        while pos + n <= region.end {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let end = (pos + SEARCH_BLOCK_BYTES).min(region.end);
            let complete = self.load(pos..end)?;
            if let Some(i) = self.forward.find(&self.buf) {
                return Ok(Some(pos + i as u64));
            }
            self.progress.fetch_add(end - pos, Ordering::Relaxed);
            if end == region.end || !complete {
                break;
            }
            pos = end - (n - 1);
        }
        Ok(None)
    }

    /// Last match lying entirely inside `region`.
    fn backward(&mut self, region: Range<u64>) -> io::Result<Option<u64>> {
        let n = self.needle_len;
        let mut end = region.end;
        while end >= region.start + n {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let start = end.saturating_sub(SEARCH_BLOCK_BYTES).max(region.start);
            self.load(start..end)?;
            if let Some(i) = self.backward.rfind(&self.buf) {
                return Ok(Some(start + i as u64));
            }
            self.progress.fetch_add(end - start, Ordering::Relaxed);
            if start == region.start {
                break;
            }
            end = start + n - 1;
        }
        Ok(None)
    }

    /// Fills the buffer with `range`; returns false if the file ended first.
    fn load(&mut self, range: Range<u64>) -> io::Result<bool> {
        let want = (range.end - range.start) as usize;
        self.buf.resize(want, 0);
        let n = read_full_at(&self.file.file, &mut self.buf, range.start)?;
        self.buf.truncate(n);
        if self.fold_case {
            self.buf.make_ascii_lowercase();
        }
        Ok(n == want)
    }
}

/// Outcome of [`LineIndex::line_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineLookup {
    Found(u64),
    /// Indexing has not reached the line yet.
    NotIndexedYet,
    OutOfRange {
        total_lines: u64,
    },
}

/// Snapshot of [`LineIndex`] build progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexProgress {
    pub scanned: u64,
    pub len: u64,
    /// Set once the whole file has been indexed.
    pub total_lines: Option<u64>,
    pub error: Option<String>,
}

/// Sparse line index of a [`LargeFile`], filled in by [`LineIndex::build`] on a background
/// thread while the UI reads from it. Holds 8 bytes per [`INDEX_CHUNK_BYTES`] of file.
pub struct LineIndex {
    len: u64,
    /// `counts[k]` is the number of `\n` bytes before offset `k * INDEX_CHUNK_BYTES`.
    counts: Mutex<Vec<u64>>,
    scanned: AtomicU64,
    done: AtomicBool,
    cancelled: AtomicBool,
    error: Mutex<Option<String>>,
}

impl LineIndex {
    pub fn new(len: u64) -> Self {
        Self {
            len,
            counts: Mutex::new(vec![0]),
            scanned: AtomicU64::new(0),
            done: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }

    /// Scans the whole file, publishing counts as it goes. Blocking; returns early when
    /// [`Self::cancel`] is called.
    pub fn build(&self, file: &LargeFile) {
        let mut buf = vec![0u8; INDEX_CHUNK_BYTES.min(self.len) as usize];
        let mut pos = 0u64;
        let mut total = 0u64;
        while pos < self.len {
            if self.cancelled.load(Ordering::Relaxed) {
                return;
            }
            let want = (self.len - pos).min(INDEX_CHUNK_BYTES) as usize;
            match read_full_at(&file.file, &mut buf[..want], pos) {
                Ok(n) => {
                    total += count_newlines(&buf[..n]);
                    pos += n as u64;
                    lock(&self.counts).push(total);
                    self.scanned.store(pos, Ordering::Release);
                    if n < want {
                        break;
                    }
                }
                Err(err) => {
                    *lock(&self.error) = Some(err.to_string());
                    break;
                }
            }
        }
        self.done.store(true, Ordering::Release);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub fn progress(&self) -> IndexProgress {
        let done = self.is_done();
        IndexProgress {
            scanned: self.scanned.load(Ordering::Acquire),
            len: self.len,
            total_lines: done.then(|| lock(&self.counts).last().copied().unwrap_or(0) + 1),
            error: lock(&self.error).clone(),
        }
    }

    /// 0-based number of the line containing byte `offset`, once indexing has reached it.
    pub fn line_of(&self, file: &LargeFile, offset: u64) -> Option<u64> {
        let chunk = offset / INDEX_CHUNK_BYTES;
        let base = *lock(&self.counts).get(chunk as usize)?;
        let newlines = file
            .count_newlines(chunk * INDEX_CHUNK_BYTES..offset)
            .ok()?;
        Some(base + newlines)
    }

    /// Byte offset where 0-based `line` starts.
    pub fn line_start(&self, file: &LargeFile, line: u64) -> LineLookup {
        if line == 0 {
            return LineLookup::Found(0);
        }
        let (chunk, base) = {
            let counts = lock(&self.counts);
            let ix = counts.partition_point(|&c| c < line);
            if ix == counts.len() {
                return if self.is_done() {
                    LineLookup::OutOfRange {
                        total_lines: counts.last().copied().unwrap_or(0) + 1,
                    }
                } else {
                    LineLookup::NotIndexedYet
                };
            }
            // `counts[ix - 1] < line <= counts[ix]`: the `line`-th newline is in chunk `ix - 1`.
            (ix as u64 - 1, counts[ix - 1])
        };
        let chunk_start = chunk * INDEX_CHUNK_BYTES;
        let mut buf = vec![0u8; INDEX_CHUNK_BYTES.min(file.len - chunk_start) as usize];
        let Ok(n) = read_full_at(&file.file, &mut buf, chunk_start) else {
            return LineLookup::NotIndexedYet;
        };
        match memchr::memchr_iter(b'\n', &buf[..n]).nth((line - base - 1) as usize) {
            Some(i) => LineLookup::Found(chunk_start + i as u64 + 1),
            None => LineLookup::NotIndexedYet,
        }
    }
}

#[derive(Default)]
struct BlockCache {
    /// Block index to (bytes, last-use tick).
    blocks: HashMap<u64, (Vec<u8>, u64)>,
    tick: u64,
}

impl BlockCache {
    fn block(&mut self, file: &File, index: u64) -> &[u8] {
        self.tick += 1;
        let tick = self.tick;
        if !self.blocks.contains_key(&index) {
            if self.blocks.len() >= CACHE_BLOCKS
                && let Some(oldest) = self
                    .blocks
                    .iter()
                    .min_by_key(|(_, (_, t))| *t)
                    .map(|(k, _)| *k)
            {
                self.blocks.remove(&oldest);
            }
            let mut buf = vec![0u8; BLOCK_BYTES as usize];
            match read_full_at(file, &mut buf, index * BLOCK_BYTES) {
                Ok(n) => buf.truncate(n),
                Err(err) => {
                    tracing::warn!(error = %err, "large file read failed");
                    return &[];
                }
            }
            self.blocks.insert(index, (buf, tick));
        }
        let entry = self.blocks.get_mut(&index).expect("block inserted above");
        entry.1 = tick;
        &entry.0
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn count_newlines(bytes: &[u8]) -> u64 {
    bytes.iter().filter(|&&b| b == b'\n').count() as u64
}

/// Whether `window` (file bytes from offset `base`) has no `\n` in the [`MAX_ROW_BYTES`]
/// before `boundary`: a line that has run on that long is split at `boundary`.
fn no_newline_before(window: &[u8], base: u64, boundary: u64) -> bool {
    let from = (boundary - MAX_ROW_BYTES).saturating_sub(base) as usize;
    let to = ((boundary - base) as usize).min(window.len());
    from <= to && memchr::memchr(b'\n', &window[from..to]).is_none()
}

fn is_utf8_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

/// Valid UTF-8, allowing one character cut off at the end of the sample.
fn is_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(windows)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

/// Fills `buf` from `offset`, returning fewer bytes only at end of file.
fn read_full_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match read_at(file, &mut buf[total..], offset + total as u64) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    fn open_text(bytes: &[u8]) -> (TempDir, LargeFile) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("big.txt");
        fs::write(&path, bytes).unwrap();
        match LargeFile::open(&path, None).unwrap() {
            LargeFileOpen::Text(file) => (dir, file),
            _ => panic!("expected text"),
        }
    }

    fn all_rows(file: &LargeFile) -> Vec<Row> {
        let mut rows = Vec::new();
        let mut start = Some(0);
        while let Some(s) = start {
            let row = file.row(s);
            rows.push(row);
            start = row.next;
        }
        rows
    }

    fn assert_rows_consistent(content: &[u8]) {
        let (_dir, file) = open_text(content);
        let rows = all_rows(&file);
        for pair in rows.windows(2) {
            assert_eq!(file.prev_row_start(pair[1].start), Some(pair[0].start));
        }
        assert_eq!(file.prev_row_start(0), None);
        assert_eq!(file.last_row_start(), rows.last().unwrap().start);
        for row in &rows {
            assert!(row.end - row.start <= 2 * MAX_ROW_BYTES);
            if row.continuation {
                let before = &content[(row.start - MAX_ROW_BYTES) as usize..row.start as usize];
                assert!(
                    !before.contains(&b'\n'),
                    "short line split at {}",
                    row.start
                );
            }
            if row.ends_line() {
                assert_eq!(content[row.end as usize], b'\n');
            }
            assert!(!content[row.start as usize..row.end as usize].contains(&b'\n'));
        }
        let lines = rows.iter().filter(|r| !r.continuation).count();
        assert_eq!(lines, content.iter().filter(|&&b| b == b'\n').count() + 1);
        for offset in (0..=content.len() as u64)
            .step_by(997)
            .chain([content.len() as u64])
        {
            let expected = rows.iter().rev().find(|r| r.start <= offset).unwrap().start;
            assert_eq!(
                file.row_start_at_or_before(offset),
                expected,
                "offset {offset}"
            );
        }
    }

    #[test]
    fn rows_split_long_lines_and_walk_both_ways() {
        let mut content = Vec::new();
        content.extend_from_slice(b"short\r\n\n");
        content.extend(std::iter::repeat_n(b'a', 40_000));
        content.push(b'\n');
        // This line ends exactly on a row boundary.
        content.extend(std::iter::repeat_n(
            b'b',
            MAX_ROW_BYTES as usize * 4 - content.len(),
        ));
        content.extend_from_slice(b"\nlast line");
        assert_rows_consistent(&content);

        content.push(b'\n');
        assert_rows_consistent(&content);
        assert_rows_consistent(b"");
        assert_rows_consistent(b"\n");

        // Lines of exactly `MAX_ROW_BYTES` and just over it, then a run of 3.5 rows' worth.
        let mut edge = Vec::new();
        for len in [
            MAX_ROW_BYTES as usize - 1,
            MAX_ROW_BYTES as usize,
            7,
            MAX_ROW_BYTES as usize + 1,
        ] {
            edge.extend(std::iter::repeat_n(b'c', len));
            edge.push(b'\n');
        }
        edge.extend(std::iter::repeat_n(b'd', MAX_ROW_BYTES as usize * 7 / 2));
        assert_rows_consistent(&edge);
    }

    #[test]
    fn short_lines_crossing_row_boundaries_are_not_split() {
        let line = format!("{{\"id\": 1, \"text\": \"{}\"}}\n", "样本描述 ".repeat(9));
        let content = line.repeat(4 * MAX_ROW_BYTES as usize / line.len());
        assert_rows_consistent(content.as_bytes());
        let (_dir, file) = open_text(content.as_bytes());
        let rows = all_rows(&file);
        assert!(rows.iter().all(|r| !r.continuation));
        assert_eq!(rows.len(), content.lines().count() + 1);
    }

    #[test]
    fn utf8_characters_split_by_row_boundaries_stay_whole() {
        let line: String = "é中".repeat(20_000);
        let content = format!("x{line}\nend");
        let (_dir, file) = open_text(content.as_bytes());
        let rows = all_rows(&file);
        let joined: String = rows
            .iter()
            .take_while(|r| r.start < (1 + line.len()) as u64)
            .map(|r| file.row_text(r))
            .collect();
        assert_eq!(joined, format!("x{line}"));
        assert!(!joined.contains('\u{FFFD}'));
        assert_eq!(file.row_text(rows.last().unwrap()), "end");

        let mid = rows[2].start;
        let (text, truncated) = file.line_text(mid, u64::MAX);
        assert_eq!(text, format!("x{line}"));
        assert!(!truncated);
        let (_, truncated) = file.line_text(mid, 1024);
        assert!(truncated);
    }

    #[test]
    fn line_index_matches_naive_counts() {
        let mut content = Vec::new();
        let mut line_starts = vec![0u64];
        let mut i = 0usize;
        while content.len() < 3 * INDEX_CHUNK_BYTES as usize + 12_345 {
            content.extend(std::iter::repeat_n(b'x', i % 97));
            content.push(b'\n');
            line_starts.push(content.len() as u64);
            i += 1;
        }
        content.extend_from_slice(b"tail");
        let (_dir, file) = open_text(&content);
        let index = LineIndex::new(file.len());
        assert_eq!(index.line_start(&file, 5), LineLookup::NotIndexedYet);
        index.build(&file);

        let progress = index.progress();
        assert_eq!(progress.scanned, file.len());
        assert_eq!(progress.total_lines, Some(line_starts.len() as u64));
        for line in [
            0,
            1,
            2,
            1000,
            25_000,
            line_starts.len() - 2,
            line_starts.len() - 1,
        ] {
            assert_eq!(
                index.line_start(&file, line as u64),
                LineLookup::Found(line_starts[line])
            );
            assert_eq!(index.line_of(&file, line_starts[line]), Some(line as u64));
        }
        assert_eq!(
            index.line_start(&file, line_starts.len() as u64),
            LineLookup::OutOfRange {
                total_lines: line_starts.len() as u64
            }
        );
        let offset = INDEX_CHUNK_BYTES * 2 + 7;
        let naive = content[..offset as usize]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as u64;
        assert_eq!(index.line_of(&file, offset), Some(naive));
    }

    #[test]
    fn find_forward_backward_wrap_and_case() {
        let mut content = vec![b'.'; SEARCH_BLOCK_BYTES as usize + 100];
        // Searching forward from 11 reads blocks starting at 11, so this match straddles the
        // first block boundary.
        let straddle = SEARCH_BLOCK_BYTES as usize + 11 - 3;
        content[straddle..straddle + 6].copy_from_slice(b"Needle");
        content[10..16].copy_from_slice(b"needle");
        let (_dir, file) = open_text(&content);
        let progress = AtomicU64::new(0);
        let cancel = AtomicBool::new(false);
        let find = |text: &str, match_case: bool, from: u64, dir: FindDirection| {
            let query = FindQuery {
                text: text.to_string(),
                match_case,
            };
            file.find(&query, from, dir, &progress, &cancel).unwrap()
        };
        let s = straddle as u64;

        assert_eq!(
            find("needle", false, 11, FindDirection::Forward),
            FindOutcome::Found {
                range: s..s + 6,
                wrapped: false
            }
        );
        assert_eq!(
            find("needle", true, 11, FindDirection::Forward),
            FindOutcome::Found {
                range: 10..16,
                wrapped: true
            }
        );
        assert_eq!(
            find("needle", false, s, FindDirection::Backward),
            FindOutcome::Found {
                range: 10..16,
                wrapped: false
            }
        );
        assert_eq!(
            find("needle", false, 10, FindDirection::Backward),
            FindOutcome::Found {
                range: s..s + 6,
                wrapped: true
            }
        );
        assert_eq!(
            find("Needle", true, 0, FindDirection::Backward),
            FindOutcome::Found {
                range: s..s + 6,
                wrapped: true
            }
        );
        assert_eq!(
            find("absent", false, 0, FindDirection::Forward),
            FindOutcome::NotFound
        );
        assert!(matches!(
            find("", false, 0, FindDirection::Forward),
            FindOutcome::InvalidQuery(_)
        ));

        cancel.store(true, Ordering::Relaxed);
        assert_eq!(
            find("absent", false, 0, FindDirection::Forward),
            FindOutcome::Cancelled
        );
    }

    #[test]
    fn open_detects_binary_utf16_legacy_and_bom() {
        let dir = tempdir().unwrap();
        let write = |name: &str, bytes: &[u8]| {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            LargeFile::open(&path, None).unwrap()
        };

        assert!(matches!(write("bin", b"ab\0cd"), LargeFileOpen::Binary));
        assert!(matches!(
            write("u16", &[0xFF, 0xFE, b'a', 0]),
            LargeFileOpen::UnsupportedEncoding(TextEncoding::Utf16Le)
        ));

        let (gbk, _, _) =
            encoding_rs::GBK.encode("配置说明：极简编辑器测试\n中文路径与内容读写正常\n");
        let LargeFileOpen::Text(file) = write("gbk", &gbk) else {
            panic!("expected text")
        };
        assert_eq!(file.encoding(), TextEncoding::Gbk);
        assert_eq!(file.row_text(&file.row(0)), "配置说明：极简编辑器测试");
        let query = FindQuery {
            text: "内容".to_string(),
            match_case: true,
        };
        let outcome = file.find(
            &query,
            0,
            FindDirection::Forward,
            &AtomicU64::new(0),
            &AtomicBool::new(false),
        );
        assert!(matches!(outcome.unwrap(), FindOutcome::Found { .. }));

        let LargeFileOpen::Text(file) = write("bom", b"\xEF\xBB\xBFhello\r\nworld") else {
            panic!("expected text")
        };
        assert_eq!(file.encoding(), TextEncoding::Utf8);
        let first = file.row(0);
        assert_eq!(file.row_text(&first), "hello");
        assert_eq!(file.row_text(&file.row(first.next.unwrap())), "world");
    }
}
