//! Document I/O: binary & size-class detection, character encoding detection and
//! transcoding (UTF-8, UTF-16LE/BE, GBK, GB18030, Big5, Shift_JIS, EUC-JP, EUC-KR,
//! Windows-1252, and other WHATWG encodings), BOM & line-ending preservation,
//! atomic saves with permission preservation, and external-modification snapshots.

use std::borrow::Cow;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{EncoderResult, Encoding};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

use crate::atomic_write::write_atomic;
use crate::settings::Settings;

/// Number of initial bytes inspected for NUL (`0x00`) binary detection (8 KiB).
pub const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// Default threshold above which files open read-only without syntax highlighting (20 MiB).
pub const DEFAULT_LARGE_FILE_THRESHOLD: u64 = 20 * 1024 * 1024;

/// Default hard threshold above which files are not loaded into memory (200 MiB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 200 * 1024 * 1024;

pub(crate) const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
pub(crate) const UTF16_LE_BOM: [u8; 2] = [0xFF, 0xFE];
pub(crate) const UTF16_BE_BOM: [u8; 2] = [0xFE, 0xFF];

/// Chunk size fed to `chardetng` during legacy encoding detection.
const CHARDET_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum bytes fed to `chardetng` after observing the first non-ASCII byte.
const CHARDET_SAMPLE_AFTER_NON_ASCII: usize = 64 * 1024;

/// Common encodings surfaced in UI "Reopen with Encoding" / "Save with Encoding" menus.
pub const COMMON_ENCODINGS: &[TextEncoding] = &[
    TextEncoding::Utf8,
    TextEncoding::Gbk,
    TextEncoding::Gb18030,
    TextEncoding::Big5,
    TextEncoding::ShiftJis,
    TextEncoding::EucJp,
    TextEncoding::EucKr,
    TextEncoding::Windows1252,
    TextEncoding::Utf16Le,
    TextEncoding::Utf16Be,
];

/// Errors returned by document load, save, and snapshot operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DocumentError {
    /// Filesystem I/O failure.
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Text contains a character that cannot be represented in the target encoding.
    ///
    /// Saving is aborted before touching the file on disk so no silent `?` or HTML
    /// entity replacements are written.
    #[error(
        "cannot encode {path} as {encoding}: character {character:?} (U+{code_point:04X}) at line {line}, column {column} is not representable"
    )]
    UnrepresentableCharacter {
        path: PathBuf,
        encoding: TextEncoding,
        character: char,
        code_point: u32,
        /// 1-based line number of the first unrepresentable character.
        line: usize,
        /// 1-based character column within `line`.
        column: usize,
    },
    /// Attempted to save using a lossy encoding marker ([`TextEncoding::Utf8Lossy`] or
    /// [`TextEncoding::Lossy`]) instead of an explicit clean target encoding.
    #[error(
        "cannot save {path} with lossy encoding {encoding}; select an explicit target encoding first"
    )]
    LossyEncoding {
        path: PathBuf,
        encoding: TextEncoding,
    },
    /// Encoding label is not recognized or cannot be used for text encoding/decoding.
    #[error("unsupported encoding {label:?} for {path}")]
    UnsupportedEncoding { path: PathBuf, label: String },
}

/// Size classification guiding how the UI opens a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileSizeClass {
    /// Normal editable file (`size <= large_file_threshold`).
    Normal,
    /// Large file (`large_file_threshold < size <= max_file_size`):
    /// UI should open read-only with syntax highlighting disabled.
    Large,
    /// Exceeds `max_file_size`: file contents were not read into memory.
    TooLarge,
}

/// Line ending style detected on disk or requested on save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LineEnding {
    /// Unix line feed (`\n`).
    #[default]
    Lf,
    /// Windows carriage-return + line feed (`\r\n`).
    Crlf,
    /// File contained both `\r\n` and bare `\n` line endings.
    Mixed,
}

/// Detected or requested text encoding.
///
/// Lossy decoding (where invalid byte sequences were replaced with `U+FFFD`) is
/// recorded using [`TextEncoding::Utf8Lossy`] for UTF-8 and [`TextEncoding::Lossy`]
/// for all other encodings. Check [`TextEncoding::had_decoding_errors`] (or
/// [`DocumentMeta::had_decoding_errors`] / [`LoadedDocument::should_open_read_only`])
/// so the UI opens lossily decoded files read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum TextEncoding {
    /// Valid UTF-8 text.
    #[default]
    Utf8,
    /// Contained invalid UTF-8 byte sequences and was decoded lossily with U+FFFD.
    Utf8Lossy,
    /// UTF-16 Little Endian.
    Utf16Le,
    /// UTF-16 Big Endian.
    Utf16Be,
    /// Simplified Chinese (GBK).
    Gbk,
    /// Chinese National Standard (GB18030; full Unicode via 1/2/4-byte sequences).
    Gb18030,
    /// Traditional Chinese (Big5).
    Big5,
    /// Japanese (Shift_JIS).
    ShiftJis,
    /// Japanese (EUC-JP).
    EucJp,
    /// Korean (EUC-KR).
    EucKr,
    /// Western European (windows-1252 / Latin-1 superset).
    Windows1252,
    /// Another WHATWG encoding supported by `encoding_rs`, identified by its
    /// canonical WHATWG label (e.g. `"windows-1251"`, `"ISO-8859-2"`, `"KOI8-U"`).
    Other(&'static str),
    /// Decoded with the encoding identified by its canonical WHATWG label (e.g.
    /// `"GBK"`, `"UTF-16LE"`, `"Big5"`), but invalid byte sequences were replaced
    /// with `U+FFFD`.
    ///
    /// Lossy UTF-8 always uses [`TextEncoding::Utf8Lossy`].
    Lossy(&'static str),
}

impl TextEncoding {
    /// Returns the curated list of common encodings for UI encoding pickers.
    pub const fn common_encodings() -> &'static [Self] {
        COMMON_ENCODINGS
    }

    /// Returns `true` if decoding produced `U+FFFD` replacement characters.
    pub const fn had_decoding_errors(self) -> bool {
        matches!(self, Self::Utf8Lossy | Self::Lossy(_))
    }

    /// Returns the underlying clean encoding without lossy status.
    ///
    /// For example, `Utf8Lossy` -> `Utf8`, `Lossy("GBK")` -> `Gbk`, and
    /// `Other("gb18030")` -> `Gb18030`.
    pub fn base_encoding(self) -> Self {
        match self {
            Self::Utf8Lossy => Self::Utf8,
            Self::Lossy(label) | Self::Other(label) => {
                Self::from_label(label).unwrap_or(Self::Other(label))
            }
            other => other,
        }
    }

    /// Returns `true` if this encoding is UTF-8 (clean or lossy).
    pub fn is_utf8(self) -> bool {
        self.base_encoding() == Self::Utf8
    }

    /// Returns `true` if this encoding has a standard byte-order mark (UTF-8, UTF-16LE, UTF-16BE).
    pub fn supports_bom(self) -> bool {
        matches!(
            self.base_encoding(),
            Self::Utf8 | Self::Utf16Le | Self::Utf16Be
        )
    }

    /// Returns the canonical WHATWG encoding label (e.g. `"UTF-8"`, `"UTF-16LE"`, `"GBK"`).
    pub fn canonical_label(self) -> &'static str {
        match self {
            Self::Utf8 | Self::Utf8Lossy => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
            Self::Gbk => "GBK",
            Self::Gb18030 => "gb18030",
            Self::Big5 => "Big5",
            Self::ShiftJis => "Shift_JIS",
            Self::EucJp => "EUC-JP",
            Self::EucKr => "EUC-KR",
            Self::Windows1252 => "windows-1252",
            Self::Other(label) | Self::Lossy(label) => label,
        }
    }

    /// Human-readable encoding label suitable for a status bar or menu item.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf8Lossy => "UTF-8 (Lossy)",
            Self::Utf16Le => "UTF-16 LE",
            Self::Utf16Be => "UTF-16 BE",
            Self::Gbk => "GBK",
            Self::Gb18030 => "GB18030",
            Self::Big5 => "Big5",
            Self::ShiftJis => "Shift_JIS",
            Self::EucJp => "EUC-JP",
            Self::EucKr => "EUC-KR",
            Self::Windows1252 => "Windows-1252",
            Self::Other(label) | Self::Lossy(label) => label,
        }
    }

    /// Parses an encoding from a WHATWG label or variant name (case-insensitive).
    ///
    /// Returns `None` for unrecognized labels or the WHATWG `replacement` pseudo-encoding.
    pub fn from_label(label: &str) -> Option<Self> {
        let trimmed = label.trim();
        if trimmed.eq_ignore_ascii_case("utf16le") || trimmed.eq_ignore_ascii_case("utf-16 le") {
            return Some(Self::Utf16Le);
        }
        if trimmed.eq_ignore_ascii_case("utf16be") || trimmed.eq_ignore_ascii_case("utf-16 be") {
            return Some(Self::Utf16Be);
        }
        if trimmed.eq_ignore_ascii_case("shiftjis") {
            return Some(Self::ShiftJis);
        }
        if trimmed.eq_ignore_ascii_case("eucjp") {
            return Some(Self::EucJp);
        }
        if trimmed.eq_ignore_ascii_case("euckr") {
            return Some(Self::EucKr);
        }
        if trimmed.eq_ignore_ascii_case("windows1252") {
            return Some(Self::Windows1252);
        }

        let enc = Encoding::for_label(trimmed.as_bytes())?;
        if enc == encoding_rs::REPLACEMENT {
            return None;
        }
        Some(Self::from_encoding_rs(enc))
    }

    pub(crate) fn from_encoding_rs(enc: &'static Encoding) -> Self {
        if enc == encoding_rs::UTF_8 {
            Self::Utf8
        } else if enc == encoding_rs::UTF_16LE {
            Self::Utf16Le
        } else if enc == encoding_rs::UTF_16BE {
            Self::Utf16Be
        } else if enc == encoding_rs::GBK {
            Self::Gbk
        } else if enc == encoding_rs::GB18030 {
            Self::Gb18030
        } else if enc == encoding_rs::BIG5 {
            Self::Big5
        } else if enc == encoding_rs::SHIFT_JIS {
            Self::ShiftJis
        } else if enc == encoding_rs::EUC_JP {
            Self::EucJp
        } else if enc == encoding_rs::EUC_KR {
            Self::EucKr
        } else if enc == encoding_rs::WINDOWS_1252 {
            Self::Windows1252
        } else {
            Self::Other(enc.name())
        }
    }

    pub(crate) fn to_encoding_rs(self) -> Option<&'static Encoding> {
        match self.base_encoding() {
            Self::Utf8 => Some(encoding_rs::UTF_8),
            Self::Utf16Le => Some(encoding_rs::UTF_16LE),
            Self::Utf16Be => Some(encoding_rs::UTF_16BE),
            Self::Gbk => Some(encoding_rs::GBK),
            Self::Gb18030 => Some(encoding_rs::GB18030),
            Self::Big5 => Some(encoding_rs::BIG5),
            Self::ShiftJis => Some(encoding_rs::SHIFT_JIS),
            Self::EucJp => Some(encoding_rs::EUC_JP),
            Self::EucKr => Some(encoding_rs::EUC_KR),
            Self::Windows1252 => Some(encoding_rs::WINDOWS_1252),
            Self::Other(label) => {
                let enc = Encoding::for_label(label.as_bytes())?;
                if enc == encoding_rs::REPLACEMENT {
                    None
                } else {
                    Some(enc)
                }
            }
            Self::Utf8Lossy | Self::Lossy(_) => unreachable!("base_encoding strips lossy variants"),
        }
    }

    fn into_lossy(self) -> Self {
        match self.base_encoding() {
            Self::Utf8 => Self::Utf8Lossy,
            other => Self::Lossy(other.canonical_label()),
        }
    }
}

impl fmt::Display for TextEncoding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Lossy(_) => write!(f, "{} (Lossy)", self.base_encoding().display_name()),
            other => f.write_str(other.display_name()),
        }
    }
}

impl Serialize for TextEncoding {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::Utf8 => serializer.serialize_str("Utf8"),
            Self::Utf8Lossy => serializer.serialize_str("Utf8Lossy"),
            Self::Utf16Le => serializer.serialize_str("Utf16Le"),
            Self::Utf16Be => serializer.serialize_str("Utf16Be"),
            Self::Gbk => serializer.serialize_str("Gbk"),
            Self::Gb18030 => serializer.serialize_str("Gb18030"),
            Self::Big5 => serializer.serialize_str("Big5"),
            Self::ShiftJis => serializer.serialize_str("ShiftJis"),
            Self::EucJp => serializer.serialize_str("EucJp"),
            Self::EucKr => serializer.serialize_str("EucKr"),
            Self::Windows1252 => serializer.serialize_str("Windows1252"),
            Self::Other(label) => serializer.serialize_str(label),
            Self::Lossy(label) => serializer.serialize_str(&format!("Lossy:{label}")),
        }
    }
}

impl<'de> Deserialize<'de> for TextEncoding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        match s.as_str() {
            "Utf8" => Ok(Self::Utf8),
            "Utf8Lossy" => Ok(Self::Utf8Lossy),
            "Utf16Le" => Ok(Self::Utf16Le),
            "Utf16Be" => Ok(Self::Utf16Be),
            "Gbk" => Ok(Self::Gbk),
            "Gb18030" => Ok(Self::Gb18030),
            "Big5" => Ok(Self::Big5),
            "ShiftJis" => Ok(Self::ShiftJis),
            "EucJp" => Ok(Self::EucJp),
            "EucKr" => Ok(Self::EucKr),
            "Windows1252" => Ok(Self::Windows1252),
            other => {
                if let Some(rest) = other.strip_prefix("Lossy:") {
                    let base = Self::from_label(rest).ok_or_else(|| {
                        serde::de::Error::custom(format!("unknown text encoding label: {other:?}"))
                    })?;
                    Ok(base.into_lossy())
                } else {
                    Self::from_label(other).ok_or_else(|| {
                        serde::de::Error::custom(format!("unknown text encoding label: {other:?}"))
                    })
                }
            }
        }
    }
}

/// Options controlling how [`load_document`] classifies and decodes a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadOptions {
    /// Byte size threshold above which files are marked [`FileSizeClass::Large`].
    pub large_file_threshold: u64,
    /// Optional hard cap above which files are marked [`FileSizeClass::TooLarge`]
    /// without reading their contents. `None` disables the hard cap.
    pub max_file_size: Option<u64>,
    /// Optional explicit encoding override (used by [`reopen_document`] / "Reopen with Encoding").
    pub encoding_override: Option<TextEncoding>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            large_file_threshold: DEFAULT_LARGE_FILE_THRESHOLD,
            max_file_size: Some(DEFAULT_MAX_FILE_SIZE),
            encoding_override: None,
        }
    }
}

impl LoadOptions {
    /// Derives [`LoadOptions`] from user [`Settings`]. Files above the large-file threshold
    /// are not read ([`FileSizeClass::TooLarge`]); the UI shows them with
    /// [`crate::large_file::LargeFile`] instead.
    pub fn from_settings(settings: &Settings) -> Self {
        let large = settings.large_file_threshold_bytes();
        Self {
            large_file_threshold: large,
            max_file_size: Some(large),
            encoding_override: None,
        }
    }

    /// Returns a copy of `self` with [`Self::encoding_override`] set to `encoding`.
    pub fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        self.encoding_override = Some(encoding);
        self
    }
}

/// Metadata extracted when loading a document, preserved across edits for saving.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentMeta {
    /// File size in bytes on disk when loaded.
    pub size_bytes: u64,
    /// Normal / Large / TooLarge classification.
    pub size_class: FileSizeClass,
    /// `true` if the file was classified as binary.
    pub is_binary: bool,
    /// `true` if the file started with a BOM for its detected encoding
    /// (UTF-8 `EF BB BF`, UTF-16LE `FF FE`, or UTF-16BE `FE FF`).
    pub has_bom: bool,
    /// Detected line-ending style.
    pub line_ending: LineEnding,
    /// `true` if the file was not clean UTF-8 (i.e. `encoding != TextEncoding::Utf8`).
    pub is_non_utf8: bool,
    /// Detected or explicitly selected text encoding (including lossy error status).
    pub encoding: TextEncoding,
}

impl Default for DocumentMeta {
    fn default() -> Self {
        Self {
            size_bytes: 0,
            size_class: FileSizeClass::Normal,
            is_binary: false,
            has_bom: false,
            line_ending: LineEnding::Lf,
            is_non_utf8: false,
            encoding: TextEncoding::Utf8,
        }
    }
}

impl DocumentMeta {
    /// Returns `true` if decoding this document encountered invalid byte sequences
    /// and emitted `U+FFFD` replacement characters.
    pub fn had_decoding_errors(&self) -> bool {
        self.encoding.had_decoding_errors()
    }

    /// Updates metadata in place after a successful [`save_document`] or
    /// [`save_document_with_encoding`] call.
    pub fn apply_save(&mut self, options: &SaveOptions, snapshot: &FileSnapshot) {
        let encoding = options.encoding.base_encoding();
        self.size_bytes = snapshot.size;
        self.is_binary = false;
        self.has_bom = options.has_bom && encoding.supports_bom();
        self.line_ending = options.line_ending;
        self.encoding = encoding;
        self.is_non_utf8 = encoding != TextEncoding::Utf8;
    }
}

/// Payload of a loaded document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentContent {
    /// Decoded text ready for the editor buffer.
    ///
    /// - Matching BOM (UTF-8 / UTF-16LE / UTF-16BE) is stripped and tracked in
    ///   [`DocumentMeta::has_bom`].
    /// - For [`LineEnding::Crlf`], `\r\n` is normalized to `\n` for editing and restored on save.
    /// - For [`LineEnding::Mixed`], original line endings are preserved verbatim.
    Text(String),
    /// Binary file (NUL byte in first 8 KiB, excluding BOM-tagged UTF-16); contents were not decoded.
    Binary,
    /// File exceeded [`LoadOptions::max_file_size`]; contents were not read.
    TooLarge,
}

/// A loaded document together with its metadata and on-disk snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedDocument {
    /// Path that was loaded.
    pub path: PathBuf,
    /// Decoded text or binary / too-large marker.
    pub content: DocumentContent,
    /// Metadata needed for editor configuration and faithful saving.
    pub meta: DocumentMeta,
    /// Snapshot of on-disk state at load time for external-modification detection.
    pub snapshot: FileSnapshot,
}

impl LoadedDocument {
    /// Returns the decoded text if this document is editable/viewable text.
    pub fn as_text(&self) -> Option<&str> {
        match &self.content {
            DocumentContent::Text(s) => Some(s.as_str()),
            DocumentContent::Binary | DocumentContent::TooLarge => None,
        }
    }

    /// Returns `true` if decoding produced replacement characters (`U+FFFD`).
    pub fn had_decoding_errors(&self) -> bool {
        self.meta.had_decoding_errors()
    }

    /// Returns `true` if the UI should open this file read-only (large/too-large file,
    /// binary file, or lossily decoded text with replacement characters).
    pub fn should_open_read_only(&self) -> bool {
        self.meta.size_class != FileSizeClass::Normal
            || self.meta.is_binary
            || self.meta.had_decoding_errors()
    }
}

/// Options controlling how [`save_document`] formats and encodes text.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SaveOptions {
    /// Line ending to emit when writing the file.
    pub line_ending: LineEnding,
    /// Whether to prepend a BOM (UTF-8 `EF BB BF`, UTF-16LE `FF FE`, or UTF-16BE `FE FF`).
    /// Ignored for encodings without a standard BOM.
    pub has_bom: bool,
    /// Target text encoding.
    pub encoding: TextEncoding,
}

impl SaveOptions {
    /// Constructs [`SaveOptions`] that preserve the original file's line ending, BOM,
    /// and encoding from [`DocumentMeta`].
    pub fn from_meta(meta: &DocumentMeta) -> Self {
        Self {
            line_ending: meta.line_ending,
            has_bom: meta.has_bom,
            encoding: meta.encoding,
        }
    }

    /// Returns a copy configured to save in `encoding`.
    ///
    /// When switching to a different encoding, `has_bom` defaults to `true` for
    /// `UTF-16LE`/`UTF-16BE` (so subsequent auto-detection recognizes the file) and
    /// `false` for `UTF-8` and legacy encodings. Chain [`Self::with_bom`] to override.
    pub fn with_encoding(mut self, encoding: TextEncoding) -> Self {
        let target = encoding.base_encoding();
        let same_family = self.encoding.base_encoding() == target;
        self.encoding = encoding;
        if !target.supports_bom() {
            self.has_bom = false;
        } else if !same_family {
            self.has_bom = matches!(target, TextEncoding::Utf16Le | TextEncoding::Utf16Be);
        }
        self
    }

    /// Returns a copy with [`Self::has_bom`] explicitly set.
    pub fn with_bom(mut self, has_bom: bool) -> Self {
        self.has_bom = has_bom;
        self
    }

    /// Returns a copy with [`Self::line_ending`] explicitly set.
    pub fn with_line_ending(mut self, line_ending: LineEnding) -> Self {
        self.line_ending = line_ending;
        self
    }
}

/// Point-in-time fingerprint of a file on disk used to detect external modifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSnapshot {
    /// Last modification timestamp reported by the filesystem.
    pub modified: Option<SystemTime>,
    /// File length in bytes.
    pub size: u64,
    /// Deterministic 64-bit hash of the raw on-disk bytes (`None` if contents were not read,
    /// e.g. for `Binary` or `TooLarge` files).
    pub content_hash: Option<u64>,
}

/// Result of comparing a [`FileSnapshot`] against the current file on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalChange {
    /// File on disk matches the snapshot (no reload needed).
    Unchanged,
    /// File on disk was modified externally (UI should reload if clean or prompt if dirty).
    Modified,
    /// File was deleted (or moved away) on disk.
    Deleted,
}

impl FileSnapshot {
    /// Captures a fresh snapshot of `path`, hashing its raw bytes on disk.
    pub fn capture(path: &Path) -> Result<Self, DocumentError> {
        let mut file = File::open(path).map_err(|source| DocumentError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let meta = file.metadata().map_err(|source| DocumentError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        let mut bytes = Vec::with_capacity(meta.len().min(64 * 1024 * 1024) as usize);
        file.read_to_end(&mut bytes)
            .map_err(|source| DocumentError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        let meta_after = file.metadata().unwrap_or(meta);
        Ok(Self {
            modified: meta_after.modified().ok(),
            size: bytes.len() as u64,
            content_hash: Some(hash_bytes(&bytes)),
        })
    }

    /// Fast external-modification check against `path`.
    ///
    /// 1. Missing file -> [`ExternalChange::Deleted`].
    /// 2. Size mismatch -> [`ExternalChange::Modified`] (no file read).
    /// 3. Same size & same mtime -> [`ExternalChange::Unchanged`] (stat-only fast path).
    /// 4. Same size & different mtime -> hashes file content if `self.content_hash` is `Some`
    ///    so mtime-only touches (e.g. `touch` or no-op checkout) still report `Unchanged`.
    pub fn check(&self, path: &Path) -> Result<ExternalChange, DocumentError> {
        self.check_impl(path, false)
    }

    /// Thorough external-modification check that always verifies the content hash when
    /// `self.content_hash` is `Some` and sizes match — catching even same-size, same-mtime
    /// overwrites on coarse-grained filesystems.
    ///
    /// Recommended when responding to a file-watcher notification for an open document.
    pub fn check_thorough(&self, path: &Path) -> Result<ExternalChange, DocumentError> {
        self.check_impl(path, true)
    }

    fn check_impl(&self, path: &Path, always_hash: bool) -> Result<ExternalChange, DocumentError> {
        let meta = match fs::metadata(path) {
            Ok(m) => m,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(ExternalChange::Deleted);
            }
            Err(source) => {
                return Err(DocumentError::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };

        if meta.len() != self.size {
            return Ok(ExternalChange::Modified);
        }

        let current_mtime = meta.modified().ok();
        let mtime_matches = self.modified.is_some() && current_mtime == self.modified;

        if mtime_matches && !always_hash {
            return Ok(ExternalChange::Unchanged);
        }

        if let Some(expected_hash) = self.content_hash {
            let disk_hash = hash_file(path)?;
            if disk_hash == expected_hash {
                Ok(ExternalChange::Unchanged)
            } else {
                Ok(ExternalChange::Modified)
            }
        } else if mtime_matches {
            Ok(ExternalChange::Unchanged)
        } else {
            Ok(ExternalChange::Modified)
        }
    }
}

/// Loads a document from disk according to `options`.
///
/// - Inspects file size before allocating memory (`TooLarge` files are never read).
/// - Checks UTF-8 / UTF-16LE / UTF-16BE BOMs before binary NUL sniffing so BOM-tagged
///   UTF-16 files are decoded as text instead of rejected as binary.
/// - Fast-paths valid UTF-8 (with or without BOM).
/// - Uses `chardetng` (with a `cn` TLD hint favoring GBK/GB18030 for CJK alongside
///   Big5, Shift_JIS, EUC-JP, EUC-KR, Windows-1252, etc.) when bytes are not valid UTF-8.
/// - Respects [`LoadOptions::encoding_override`] when set (see [`reopen_document`]).
/// - Captures a [`FileSnapshot`] from the same open file handle.
pub fn load_document(path: &Path, options: &LoadOptions) -> Result<LoadedDocument, DocumentError> {
    let mut file = File::open(path).map_err(|source| DocumentError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let meta = file.metadata().map_err(|source| DocumentError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let size_bytes = meta.len();
    let modified = meta.modified().ok();

    let size_class = if options.max_file_size.is_some_and(|max| size_bytes > max) {
        FileSizeClass::TooLarge
    } else if size_bytes > options.large_file_threshold {
        FileSizeClass::Large
    } else {
        FileSizeClass::Normal
    };

    if size_class == FileSizeClass::TooLarge {
        return Ok(LoadedDocument {
            path: path.to_path_buf(),
            content: DocumentContent::TooLarge,
            meta: DocumentMeta {
                size_bytes,
                size_class,
                is_binary: false,
                has_bom: false,
                line_ending: LineEnding::Lf,
                is_non_utf8: false,
                encoding: TextEncoding::Utf8,
            },
            snapshot: FileSnapshot {
                modified,
                size: size_bytes,
                content_hash: None,
            },
        });
    }

    // Read up to 8 KiB first so binary files don't allocate megabytes before rejection.
    let mut sniff = vec![0u8; BINARY_SNIFF_BYTES.min(size_bytes as usize)];
    let sniff_len = read_up_to(&mut file, &mut sniff).map_err(|source| DocumentError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    sniff.truncate(sniff_len);

    // Check BOMs before raw-byte NUL sniffing so UTF-16LE/BE files with BOM are not
    // misclassified as binary. When an explicit encoding override is requested, skip
    // auto-binary rejection so callers can reopen BOM-less UTF-16 files too.
    if options.encoding_override.is_none() && is_binary_sniff(&sniff) {
        return Ok(LoadedDocument {
            path: path.to_path_buf(),
            content: DocumentContent::Binary,
            meta: DocumentMeta {
                size_bytes,
                size_class,
                is_binary: true,
                has_bom: false,
                line_ending: LineEnding::Lf,
                is_non_utf8: false,
                encoding: TextEncoding::Utf8,
            },
            snapshot: FileSnapshot {
                modified,
                size: size_bytes,
                content_hash: None,
            },
        });
    }

    // Read the rest of the file into `bytes`.
    let mut bytes = Vec::with_capacity(size_bytes as usize);
    bytes.extend_from_slice(&sniff);
    file.read_to_end(&mut bytes)
        .map_err(|source| DocumentError::Io {
            path: path.to_path_buf(),
            source,
        })?;

    let final_meta = file.metadata().unwrap_or(meta);
    let actual_size = bytes.len() as u64;
    let content_hash = hash_bytes(&bytes);

    let (decoded, encoding, has_bom) = match options.encoding_override {
        Some(requested) => decode_with_explicit_encoding(path, &bytes, requested)?,
        None => decode_auto(&bytes),
    };

    let is_non_utf8 = encoding != TextEncoding::Utf8;
    let line_ending = detect_line_ending(decoded.as_bytes());
    let text = match line_ending {
        LineEnding::Crlf => decoded.replace("\r\n", "\n"),
        LineEnding::Lf | LineEnding::Mixed => decoded,
    };

    Ok(LoadedDocument {
        path: path.to_path_buf(),
        content: DocumentContent::Text(text),
        meta: DocumentMeta {
            size_bytes: actual_size,
            size_class,
            is_binary: false,
            has_bom,
            line_ending,
            is_non_utf8,
            encoding,
        },
        snapshot: FileSnapshot {
            modified: final_meta.modified().ok(),
            size: actual_size,
            content_hash: Some(content_hash),
        },
    })
}

/// Reopens and reinterprets `path` using an explicitly chosen [`TextEncoding`].
///
/// Intended for a status-bar "Reopen with Encoding" menu. Bypasses automatic
/// encoding detection and binary NUL sniffing (while still respecting
/// [`LoadOptions::large_file_threshold`] and [`LoadOptions::max_file_size`]).
pub fn reopen_document(
    path: &Path,
    encoding: TextEncoding,
    options: &LoadOptions,
) -> Result<LoadedDocument, DocumentError> {
    let override_opts = options.clone().with_encoding(encoding);
    load_document(path, &override_opts)
}

/// Atomically saves `text` to `path`, preserving existing file permissions, BOM,
/// line endings, and target encoding.
///
/// Returns [`DocumentError::UnrepresentableCharacter`] without touching `path` if
/// `text` contains any character that cannot be represented in `options.encoding`,
/// and [`DocumentError::LossyEncoding`] if `options.encoding` is lossy.
///
/// Writes to a temporary file in the same directory, calls `sync_all`, copies existing
/// permissions, atomically renames over `path`, and returns an updated [`FileSnapshot`]
/// so the caller will not mistake its own save for an external modification.
pub fn save_document(
    path: &Path,
    text: &str,
    options: &SaveOptions,
) -> Result<FileSnapshot, DocumentError> {
    let encoded = encode_for_save(path, text, options)?;
    let written_path = write_atomic(path, &encoded, true).map_err(|source| DocumentError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let modified = fs::metadata(&written_path)
        .ok()
        .and_then(|m| m.modified().ok());

    Ok(FileSnapshot {
        modified,
        size: encoded.len() as u64,
        content_hash: Some(hash_bytes(&encoded)),
    })
}

/// Atomically saves `text` to `path` re-encoded as `encoding`.
///
/// Shorthand for `save_document(path, text, &options.clone().with_encoding(encoding))`.
/// Uses BOM defaults from [`SaveOptions::with_encoding`] (`true` for UTF-16LE/BE, `false`
/// for UTF-8 and legacy encodings unless staying within the same encoding family).
/// If you need explicit BOM control (e.g. UTF-8 with BOM), build [`SaveOptions`] with
/// [`SaveOptions::with_encoding`] and [`SaveOptions::with_bom`] and call [`save_document`].
pub fn save_document_with_encoding(
    path: &Path,
    text: &str,
    options: &SaveOptions,
    encoding: TextEncoding,
) -> Result<FileSnapshot, DocumentError> {
    let effective = options.clone().with_encoding(encoding);
    save_document(path, text, &effective)
}

/// Returns `true` if `bytes` contains a NUL (`0x00`) byte within its first [`BINARY_SNIFF_BYTES`].
pub fn is_binary_bytes(bytes: &[u8]) -> bool {
    let sample_len = bytes.len().min(BINARY_SNIFF_BYTES);
    bytes[..sample_len].contains(&0)
}

/// Decodes raw file bytes into a BOM-stripped UTF-8 `String` using `encoding` (lossily on
/// invalid byte sequences). Useful for normalizing Git index blobs to match an editor buffer.
pub fn decode_bytes_with_encoding(bytes: &[u8], encoding: TextEncoding) -> String {
    match decode_with_explicit_encoding(Path::new(""), bytes, encoding) {
        Ok((text, _, _)) => text,
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Detects the dominant line-ending convention in `bytes`.
pub fn detect_line_ending(bytes: &[u8]) -> LineEnding {
    let mut crlf = 0usize;
    let mut lf = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            if i > 0 && bytes[i - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }

    match (crlf > 0, lf > 0) {
        (true, false) => LineEnding::Crlf,
        (true, true) => LineEnding::Mixed,
        (false, _) => LineEnding::Lf,
    }
}

pub(crate) fn is_binary_sniff(sniff: &[u8]) -> bool {
    if sniff.starts_with(&UTF8_BOM) {
        return is_binary_bytes(&sniff[UTF8_BOM.len()..]);
    }
    if sniff.starts_with(&UTF16_LE_BOM) || sniff.starts_with(&UTF16_BE_BOM) {
        // UTF-16 ASCII contains raw NUL bytes in every code unit, so check for
        // UTF-16 NUL code units (`[0x00, 0x00]`) instead. This also rejects
        // UTF-32LE (`FF FE 00 00 ...`) and binary blobs that happen to start with FF FE.
        return has_utf16_nul(&sniff[2..]);
    }
    is_binary_bytes(sniff)
}

fn has_utf16_nul(bytes_after_bom: &[u8]) -> bool {
    let sample = &bytes_after_bom[..bytes_after_bom.len().min(BINARY_SNIFF_BYTES)];
    sample.as_chunks::<2>().0.contains(&[0, 0])
}

fn decode_auto(bytes: &[u8]) -> (String, TextEncoding, bool) {
    if let Some(body) = bytes.strip_prefix(&UTF8_BOM) {
        return match std::str::from_utf8(body) {
            Ok(s) => (s.to_owned(), TextEncoding::Utf8, true),
            Err(_) => (
                String::from_utf8_lossy(body).into_owned(),
                TextEncoding::Utf8Lossy,
                true,
            ),
        };
    }

    if let Some(body) = bytes.strip_prefix(&UTF16_LE_BOM) {
        let (decoded, had_errors) = encoding_rs::UTF_16LE.decode_without_bom_handling(body);
        let encoding = if had_errors {
            TextEncoding::Utf16Le.into_lossy()
        } else {
            TextEncoding::Utf16Le
        };
        return (decoded.into_owned(), encoding, true);
    }

    if let Some(body) = bytes.strip_prefix(&UTF16_BE_BOM) {
        let (decoded, had_errors) = encoding_rs::UTF_16BE.decode_without_bom_handling(body);
        let encoding = if had_errors {
            TextEncoding::Utf16Be.into_lossy()
        } else {
            TextEncoding::Utf16Be
        };
        return (decoded.into_owned(), encoding, true);
    }

    // Fast path: valid UTF-8 without BOM (covers ASCII and normal UTF-8 with zero detector overhead).
    if let Ok(s) = std::str::from_utf8(bytes) {
        return (s.to_owned(), TextEncoding::Utf8, false);
    }

    // Invalid UTF-8 without BOM: run chardetng with a `cn` TLD hint favoring GBK/GB18030
    // for Simplified Chinese while still accurately distinguishing Big5, Shift_JIS, EUC-JP,
    // EUC-KR, Windows-1252, and other legacy encodings.
    let guessed = detect_legacy_encoding(bytes);
    let (decoded_cow, had_errors) = guessed.decode_without_bom_handling(bytes);
    let decoded = decoded_cow.into_owned();

    let mut base = TextEncoding::from_encoding_rs(guessed);
    // WHATWG GBK and GB18030 share the same decoder; chardetng always guesses GBK.
    // Promote to GB18030 if the cleanly decoded text contains characters requiring
    // 4-byte GB18030 sequences (outside 2-byte GBK) so saving round-trips losslessly.
    if base == TextEncoding::Gbk && !had_errors && !is_representable_in_gbk(&decoded) {
        base = TextEncoding::Gb18030;
    }

    let encoding = if had_errors { base.into_lossy() } else { base };
    (decoded, encoding, false)
}

fn decode_with_explicit_encoding(
    path: &Path,
    bytes: &[u8],
    requested: TextEncoding,
) -> Result<(String, TextEncoding, bool), DocumentError> {
    let target = requested.base_encoding();

    let (body, has_bom) = match target {
        TextEncoding::Utf8 => match bytes.strip_prefix(&UTF8_BOM) {
            Some(rest) => (rest, true),
            None => (bytes, false),
        },
        TextEncoding::Utf16Le => match bytes.strip_prefix(&UTF16_LE_BOM) {
            Some(rest) => (rest, true),
            None => (bytes, false),
        },
        TextEncoding::Utf16Be => match bytes.strip_prefix(&UTF16_BE_BOM) {
            Some(rest) => (rest, true),
            None => (bytes, false),
        },
        _ => (bytes, false),
    };

    if target == TextEncoding::Utf8 {
        return match std::str::from_utf8(body) {
            Ok(s) => Ok((s.to_owned(), TextEncoding::Utf8, has_bom)),
            Err(_) => Ok((
                String::from_utf8_lossy(body).into_owned(),
                TextEncoding::Utf8Lossy,
                has_bom,
            )),
        };
    }

    let enc = target
        .to_encoding_rs()
        .ok_or_else(|| DocumentError::UnsupportedEncoding {
            path: path.to_path_buf(),
            label: requested.canonical_label().to_owned(),
        })?;

    let (decoded, had_errors) = enc.decode_without_bom_handling(body);
    let encoding = if had_errors {
        target.into_lossy()
    } else {
        target
    };
    Ok((decoded.into_owned(), encoding, has_bom))
}

pub(crate) fn detect_legacy_encoding(bytes: &[u8]) -> &'static Encoding {
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    let mut offset = 0usize;
    let mut non_ascii_bytes_sampled = 0usize;
    let mut seen_non_ascii = false;

    while offset < bytes.len() {
        let end = (offset + CHARDET_CHUNK_BYTES).min(bytes.len());
        let is_eof = end == bytes.len();
        let chunk = &bytes[offset..end];

        // Per chardetng docs, only pass `last = true` when the entire stream was fed.
        let now_has_non_ascii = detector.feed(chunk, is_eof);
        if now_has_non_ascii {
            if seen_non_ascii {
                non_ascii_bytes_sampled += chunk.len();
            } else {
                seen_non_ascii = true;
            }
        }

        offset = end;
        if seen_non_ascii && non_ascii_bytes_sampled >= CHARDET_SAMPLE_AFTER_NON_ASCII {
            break;
        }
    }

    // First query without a TLD bias so GBK, Big5, Shift_JIS, EUC-JP, EUC-KR,
    // Windows-1252, and other legacy encodings compete fairly by statistical score.
    let generic = detector.guess(None, Utf8Detection::Deny);
    if generic != encoding_rs::WINDOWS_1252 {
        return generic;
    }

    // `guess(None, Deny)` returns `WINDOWS_1252` both when Western text genuinely
    // scored > 0 and when every candidate was disqualified or scored <= 0 (fallback).
    // Probe with a `cn` TLD hint:
    // - If `cn` falls back to `GBK` even though `GBK` itself has decoding errors,
    //   then no candidate (including Windows-1252) scored > 0, so prefer `GBK` to
    //   surface decoding errors instead of silently mapping bytes as Latin-1.
    // - If `bytes` contains C1 bytes unassigned in Windows-1252 (`0x81`, `0x8D`,
    //   `0x8F`, `0x90`, `0x9D`), chardetng disqualified Windows-1252, so `generic`
    //   was only a fallback and `GBK` is the genuine match.
    let cn = detector.guess(Some(b"cn"), Utf8Detection::Deny);
    if cn == encoding_rs::GBK {
        let (_, gbk_had_errors) = encoding_rs::GBK.decode_without_bom_handling(bytes);
        if gbk_had_errors
            || bytes
                .iter()
                .any(|&b| matches!(b, 0x81 | 0x8D | 0x8F | 0x90 | 0x9D))
        {
            return encoding_rs::GBK;
        }
    }

    generic
}

fn is_representable_in_gbk(text: &str) -> bool {
    let mut encoder = encoding_rs::GBK.new_encoder();
    let mut scratch = [0u8; 4096];
    let mut offset = 0usize;
    while offset < text.len() {
        let (result, read, _) =
            encoder.encode_from_utf8_without_replacement(&text[offset..], &mut scratch, true);
        offset += read;
        match result {
            EncoderResult::InputEmpty => return true,
            EncoderResult::OutputFull => continue,
            EncoderResult::Unmappable(_) => return false,
        }
    }
    true
}

fn encode_for_save(
    path: &Path,
    text: &str,
    options: &SaveOptions,
) -> Result<Vec<u8>, DocumentError> {
    if options.encoding.had_decoding_errors() {
        return Err(DocumentError::LossyEncoding {
            path: path.to_path_buf(),
            encoding: options.encoding,
        });
    }

    let target = options.encoding.base_encoding();

    // Avoid doubling BOM if caller's buffer somehow starts with U+FEFF.
    let body = if options.has_bom && target.supports_bom() {
        text.strip_prefix('\u{FEFF}').unwrap_or(text)
    } else {
        text
    };

    let normalized = normalize_line_endings(body, options.line_ending);

    match target {
        TextEncoding::Utf8 => {
            let extra = if options.has_bom { UTF8_BOM.len() } else { 0 };
            let mut out = Vec::with_capacity(normalized.len() + extra);
            if options.has_bom {
                out.extend_from_slice(&UTF8_BOM);
            }
            out.extend_from_slice(normalized.as_bytes());
            Ok(out)
        }
        TextEncoding::Utf16Le => {
            let extra = if options.has_bom {
                UTF16_LE_BOM.len()
            } else {
                0
            };
            let mut out = Vec::with_capacity(normalized.len().saturating_mul(2) + extra);
            if options.has_bom {
                out.extend_from_slice(&UTF16_LE_BOM);
            }
            for unit in normalized.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            Ok(out)
        }
        TextEncoding::Utf16Be => {
            let extra = if options.has_bom {
                UTF16_BE_BOM.len()
            } else {
                0
            };
            let mut out = Vec::with_capacity(normalized.len().saturating_mul(2) + extra);
            if options.has_bom {
                out.extend_from_slice(&UTF16_BE_BOM);
            }
            for unit in normalized.encode_utf16() {
                out.extend_from_slice(&unit.to_be_bytes());
            }
            Ok(out)
        }
        _ => {
            let enc = target
                .to_encoding_rs()
                .ok_or_else(|| DocumentError::UnsupportedEncoding {
                    path: path.to_path_buf(),
                    label: options.encoding.canonical_label().to_owned(),
                })?;
            encode_legacy_strict(path, &normalized, enc, target)
        }
    }
}

fn normalize_line_endings(text: &str, line_ending: LineEnding) -> Cow<'_, str> {
    match line_ending {
        LineEnding::Mixed => Cow::Borrowed(text),
        LineEnding::Lf => {
            if !text.contains("\r\n") {
                return Cow::Borrowed(text);
            }
            Cow::Owned(text.replace("\r\n", "\n"))
        }
        LineEnding::Crlf => {
            let bytes = text.as_bytes();
            let mut needs_change = false;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
                    needs_change = true;
                    break;
                }
            }
            if !needs_change {
                return Cow::Borrowed(text);
            }
            let mut out = String::with_capacity(text.len() + 64);
            let mut last = 0usize;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'\n' && (i == 0 || bytes[i - 1] != b'\r') {
                    out.push_str(&text[last..i]);
                    out.push_str("\r\n");
                    last = i + 1;
                }
            }
            out.push_str(&text[last..]);
            Cow::Owned(out)
        }
    }
}

fn encode_legacy_strict(
    path: &Path,
    text: &str,
    enc: &'static Encoding,
    encoding: TextEncoding,
) -> Result<Vec<u8>, DocumentError> {
    let mut encoder = enc.new_encoder();
    let initial_cap = encoder
        .max_buffer_length_from_utf8_without_replacement(text.len())
        .unwrap_or_else(|| text.len().saturating_mul(4))
        .max(16);
    let mut out = Vec::with_capacity(initial_cap);
    let mut total_read = 0usize;

    loop {
        let (result, read) =
            encoder.encode_from_utf8_to_vec_without_replacement(&text[total_read..], &mut out, true);
        total_read += read;
        match result {
            EncoderResult::InputEmpty => return Ok(out),
            EncoderResult::OutputFull => {
                let remaining = text.len() - total_read;
                let needed = encoder
                    .max_buffer_length_from_utf8_without_replacement(remaining)
                    .unwrap_or_else(|| remaining.saturating_mul(4))
                    .max(64);
                out.reserve(needed);
            }
            EncoderResult::Unmappable(ch) => {
                let char_start = total_read.saturating_sub(ch.len_utf8());
                let (line, column) = line_and_column(text, char_start);
                return Err(DocumentError::UnrepresentableCharacter {
                    path: path.to_path_buf(),
                    encoding,
                    character: ch,
                    code_point: ch as u32,
                    line,
                    column,
                });
            }
        }
    }
}

fn line_and_column(text: &str, byte_offset: usize) -> (usize, usize) {
    let prefix = &text[..byte_offset.min(text.len())];
    let mut line = 1usize;
    let mut last_newline_end = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            line += 1;
            last_newline_end = idx + 1;
        }
    }
    let col = prefix[last_newline_end..].chars().count() + 1;
    (line, col)
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn hash_file(path: &Path) -> Result<u64, DocumentError> {
    let mut file = File::open(path).map_err(|source| DocumentError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = FastHasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| DocumentError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.write(&buf[..n]);
    }
    Ok(hasher.finish())
}

/// Deterministic, fast, chunked 64-bit hash (zero extra dependencies, streaming-safe).
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = FastHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

struct FastHasher {
    state: u64,
    total_len: u64,
    tail: [u8; 8],
    tail_len: usize,
}

impl FastHasher {
    const SEED: u64 = 0x9E37_79B9_7F4A_7C15;
    const MUL1: u64 = 0xBF58_476D_1CE4_E5B9;
    const MUL2: u64 = 0x94D0_49BB_1331_11EB;

    fn new() -> Self {
        Self {
            state: Self::SEED,
            total_len: 0,
            tail: [0; 8],
            tail_len: 0,
        }
    }

    #[inline]
    fn mix_word(&mut self, word: u64) {
        let mut x = word.wrapping_mul(Self::MUL1);
        x = (x ^ (x >> 30)).wrapping_mul(Self::MUL2);
        self.state ^= x;
        self.state = self
            .state
            .rotate_left(27)
            .wrapping_mul(Self::MUL1)
            .wrapping_add(0x52DC_E729);
    }

    fn write(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.tail_len > 0 {
            let need = 8 - self.tail_len;
            let take = need.min(data.len());
            self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&data[..take]);
            self.tail_len += take;
            data = &data[take..];
            if self.tail_len == 8 {
                let word = u64::from_le_bytes(self.tail);
                self.mix_word(word);
                self.tail_len = 0;
            }
        }

        let (chunks, rem) = data.as_chunks::<8>();
        for &chunk in chunks {
            let word = u64::from_le_bytes(chunk);
            self.mix_word(word);
        }

        if !rem.is_empty() {
            self.tail[..rem.len()].copy_from_slice(rem);
            self.tail_len = rem.len();
        }
    }

    fn finish(mut self) -> u64 {
        if self.tail_len > 0 {
            let mut last = [0u8; 8];
            last[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            self.mix_word(u64::from_le_bytes(last));
        }
        let mut h = self.state ^ self.total_len;
        h = (h ^ (h >> 30)).wrapping_mul(Self::MUL1);
        h = (h ^ (h >> 27)).wrapping_mul(Self::MUL2);
        h ^ (h >> 31)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn streaming_hash_matches_single_shot_hash() {
        let data: Vec<u8> = (0u8..=255).cycle().take(10_003).collect();
        let single = hash_bytes(&data);
        let mut streaming = FastHasher::new();
        for chunk in data.chunks(37) {
            streaming.write(chunk);
        }
        assert_eq!(single, streaming.finish());
    }

    #[test]
    fn binary_detection_within_8kb_and_beyond() {
        let dir = tempdir().unwrap();

        let bin_path = dir.path().join("bin.dat");
        let mut buf = vec![b'a'; 100];
        buf[50] = 0;
        fs::write(&bin_path, &buf).unwrap();

        let doc = load_document(&bin_path, &LoadOptions::default()).unwrap();
        assert_eq!(doc.content, DocumentContent::Binary);
        assert!(doc.meta.is_binary);
        assert!(doc.should_open_read_only());

        // UTF-32LE BOM (`FF FE 00 00`) is still classified as binary, not UTF-16LE.
        let utf32_path = dir.path().join("utf32le.dat");
        fs::write(&utf32_path, [0xFF, 0xFE, 0x00, 0x00, b'a', 0, 0, 0]).unwrap();
        let doc_u32 = load_document(&utf32_path, &LoadOptions::default()).unwrap();
        assert_eq!(doc_u32.content, DocumentContent::Binary);
        assert!(doc_u32.meta.is_binary);

        // NUL byte after 8 KiB is NOT flagged as binary by the 8KB sniffer.
        let late_nul = dir.path().join("late_nul.txt");
        let mut buf2 = vec![b'x'; BINARY_SNIFF_BYTES + 16];
        buf2[BINARY_SNIFF_BYTES + 4] = 0;
        fs::write(&late_nul, &buf2).unwrap();
        let doc2 = load_document(&late_nul, &LoadOptions::default()).unwrap();
        assert!(!doc2.meta.is_binary);
        assert!(matches!(doc2.content, DocumentContent::Text(_)));
    }

    #[test]
    fn size_classification_normal_large_too_large() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sized.txt");
        fs::write(&path, "a".repeat(200)).unwrap();

        let opts_normal = LoadOptions {
            large_file_threshold: 500,
            max_file_size: Some(1000),
            ..Default::default()
        };
        let d1 = load_document(&path, &opts_normal).unwrap();
        assert_eq!(d1.meta.size_class, FileSizeClass::Normal);
        assert!(!d1.should_open_read_only());

        let opts_large = LoadOptions {
            large_file_threshold: 100,
            max_file_size: Some(500),
            ..Default::default()
        };
        let d2 = load_document(&path, &opts_large).unwrap();
        assert_eq!(d2.meta.size_class, FileSizeClass::Large);
        assert!(d2.should_open_read_only());
        assert_eq!(d2.as_text().unwrap().len(), 200);

        let opts_too_large = LoadOptions {
            large_file_threshold: 50,
            max_file_size: Some(100),
            ..Default::default()
        };
        let d3 = load_document(&path, &opts_too_large).unwrap();
        assert_eq!(d3.meta.size_class, FileSizeClass::TooLarge);
        assert_eq!(d3.content, DocumentContent::TooLarge);
        assert!(d3.should_open_read_only());
    }

    #[test]
    fn crlf_and_bom_round_trip_save() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("win.txt");

        let mut original = Vec::new();
        original.extend_from_slice(&UTF8_BOM);
        original.extend_from_slice(b"line 1\r\nline 2\r\n\xe4\xb8\xad\xe6\x96\x87\r\n");
        fs::write(&path, &original).unwrap();

        let loaded = load_document(&path, &LoadOptions::default()).unwrap();
        assert!(loaded.meta.has_bom);
        assert_eq!(loaded.meta.line_ending, LineEnding::Crlf);
        assert!(!loaded.meta.is_non_utf8);
        assert_eq!(loaded.meta.encoding, TextEncoding::Utf8);
        assert!(!loaded.had_decoding_errors());
        assert_eq!(loaded.as_text(), Some("line 1\nline 2\n中文\n"));

        // Edit in LF-normalized buffer and save back using original metadata.
        let edited = format!("{}line 4\n", loaded.as_text().unwrap());
        let snap = save_document(&path, &edited, &SaveOptions::from_meta(&loaded.meta)).unwrap();

        let saved_raw = fs::read(&path).unwrap();
        assert!(saved_raw.starts_with(&UTF8_BOM));
        assert_eq!(
            &saved_raw[3..],
            "line 1\r\nline 2\r\n中文\r\nline 4\r\n".as_bytes()
        );
        assert_eq!(snap.check(&path).unwrap(), ExternalChange::Unchanged);
        assert_eq!(
            snap.check_thorough(&path).unwrap(),
            ExternalChange::Unchanged
        );
    }

    #[test]
    fn mixed_line_endings_and_non_utf8_detection() {
        let dir = tempdir().unwrap();
        let mixed_path = dir.path().join("mixed.txt");
        fs::write(&mixed_path, b"one\r\ntwo\nthree\r\n").unwrap();

        let loaded = load_document(&mixed_path, &LoadOptions::default()).unwrap();
        assert_eq!(loaded.meta.line_ending, LineEnding::Mixed);
        assert_eq!(loaded.as_text(), Some("one\r\ntwo\nthree\r\n"));

        save_document(
            &mixed_path,
            loaded.as_text().unwrap(),
            &SaveOptions::from_meta(&loaded.meta),
        )
        .unwrap();
        assert_eq!(fs::read(&mixed_path).unwrap(), b"one\r\ntwo\nthree\r\n");

        // UTF-8 BOM + invalid UTF-8 bytes is flagged as Utf8Lossy and read-only.
        let bad_utf8 = dir.path().join("bad_utf8.txt");
        fs::write(&bad_utf8, [0xEF, 0xBB, 0xBF, b'a', b'b', 0xFF, 0xFE, b'\n']).unwrap();
        let loaded_bad = load_document(&bad_utf8, &LoadOptions::default()).unwrap();
        assert!(loaded_bad.meta.is_non_utf8);
        assert!(loaded_bad.meta.has_bom);
        assert_eq!(loaded_bad.meta.encoding, TextEncoding::Utf8Lossy);
        assert!(loaded_bad.had_decoding_errors());
        assert!(loaded_bad.should_open_read_only());
        assert!(loaded_bad.as_text().unwrap().contains('\u{FFFD}'));
    }

    #[test]
    fn gbk_and_gb18030_round_trip() {
        let dir = tempdir().unwrap();

        // Pure GBK Chinese text with CRLF.
        let gbk_text = "配置说明：极简编辑器测试\r\n中文路径与内容读写正常\r\n";
        let (gbk_bytes, _, had_err) = encoding_rs::GBK.encode(gbk_text);
        assert!(!had_err);
        let gbk_path = dir.path().join("chinese_gbk.txt");
        fs::write(&gbk_path, &*gbk_bytes).unwrap();

        let loaded = load_document(&gbk_path, &LoadOptions::default()).unwrap();
        assert_eq!(loaded.meta.encoding, TextEncoding::Gbk);
        assert!(loaded.meta.is_non_utf8);
        assert!(!loaded.meta.has_bom);
        assert!(!loaded.had_decoding_errors());
        assert!(!loaded.should_open_read_only());
        assert_eq!(loaded.meta.line_ending, LineEnding::Crlf);
        assert_eq!(
            loaded.as_text(),
            Some("配置说明：极简编辑器测试\n中文路径与内容读写正常\n")
        );

        // Edit and save back in GBK (preserving CRLF).
        let edited = format!("{}新增一行中文\n", loaded.as_text().unwrap());
        save_document(&gbk_path, &edited, &SaveOptions::from_meta(&loaded.meta)).unwrap();
        let saved_bytes = fs::read(&gbk_path).unwrap();
        let (expected_bytes, _, _) = encoding_rs::GBK
            .encode("配置说明：极简编辑器测试\r\n中文路径与内容读写正常\r\n新增一行中文\r\n");
        assert_eq!(saved_bytes, &*expected_bytes);

        // GB18030 file containing 4-byte Unicode characters (emoji + CJK Ext-B).
        let gb18030_text = "GB18030 编码测试：中文字符 🚀 𠮷 结束\n";
        let (gb18030_bytes, _, had_err2) = encoding_rs::GB18030.encode(gb18030_text);
        assert!(!had_err2);
        let gb18030_path = dir.path().join("chinese_gb18030.txt");
        fs::write(&gb18030_path, &*gb18030_bytes).unwrap();

        let loaded18030 = load_document(&gb18030_path, &LoadOptions::default()).unwrap();
        assert_eq!(loaded18030.meta.encoding, TextEncoding::Gb18030);
        assert!(!loaded18030.had_decoding_errors());
        assert!(!loaded18030.should_open_read_only());
        assert_eq!(loaded18030.as_text(), Some(gb18030_text));

        // Round-trip save in GB18030 preserves 4-byte sequences.
        let edited18030 = format!("{gb18030_text}追加图标 ✨\n");
        save_document(
            &gb18030_path,
            &edited18030,
            &SaveOptions::from_meta(&loaded18030.meta),
        )
        .unwrap();
        let reloaded = load_document(&gb18030_path, &LoadOptions::default()).unwrap();
        assert_eq!(reloaded.meta.encoding, TextEncoding::Gb18030);
        assert_eq!(reloaded.as_text(), Some(edited18030.as_str()));
    }

    #[test]
    fn big5_shift_jis_euc_kr_and_windows_1252_detection_and_round_trip() {
        let dir = tempdir().unwrap();

        let cases: &[(&str, &str, &'static Encoding, TextEncoding)] = &[
            (
                "big5.txt",
                "繁體中文編碼測試：資料庫設定與錯誤處理流程說明。\n歡迎使用極簡編輯器！\n",
                encoding_rs::BIG5,
                TextEncoding::Big5,
            ),
            (
                "sjis.txt",
                "日本語のテキストファイルです。文字コード判定のテストを行います。\n設定ファイル読み込み完了。\n",
                encoding_rs::SHIFT_JIS,
                TextEncoding::ShiftJis,
            ),
            (
                "euckr.txt",
                "한국어 인코딩 테스트입니다. 한글 텍스트 처리가 정상적으로 동작합니다.\n",
                encoding_rs::EUC_KR,
                TextEncoding::EucKr,
            ),
            (
                "latin.txt",
                "Café résumé naïve — Überprüfung der Straße und Größe.\n",
                encoding_rs::WINDOWS_1252,
                TextEncoding::Windows1252,
            ),
            (
                "latin_short.txt",
                "Überprüfung\n",
                encoding_rs::WINDOWS_1252,
                TextEncoding::Windows1252,
            ),
            (
                "gbk_short.txt",
                "中文\n",
                encoding_rs::GBK,
                TextEncoding::Gbk,
            ),
            (
                "eucjp.txt",
                "日本語の文字コード判定テストです。設定ファイルを読み込みます。\n",
                encoding_rs::EUC_JP,
                TextEncoding::EucJp,
            ),
        ];

        for &(filename, text, enc, expected_variant) in cases {
            let (raw, _, had_err) = enc.encode(text);
            assert!(!had_err, "test fixture failed to encode for {filename}");
            let path = dir.path().join(filename);
            fs::write(&path, &*raw).unwrap();

            let loaded = load_document(&path, &LoadOptions::default()).unwrap();
            assert_eq!(
                loaded.meta.encoding, expected_variant,
                "wrong detected encoding for {filename}"
            );
            assert!(loaded.meta.is_non_utf8);
            assert!(!loaded.had_decoding_errors());
            assert_eq!(loaded.as_text(), Some(text));

            // Save back and verify exact byte match.
            save_document(&path, text, &SaveOptions::from_meta(&loaded.meta)).unwrap();
            assert_eq!(fs::read(&path).unwrap(), &*raw);
        }
    }

    #[test]
    fn utf16_le_and_be_with_bom_round_trip() {
        let dir = tempdir().unwrap();
        let text = "Hello UTF-16\r\n中文与表情 🚀\r\n";

        // UTF-16LE with BOM
        let mut le_bytes = Vec::from(UTF16_LE_BOM);
        for unit in text.encode_utf16() {
            le_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let le_path = dir.path().join("utf16le.txt");
        fs::write(&le_path, &le_bytes).unwrap();

        let loaded_le = load_document(&le_path, &LoadOptions::default()).unwrap();
        assert!(!loaded_le.meta.is_binary);
        assert!(loaded_le.meta.has_bom);
        assert!(loaded_le.meta.is_non_utf8);
        assert_eq!(loaded_le.meta.encoding, TextEncoding::Utf16Le);
        assert_eq!(loaded_le.meta.line_ending, LineEnding::Crlf);
        assert!(!loaded_le.had_decoding_errors());
        assert!(!loaded_le.should_open_read_only());
        assert_eq!(loaded_le.as_text(), Some("Hello UTF-16\n中文与表情 🚀\n"));

        save_document(
            &le_path,
            loaded_le.as_text().unwrap(),
            &SaveOptions::from_meta(&loaded_le.meta),
        )
        .unwrap();
        assert_eq!(fs::read(&le_path).unwrap(), le_bytes);

        // UTF-16BE with BOM
        let mut be_bytes = Vec::from(UTF16_BE_BOM);
        for unit in text.encode_utf16() {
            be_bytes.extend_from_slice(&unit.to_be_bytes());
        }
        let be_path = dir.path().join("utf16be.txt");
        fs::write(&be_path, &be_bytes).unwrap();

        let loaded_be = load_document(&be_path, &LoadOptions::default()).unwrap();
        assert!(!loaded_be.meta.is_binary);
        assert!(loaded_be.meta.has_bom);
        assert_eq!(loaded_be.meta.encoding, TextEncoding::Utf16Be);
        assert_eq!(loaded_be.meta.line_ending, LineEnding::Crlf);
        assert!(!loaded_be.had_decoding_errors());
        assert_eq!(loaded_be.as_text(), Some("Hello UTF-16\n中文与表情 🚀\n"));

        save_document(
            &be_path,
            loaded_be.as_text().unwrap(),
            &SaveOptions::from_meta(&loaded_be.meta),
        )
        .unwrap();
        assert_eq!(fs::read(&be_path).unwrap(), be_bytes);
    }

    #[test]
    fn invalid_bytes_flag_decoding_errors_and_open_read_only() {
        let dir = tempdir().unwrap();

        // 1. Corrupt GBK: valid GBK Chinese + truncated trailing lead byte `0x81`.
        let (gbk_prefix, _, _) = encoding_rs::GBK.encode("中文测试");
        let mut corrupt_gbk = gbk_prefix.into_owned();
        corrupt_gbk.push(0x81);
        let gbk_bad = dir.path().join("corrupt_gbk.txt");
        fs::write(&gbk_bad, &corrupt_gbk).unwrap();

        let loaded = load_document(&gbk_bad, &LoadOptions::default()).unwrap();
        assert!(loaded.had_decoding_errors());
        assert!(loaded.meta.had_decoding_errors());
        assert!(loaded.should_open_read_only());
        assert_eq!(loaded.meta.encoding.base_encoding(), TextEncoding::Gbk);
        assert!(loaded.as_text().unwrap().contains('\u{FFFD}'));

        // Refuses to save directly with a lossy encoding marker.
        let save_err = save_document(
            &gbk_bad,
            loaded.as_text().unwrap(),
            &SaveOptions::from_meta(&loaded.meta),
        )
        .unwrap_err();
        assert!(matches!(save_err, DocumentError::LossyEncoding { .. }));

        // 2. Corrupt UTF-16LE with BOM: unpaired high surrogate `0xD800` + ASCII 'a'.
        let bad_u16 = dir.path().join("corrupt_u16.txt");
        fs::write(&bad_u16, [0xFF, 0xFE, 0x00, 0xD8, b'a', 0x00]).unwrap();
        let loaded_u16 = load_document(&bad_u16, &LoadOptions::default()).unwrap();
        assert!(loaded_u16.had_decoding_errors());
        assert!(loaded_u16.should_open_read_only());
        assert_eq!(
            loaded_u16.meta.encoding.base_encoding(),
            TextEncoding::Utf16Le
        );
        assert_eq!(loaded_u16.as_text(), Some("\u{FFFD}a"));
    }

    #[test]
    fn unrepresentable_character_refuses_save_without_modifying_disk() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("gbk_strict.txt");
        let (original_bytes, _, _) = encoding_rs::GBK.encode("第一行\n第二行\n");
        fs::write(&path, &*original_bytes).unwrap();

        let loaded = load_document(&path, &LoadOptions::default()).unwrap();
        assert_eq!(loaded.meta.encoding, TextEncoding::Gbk);

        // Attempt to save text containing an emoji unrepresentable in GBK.
        let err = save_document(
            &path,
            "第一行\n第二行 🚀\n",
            &SaveOptions::from_meta(&loaded.meta),
        )
        .unwrap_err();

        match err {
            DocumentError::UnrepresentableCharacter {
                encoding,
                character,
                code_point,
                line,
                column,
                ..
            } => {
                assert_eq!(encoding, TextEncoding::Gbk);
                assert_eq!(character, '🚀');
                assert_eq!(code_point, '🚀' as u32);
                assert_eq!(line, 2);
                assert_eq!(column, 5);
            }
            other => panic!("expected UnrepresentableCharacter, got {other:?}"),
        }

        // File on disk must be completely untouched.
        assert_eq!(fs::read(&path).unwrap(), &*original_bytes);
    }

    #[test]
    fn reopen_with_encoding_and_save_with_different_encoding() {
        let dir = tempdir().unwrap();

        // BOM-less UTF-16LE file is initially treated as binary, but can be reopened explicitly.
        let text = "Hello\n中文\n";
        let mut raw_u16 = Vec::new();
        for u in text.encode_utf16() {
            raw_u16.extend_from_slice(&u.to_le_bytes());
        }
        let path = dir.path().join("bomless_u16.txt");
        fs::write(&path, &raw_u16).unwrap();

        let auto = load_document(&path, &LoadOptions::default()).unwrap();
        assert_eq!(auto.content, DocumentContent::Binary);

        let mut reopened =
            reopen_document(&path, TextEncoding::Utf16Le, &LoadOptions::default()).unwrap();
        assert_eq!(reopened.meta.encoding, TextEncoding::Utf16Le);
        assert!(!reopened.meta.has_bom);
        assert!(!reopened.had_decoding_errors());
        assert_eq!(reopened.as_text(), Some(text));

        // Convert and save as UTF-8 (no BOM by default when switching away from UTF-16).
        let new_opts = SaveOptions::from_meta(&reopened.meta).with_encoding(TextEncoding::Utf8);
        let snap = save_document_with_encoding(
            &path,
            reopened.as_text().unwrap(),
            &SaveOptions::from_meta(&reopened.meta),
            TextEncoding::Utf8,
        )
        .unwrap();
        reopened.meta.apply_save(&new_opts, &snap);

        assert_eq!(reopened.meta.encoding, TextEncoding::Utf8);
        assert!(!reopened.meta.has_bom);
        assert!(!reopened.meta.is_non_utf8);
        assert_eq!(fs::read(&path).unwrap(), text.as_bytes());

        // Re-save as UTF-16BE (defaults to emitting BOM so auto-detect works next time).
        save_document_with_encoding(
            &path,
            text,
            &SaveOptions::from_meta(&reopened.meta),
            TextEncoding::Utf16Be,
        )
        .unwrap();
        let reloaded = load_document(&path, &LoadOptions::default()).unwrap();
        assert_eq!(reloaded.meta.encoding, TextEncoding::Utf16Be);
        assert!(reloaded.meta.has_bom);
        assert_eq!(reloaded.as_text(), Some(text));

        // Reinterpret GBK file explicitly as UTF-8 -> Utf8Lossy; then reopen as GBK -> clean.
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode("你好世界\n");
        let gbk_file = dir.path().join("reopen_gbk.txt");
        fs::write(&gbk_file, &*gbk_bytes).unwrap();

        let as_utf8 =
            reopen_document(&gbk_file, TextEncoding::Utf8, &LoadOptions::default()).unwrap();
        assert_eq!(as_utf8.meta.encoding, TextEncoding::Utf8Lossy);
        assert!(as_utf8.had_decoding_errors());
        assert!(as_utf8.should_open_read_only());

        let as_gbk =
            reopen_document(&gbk_file, TextEncoding::Gbk, &LoadOptions::default()).unwrap();
        assert_eq!(as_gbk.meta.encoding, TextEncoding::Gbk);
        assert!(!as_gbk.had_decoding_errors());
        assert_eq!(as_gbk.as_text(), Some("你好世界\n"));
    }

    #[test]
    fn text_encoding_serde_and_label_round_trip() {
        for &enc in TextEncoding::common_encodings() {
            let json = serde_json::to_string(&enc).unwrap();
            let parsed: TextEncoding = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, enc);
            assert_eq!(TextEncoding::from_label(enc.canonical_label()), Some(enc));
        }

        // Backward-compatible serialized names for existing variants.
        assert_eq!(serde_json::to_string(&TextEncoding::Utf8).unwrap(), "\"Utf8\"");
        assert_eq!(
            serde_json::to_string(&TextEncoding::Utf8Lossy).unwrap(),
            "\"Utf8Lossy\""
        );
        assert_eq!(
            serde_json::from_str::<TextEncoding>("\"Utf8\"").unwrap(),
            TextEncoding::Utf8
        );
        assert_eq!(
            serde_json::from_str::<TextEncoding>("\"Utf8Lossy\"").unwrap(),
            TextEncoding::Utf8Lossy
        );

        // Lossy and Other variants round-trip through serde cleanly.
        let lossy_gbk = TextEncoding::Gbk.into_lossy();
        let json = serde_json::to_string(&lossy_gbk).unwrap();
        assert_eq!(serde_json::from_str::<TextEncoding>(&json).unwrap(), lossy_gbk);

        let cyrillic = TextEncoding::from_label("windows-1251").unwrap();
        assert_eq!(cyrillic, TextEncoding::Other("windows-1251"));
        let json_cyr = serde_json::to_string(&cyrillic).unwrap();
        assert_eq!(
            serde_json::from_str::<TextEncoding>(&json_cyr).unwrap(),
            cyrillic
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_save_preserves_permissions_and_leaves_no_temp_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let script = dir.path().join("run.sh");
        fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let loaded = load_document(&script, &LoadOptions::default()).unwrap();
        save_document(
            &script,
            "#!/bin/sh\necho updated\n",
            &SaveOptions::from_meta(&loaded.meta),
        )
        .unwrap();

        let mode = fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec!["run.sh"]);
    }

    #[test]
    fn external_modification_detection_modified_deleted_and_same_size() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("doc.rs");
        fs::write(&path, "fn a() {}\n").unwrap();

        let loaded = load_document(&path, &LoadOptions::default()).unwrap();
        assert_eq!(
            loaded.snapshot.check(&path).unwrap(),
            ExternalChange::Unchanged
        );

        // Same-size external overwrite (check_thorough catches even if mtime didn't advance).
        fs::write(&path, "fn b() {}\n").unwrap();
        assert_eq!(
            loaded.snapshot.check_thorough(&path).unwrap(),
            ExternalChange::Modified
        );

        // Different-size overwrite is caught immediately by fast `check`.
        fs::write(&path, "fn longer_name() {}\n").unwrap();
        assert_eq!(
            loaded.snapshot.check(&path).unwrap(),
            ExternalChange::Modified
        );

        // Deletion is reported as `Deleted`.
        fs::remove_file(&path).unwrap();
        assert_eq!(
            loaded.snapshot.check(&path).unwrap(),
            ExternalChange::Deleted
        );
    }
}
