use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    clipboard::Clipboard,
    h_flex,
    text::{
        FrontmatterPlugin, MarkdownExtensions, SelectionFormat, TaskToggleEvent, TextView,
        TextViewState, TextViewStyle,
    },
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Maximum Markdown source size (in bytes) eligible for rendered preview.
///
/// Matches `HEAVY_DOCUMENT_BYTES` in `editor_tabs.rs`: `TextViewState` measures all blocks up front
/// for stable scrollbar sizing, so capping preview size keeps memory and layout time bounded.
pub const MAX_MARKDOWN_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

/// Maximum local image file size (in bytes) loaded into a Markdown preview.
pub const MAX_LOCAL_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Events emitted by [`MarkdownPreviewView`] toward `EditorTabsPanel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownPreviewEvent {
    /// User clicked a relative or `file://` link pointing to a local file.
    OpenLocalFile(PathBuf),
    /// User clicked a GFM task list checkbox (`- [ ]` / `- [x]`) in the rendered preview.
    ToggleTask {
        /// Byte range of `[ ]` / `[x]` in the Markdown source.
        marker_range: Range<usize>,
        /// Desired new checked state.
        checked: bool,
    },
}

/// Classification of a clicked Markdown link destination.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LinkAction {
    ExternalUrl(String),
    LocalFile(PathBuf),
    Ignore,
}

/// Read-only rendered Markdown view backed by `gpui_kit::component::text::TextView`.
///
/// Created lazily only when a Markdown tab enters Split or Preview mode, and dropped as soon as
/// the user switches back to Source mode or closes the tab so resting memory overhead is zero.
pub struct MarkdownPreviewView {
    base_dir: PathBuf,
    state: Entity<TextViewState>,
    /// Built once and cloned on render so `MarkdownExtensions::revision()` stays constant across
    /// frames, avoiding redundant AST reparses.
    extensions: MarkdownExtensions,
    style: TextViewStyle,
    focus_handle: FocusHandle,
}

impl EventEmitter<MarkdownPreviewEvent> for MarkdownPreviewView {}

impl Focusable for MarkdownPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MarkdownPreviewView {
    pub fn new(file_path: &Path, markdown: &str, cx: &mut Context<Self>) -> Self {
        let base_dir = file_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let state = cx.new(|cx| TextViewState::markdown(markdown, cx));
        let extensions = MarkdownExtensions::default()
            .frontmatter()
            .plugin(FrontmatterPlugin::new());

        let mut table = StyleRefinement::default();
        table.overflow.x = Some(Overflow::Scroll);
        let style = TextViewStyle::default().table(table);

        Self {
            base_dir,
            state,
            extensions,
            style,
            focus_handle: cx.focus_handle(),
        }
    }

    pub fn set_markdown(&mut self, markdown: &str, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.set_text(markdown, cx);
        });
    }
}

impl Render for MarkdownPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let bg = theme.background;
        let fg = theme.foreground;
        let base_dir = self.base_dir.clone();
        let base_dir_for_img = self.base_dir.clone();
        let weak_links = cx.entity().downgrade();
        let weak_tasks = cx.entity().downgrade();

        let text_view = TextView::new(&self.state)
            .scrollable(true)
            .selectable(true)
            .selection_format(SelectionFormat::Plain)
            .stream_fade(false)
            .markdown_extensions(self.extensions.clone())
            .style(self.style.clone())
            .px_6()
            .py_5()
            .image_source(move |uri| resolve_image_source(&base_dir_for_img, uri))
            .code_block_actions(|block, _window, cx| {
                let muted = cx.theme().muted_foreground;
                let code = block.code();
                let lang = block.lang().filter(|l| !l.is_empty());
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .px_1()
                    .when_some(lang, |row, lang| {
                        row.child(div().text_xs().text_color(muted).child(lang))
                    })
                    .child(Clipboard::new("md-code-copy").xsmall().value(code))
            })
            .on_link_click(move |url, _event, _window, cx| match classify_link(&base_dir, url) {
                LinkAction::ExternalUrl(target) => cx.open_url(&target),
                LinkAction::LocalFile(path) => {
                    let _ = weak_links.update(cx, |_this, cx| {
                        cx.emit(MarkdownPreviewEvent::OpenLocalFile(path));
                    });
                }
                LinkAction::Ignore => {}
            })
            .on_task_toggle(move |event: &TaskToggleEvent, _window, cx| {
                let marker_range = event.marker_range();
                let checked = event.checked();
                let _ = weak_tasks.update(cx, |_this, cx| {
                    cx.emit(MarkdownPreviewEvent::ToggleTask {
                        marker_range,
                        checked,
                    });
                });
            });

        div()
            .id("markdown-preview-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg)
            .text_color(fg)
            .child(text_view)
    }
}

/// Resolves an image URI inside a Markdown document.
///
/// - Inline `data:image/...` URLs are decoded directly (bounded by [`MAX_LOCAL_IMAGE_BYTES`]).
/// - Local relative paths and `file://` URLs are resolved against `base_dir` and verified to be
///   regular files within [`MAX_LOCAL_IMAGE_BYTES`].
/// - Remote `http(s)://` URLs are left URI-backed (GPUI uses `NullHttpClient` by default, so
///   opening a document never triggers unexpected network requests or unbounded memory growth).
fn resolve_image_source(base_dir: &Path, uri: &SharedUri) -> ImageSource {
    let raw = uri.as_ref().trim();
    if raw.is_empty() {
        return ImageSource::from(SharedUri::from(""));
    }

    if raw.starts_with("data:") {
        if let Some(img) = decode_data_url_image(raw, MAX_LOCAL_IMAGE_BYTES as usize) {
            return ImageSource::Image(img);
        }
        return ImageSource::from(SharedUri::from(""));
    }

    if is_remote_scheme(raw) {
        return ImageSource::from(uri.clone());
    }

    if let Some(path) = resolve_local_image_path(base_dir, raw, MAX_LOCAL_IMAGE_BYTES) {
        return ImageSource::Resource(Resource::Path(Arc::from(path)));
    }

    ImageSource::from(SharedUri::from(""))
}

fn resolve_local_image_path(base_dir: &Path, raw: &str, max_bytes: u64) -> Option<PathBuf> {
    let candidate = resolve_local_path(base_dir, raw)?;
    let meta = fs::metadata(&candidate).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    Some(candidate)
}

fn classify_link(base_dir: &Path, raw: &str) -> LinkAction {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return LinkAction::Ignore;
    }
    if is_external_link_scheme(trimmed) {
        return LinkAction::ExternalUrl(trimmed.to_string());
    }
    match resolve_local_path(base_dir, trimmed) {
        Some(path) => LinkAction::LocalFile(path),
        None => LinkAction::Ignore,
    }
}

fn is_remote_scheme(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn is_external_link_scheme(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
}

/// Resolves a Markdown relative path or `file://` URL against `base_dir`, stripping any
/// `#fragment` or `?query` suffix and percent-decoding `%XX` escapes.
fn resolve_local_path(base_dir: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }

    let without_fragment = trimmed.split('#').next().unwrap_or("");
    let without_query = without_fragment.split('?').next().unwrap_or("");
    if without_query.is_empty() {
        return None;
    }

    if let Some(rest) = strip_file_scheme(without_query) {
        let decoded = percent_decode(rest);
        if decoded.is_empty() {
            return None;
        }
        return Some(PathBuf::from(decoded));
    }

    // Reject unknown URI schemes such as `javascript:` or `ftp:`.
    if has_uri_scheme(without_query) {
        return None;
    }

    let decoded = percent_decode(without_query);
    if decoded.is_empty() {
        return None;
    }
    let path = PathBuf::from(decoded);
    if path.is_absolute() {
        Some(path)
    } else {
        Some(base_dir.join(path))
    }
}

fn strip_file_scheme(raw: &str) -> Option<&str> {
    let prefix = raw.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let rest = &raw[7..];
    if rest.starts_with("localhost/") {
        Some(&rest[9..]) // keep leading `/`
    } else if rest.starts_with('/') {
        Some(rest)
    } else {
        None
    }
}

fn has_uri_scheme(s: &str) -> bool {
    let Some((scheme, _)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    // Single ASCII letter followed by `:` could be a Windows drive letter, not a URI scheme.
    if scheme.len() == 1 && first.is_ascii_alphabetic() {
        return false;
    }
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes a `data:image/<fmt>[;...][;base64],<payload>` URI into a GPUI [`Image`].
fn decode_data_url_image(url: &str, max_bytes: usize) -> Option<Arc<Image>> {
    let rest = url.strip_prefix("data:")?;
    let (header, payload) = rest.split_once(',')?;

    let mut parts = header.split(';');
    let mime = parts.next()?.trim();
    let format = ImageFormat::from_mime_type(mime)?;
    let is_base64 = parts.any(|p| p.trim().eq_ignore_ascii_case("base64"));

    let bytes = if is_base64 {
        decode_base64(payload, max_bytes)?
    } else {
        let decoded = percent_decode(payload).into_bytes();
        if decoded.len() > max_bytes {
            return None;
        }
        decoded
    };

    if bytes.is_empty() {
        return None;
    }
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

fn decode_base64(input: &str, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() / 4).saturating_mul(3).min(max_bytes));
    let mut buf = [0u8; 4];
    let mut len = 0usize;
    let mut pad = 0usize;

    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            buf[len] = 0;
            len += 1;
        } else {
            if pad > 0 {
                return None;
            }
            buf[len] = base64_val(b)?;
            len += 1;
        }
        if len == 4 {
            let emit = match pad {
                0 => 3,
                1 => 2,
                2 => 1,
                _ => return None,
            };
            if out.len() + emit > max_bytes {
                return None;
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if emit >= 2 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
            }
            if emit == 3 {
                out.push((buf[2] << 6) | buf[3]);
            }
            len = 0;
            if pad > 0 {
                break;
            }
        }
    }

    if len != 0 {
        return None;
    }
    Some(out)
}

fn base64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LinkAction, classify_link, decode_data_url_image, resolve_local_image_path,
        resolve_local_path,
    };
    use gpui_kit::ImageFormat;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "vinner-md-test-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn resolves_relative_and_file_urls_safely() {
        let base = Path::new("/repo/docs");

        assert_eq!(
            resolve_local_path(base, "./guide.md"),
            Some(PathBuf::from("/repo/docs/./guide.md"))
        );
        assert_eq!(
            resolve_local_path(base, "my%20diagram.png?v=1#top"),
            Some(PathBuf::from("/repo/docs/my diagram.png"))
        );
        assert_eq!(
            resolve_local_path(base, "file:///tmp/hello%20world.png"),
            Some(PathBuf::from("/tmp/hello world.png"))
        );
        assert_eq!(resolve_local_path(base, "#heading"), None);
        assert_eq!(resolve_local_path(base, "javascript:alert(1)"), None);
    }

    #[test]
    fn classifies_external_local_and_anchor_links() {
        let base = Path::new("/repo/docs");

        assert_eq!(
            classify_link(base, "https://example.com/a"),
            LinkAction::ExternalUrl("https://example.com/a".into())
        );
        assert_eq!(
            classify_link(base, "mailto:hi@example.com"),
            LinkAction::ExternalUrl("mailto:hi@example.com".into())
        );
        assert_eq!(classify_link(base, "#section-1"), LinkAction::Ignore);
        assert_eq!(
            classify_link(base, "../README.md#install"),
            LinkAction::LocalFile(PathBuf::from("/repo/docs/../README.md"))
        );
    }

    #[test]
    fn local_image_resolution_enforces_existence_and_size_limit() {
        let dir = TempDirGuard::new("img");
        let small = dir.path().join("small.png");
        let big = dir.path().join("big.png");
        fs::write(&small, [0u8; 32]).unwrap();
        fs::write(&big, [0u8; 128]).unwrap();

        assert_eq!(
            resolve_local_image_path(dir.path(), "small.png", 64),
            Some(small)
        );
        assert_eq!(resolve_local_image_path(dir.path(), "big.png", 64), None);
        assert_eq!(resolve_local_image_path(dir.path(), "missing.png", 64), None);
    }

    #[test]
    fn decodes_inline_data_url_images_with_size_cap() {
        let png = decode_data_url_image("data:image/png;base64,iVBORw0KGgo=", 64)
            .expect("valid base64 png");
        assert_eq!(png.format(), ImageFormat::Png);
        assert_eq!(png.bytes(), b"\x89PNG\r\n\x1a\n");

        // Enforces byte cap.
        assert!(decode_data_url_image("data:image/png;base64,iVBORw0KGgo=", 4).is_none());

        // Decodes non-base64 SVG data URLs.
        let svg = decode_data_url_image(
            "data:image/svg+xml;utf8,%3Csvg%20xmlns%3D%22http://www.w3.org/2000/svg%22/%3E",
            1024,
        )
        .expect("valid svg data url");
        assert_eq!(svg.format(), ImageFormat::Svg);
        assert_eq!(svg.bytes(), br#"<svg xmlns="http://www.w3.org/2000/svg"/>"#);
    }
}
