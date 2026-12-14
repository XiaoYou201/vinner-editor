//! Multi-color PyCharm-style file-type icons rendered from pure-vector SVGs.
//!
//! Each icon SVG uses `width="32" height="32" viewBox="0 0 16 16"` with pure vector geometry (no
//! `<text>` elements) so GPUI rasterizes it once at 2× Retina sharpness (~4 KiB per distinct icon
//! kind) via `OnceLock<Arc<Image>>` and reuses the cached texture across the file tree, tab strip,
//! single-file title bar, Quick Open, and Search panel.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use gpui_kit::component::{Icon, IconName};
use gpui_kit::*;

/// Distinct visual icon categories for recognizable source, config, and asset files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileIconKind {
    Python,
    Java,
    Rust,
    Go,
    JavaScript,
    TypeScript,
    React,
    Kotlin,
    Scala,
    C,
    Cpp,
    Sql,
    Html,
    Css,
    Xml,
    Svg,
    Json,
    Yaml,
    Toml,
    Markdown,
    Shell,
    Ruby,
    Php,
    Lua,
    Makefile,
    Diff,
    Docker,
    Git,
    Csv,
    Image,
    Config,
}

/// Maps a file path (filename first, then extension) to its recognizable [`FileIconKind`].
pub fn classify_file_icon(path: &Path) -> Option<FileIconKind> {
    let file_name = path.file_name()?.to_str()?;
    if let Some(kind) = match_special_filename(file_name) {
        return Some(kind);
    }

    let ext = path.extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "py" | "pyi" | "pyw" | "py3" => Some(FileIconKind::Python),
        "java" => Some(FileIconKind::Java),
        "rs" => Some(FileIconKind::Rust),
        "go" => Some(FileIconKind::Go),
        "js" | "mjs" | "cjs" => Some(FileIconKind::JavaScript),
        "ts" | "mts" | "cts" => Some(FileIconKind::TypeScript),
        "jsx" | "tsx" => Some(FileIconKind::React),
        "kt" | "kts" | "ktm" => Some(FileIconKind::Kotlin),
        "scala" | "sc" | "sbt" => Some(FileIconKind::Scala),
        "c" | "h" => Some(FileIconKind::C),
        "cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "tpp" | "inl"
        | "cu" | "cuh" => Some(FileIconKind::Cpp),
        "sql" | "ddl" | "dml" => Some(FileIconKind::Sql),
        "html" | "htm" | "xhtml" => Some(FileIconKind::Html),
        "css" | "scss" | "sass" | "less" => Some(FileIconKind::Css),
        "svg" => Some(FileIconKind::Svg),
        "xml" | "xsd" | "xsl" | "xslt" | "plist" | "xaml" | "csproj" | "fsproj" | "vbproj"
        | "props" | "targets" | "resx" | "wsdl" | "xlf" | "xliff" | "rss" | "atom" | "kml"
        | "gpx" | "xib" | "storyboard" | "iml" | "pom" => Some(FileIconKind::Xml),
        "json" | "jsonc" | "json5" | "jsonl" | "ndjson" | "geojson" | "ipynb"
        | "webmanifest" => Some(FileIconKind::Json),
        "yaml" | "yml" => Some(FileIconKind::Yaml),
        "toml" => Some(FileIconKind::Toml),
        "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx" => Some(FileIconKind::Markdown),
        "sh" | "bash" | "zsh" | "ksh" | "bats" | "ebuild" | "eclass" | "command" => {
            Some(FileIconKind::Shell)
        }
        "rb" | "rake" | "gemspec" => Some(FileIconKind::Ruby),
        "php" | "phtml" => Some(FileIconKind::Php),
        "lua" => Some(FileIconKind::Lua),
        "mk" | "mak" => Some(FileIconKind::Makefile),
        "diff" | "patch" => Some(FileIconKind::Diff),
        "csv" | "tsv" => Some(FileIconKind::Csv),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "icns" | "tiff" | "avif" => {
            Some(FileIconKind::Image)
        }
        "ini" | "cfg" | "conf" | "env" | "properties" => Some(FileIconKind::Config),
        _ => None,
    }
}

fn match_special_filename(name: &str) -> Option<FileIconKind> {
    if name.starts_with(".env") {
        return Some(FileIconKind::Config);
    }
    if name.starts_with("Dockerfile") || name.starts_with("Containerfile") {
        return Some(FileIconKind::Docker);
    }
    match name {
        "SConstruct" | "SConscript" | "Pipfile" => Some(FileIconKind::Python),
        "Cargo.lock" | "poetry.lock" | "uv.lock" | "pdm.lock" | "Gopkg.lock" => {
            Some(FileIconKind::Toml)
        }
        ".bashrc" | ".bash_profile" | ".bash_logout" | ".bash_aliases" | ".profile" | ".zshrc"
        | ".zprofile" | ".zshenv" | ".zlogin" | ".zlogout" | "bashrc" | "zshrc" | "PKGBUILD"
        | "APKBUILD" => Some(FileIconKind::Shell),
        ".babelrc" | ".eslintrc" | ".prettierrc" | ".swcrc" | ".jshintrc" | "flake.lock"
        | "composer.lock" => Some(FileIconKind::Json),
        ".clang-format" | ".clang-tidy" | ".gemrc" => Some(FileIconKind::Yaml),
        "Gemfile" | "Rakefile" | "Podfile" | "Fastfile" | "Appfile" | "Brewfile"
        | "Vagrantfile" => Some(FileIconKind::Ruby),
        "Makefile" | "makefile" | "GNUmakefile" => Some(FileIconKind::Makefile),
        ".dockerignore" | "docker-compose.yml" | "docker-compose.yaml" | "compose.yml"
        | "compose.yaml" => Some(FileIconKind::Docker),
        ".gitignore" | ".gitattributes" | ".gitmodules" | ".gitkeep" => Some(FileIconKind::Git),
        _ => None,
    }
}

/// Renders a crisp file-type icon for `path` at `size` (falling back to monochrome `IconName::File`
/// tinted with `fallback_color` for unrecognized or plain-text files).
pub fn render_file_icon(path: &Path, size: Pixels, fallback_color: Hsla) -> AnyElement {
    match classify_file_icon(path) {
        Some(kind) => img(cached_image(kind))
            .size(size)
            .flex_shrink_0()
            .into_any_element(),
        None => Icon::new(IconName::File)
            .size(size)
            .text_color(fallback_color)
            .into_any_element(),
    }
}

fn cached_image(kind: FileIconKind) -> Arc<Image> {
    macro_rules! icon_slot {
        ($svg:expr) => {{
            static SLOT: OnceLock<Arc<Image>> = OnceLock::new();
            SLOT.get_or_init(|| Arc::new(Image::from_bytes(ImageFormat::Svg, $svg.to_vec())))
                .clone()
        }};
    }

    match kind {
        FileIconKind::Python => icon_slot!(SVG_PYTHON),
        FileIconKind::Java => icon_slot!(SVG_JAVA),
        FileIconKind::Rust => icon_slot!(SVG_RUST),
        FileIconKind::Go => icon_slot!(SVG_GO),
        FileIconKind::JavaScript => icon_slot!(SVG_JAVASCRIPT),
        FileIconKind::TypeScript => icon_slot!(SVG_TYPESCRIPT),
        FileIconKind::React => icon_slot!(SVG_REACT),
        FileIconKind::Kotlin => icon_slot!(SVG_KOTLIN),
        FileIconKind::Scala => icon_slot!(SVG_SCALA),
        FileIconKind::C => icon_slot!(SVG_C),
        FileIconKind::Cpp => icon_slot!(SVG_CPP),
        FileIconKind::Sql => icon_slot!(SVG_SQL),
        FileIconKind::Html => icon_slot!(SVG_HTML),
        FileIconKind::Css => icon_slot!(SVG_CSS),
        FileIconKind::Xml => icon_slot!(SVG_XML),
        FileIconKind::Svg => icon_slot!(SVG_SVG),
        FileIconKind::Json => icon_slot!(SVG_JSON),
        FileIconKind::Yaml => icon_slot!(SVG_YAML),
        FileIconKind::Toml => icon_slot!(SVG_TOML),
        FileIconKind::Markdown => icon_slot!(SVG_MARKDOWN),
        FileIconKind::Shell => icon_slot!(SVG_SHELL),
        FileIconKind::Ruby => icon_slot!(SVG_RUBY),
        FileIconKind::Php => icon_slot!(SVG_PHP),
        FileIconKind::Lua => icon_slot!(SVG_LUA),
        FileIconKind::Makefile => icon_slot!(SVG_MAKEFILE),
        FileIconKind::Diff => icon_slot!(SVG_DIFF),
        FileIconKind::Docker => icon_slot!(SVG_DOCKER),
        FileIconKind::Git => icon_slot!(SVG_GIT),
        FileIconKind::Csv => icon_slot!(SVG_CSV),
        FileIconKind::Image => icon_slot!(SVG_IMAGE),
        FileIconKind::Config => icon_slot!(SVG_CONFIG),
    }
}

// -----------------------------------------------------------------------------
// Pure-vector 16×16 multi-color SVGs (rasterized at 32×32 for 2× Retina clarity)
// -----------------------------------------------------------------------------

/// Python: iconic interlocked blue & golden-yellow snakes.
const SVG_PYTHON: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <path fill="#3776AB" d="M7.95 1.5c-2.6 0-2.45 1.12-2.45 1.12v1.33h2.5v.42H4.25S2 4.12 2 7.52c0 3.38 1.96 3.26 1.96 3.26h1.17V9.2s-.06-1.96 1.93-1.96h3.28s1.86.03 1.86-1.8V2.98S12.48 1.5 7.95 1.5z"/>
  <circle cx="6.3" cy="2.95" r="0.65" fill="#FFFFFF"/>
  <path fill="#FFD43B" d="M8.05 14.5c2.6 0 2.45-1.12 2.45-1.12v-1.33H8v-.42h3.75s2.25.25 2.25-3.15c0-3.38-1.96-3.26-1.96-3.26h-1.17V6.8s.06 1.96-1.93 1.96H5.66s-1.86-.03-1.86 1.8v2.46s-.28 1.48 4.25 1.48z"/>
  <circle cx="9.7" cy="13.05" r="0.65" fill="#1E293B"/>
</svg>"##;

/// Java: steaming coffee cup & saucer.
const SVG_JAVA: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <path fill="none" stroke="#F89820" stroke-width="1.25" stroke-linecap="round" d="M6.4 5.4c-.9-.9.9-1.7 0-2.9M9.2 5.4c-.9-.9.9-1.7 0-2.9"/>
  <path fill="#E76F00" d="M3.2 6.8h7.6v3.3c0 1.6-1.3 2.7-3.8 2.7s-3.8-1.1-3.8-2.7V6.8z"/>
  <path fill="none" stroke="#E76F00" stroke-width="1.3" stroke-linecap="round" d="M10.8 7.7h1.1c1 0 1.5.6 1.5 1.4s-.6 1.5-1.5 1.5h-1.1"/>
  <ellipse cx="7.4" cy="14" rx="4.9" ry="1.05" fill="#5382A1"/>
</svg>"##;

/// Rust: rust-orange gear wheel with inner hub.
const SVG_RUST: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <g fill="#E57343">
    <rect x="7" y="1" width="2" height="2.4" rx="0.5"/>
    <rect x="7" y="12.6" width="2" height="2.4" rx="0.5"/>
    <rect x="1" y="7" width="2.4" height="2" rx="0.5"/>
    <rect x="12.6" y="7" width="2.4" height="2" rx="0.5"/>
    <rect x="7" y="1" width="2" height="2.4" rx="0.5" transform="rotate(45 8 8)"/>
    <rect x="7" y="12.6" width="2" height="2.4" rx="0.5" transform="rotate(45 8 8)"/>
    <rect x="1" y="7" width="2.4" height="2" rx="0.5" transform="rotate(45 8 8)"/>
    <rect x="12.6" y="7" width="2.4" height="2" rx="0.5" transform="rotate(45 8 8)"/>
  </g>
  <circle cx="8" cy="8" r="5.1" fill="#E57343"/>
  <circle cx="8" cy="8" r="3.4" fill="#1E1E2E"/>
  <path fill="none" stroke="#F6B28B" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" d="M6.4 10.1V5.9h1.8c.9 0 1.4.45 1.4 1.15s-.5 1.15-1.4 1.15H6.4M8.3 8.2l1.4 1.9"/>
</svg>"##;

/// Go: cyan badge with speed lines & geometric GO.
const SVG_GO: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.2" y="3.2" width="13.6" height="9.6" rx="2.4" fill="#00ADD8"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" d="M7.2 6.4A2.1 2.1 0 1 0 7.4 9.5V8.1H6"/>
  <ellipse cx="11.2" cy="8" rx="1.75" ry="2.15" fill="none" stroke="#FFFFFF" stroke-width="1.35"/>
  <line x1="2.3" y1="6.6" x2="3.5" y2="6.6" stroke="#CCF4FE" stroke-width="1.1" stroke-linecap="round"/>
  <line x1="1.9" y1="8.4" x2="3.3" y2="8.4" stroke="#CCF4FE" stroke-width="1.1" stroke-linecap="round"/>
</svg>"##;

/// JavaScript: yellow rounded square with bold dark JS.
const SVG_JAVASCRIPT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.6" y="1.6" width="12.8" height="12.8" rx="2.2" fill="#F0DB4F"/>
  <path fill="none" stroke="#1E1E2E" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" d="M6.8 6.1v4.6c0 1-.6 1.5-1.5 1.5-.6 0-1.1-.25-1.4-.7"/>
  <path fill="none" stroke="#1E1E2E" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" d="M12 7c-.35-.6-1-.85-1.65-.85-.85 0-1.45.45-1.45 1.15 0 .75.6 1.05 1.5 1.35.95.3 1.75.7 1.75 1.7 0 1-.8 1.65-1.95 1.65-.85 0-1.55-.35-1.95-1"/>
</svg>"##;

/// TypeScript: TS blue rounded square with bold white TS.
const SVG_TYPESCRIPT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.6" y="1.6" width="12.8" height="12.8" rx="2.2" fill="#3178C6"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.5" stroke-linecap="round" d="M3.6 6.2h4.2M5.7 6.2v5.8"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" d="M12.2 7c-.35-.6-1-.85-1.65-.85-.85 0-1.45.45-1.45 1.15 0 .75.6 1.05 1.5 1.35.95.3 1.75.7 1.75 1.7 0 1-.8 1.65-1.95 1.65-.85 0-1.55-.35-1.95-1"/>
</svg>"##;

/// React (TSX / JSX): cyan 3-orbit atom.
const SVG_REACT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <g fill="none" stroke="#61DAFB" stroke-width="1.1">
    <ellipse cx="8" cy="8" rx="6.4" ry="2.45"/>
    <ellipse cx="8" cy="8" rx="6.4" ry="2.45" transform="rotate(60 8 8)"/>
    <ellipse cx="8" cy="8" rx="6.4" ry="2.45" transform="rotate(120 8 8)"/>
  </g>
  <circle cx="8" cy="8" r="1.35" fill="#61DAFB"/>
</svg>"##;

/// Kotlin: unmistakable purple/magenta/orange diagonal flag.
const SVG_KOTLIN: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="2,2 8.2,2 2,8.4" fill="#7F52FF"/>
  <polygon points="2,8.4 8.2,2 14,2 2,14" fill="#C711E1"/>
  <polygon points="2,14 8.1,7.9 14,14" fill="#F88909"/>
</svg>"##;

/// Scala: crimson 3-ribbon spiral.
const SVG_SCALA: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="3.5,3.7 12.5,2.2 12.5,4.7 3.5,6.2" fill="#EF4444"/>
  <polygon points="3.5,7.4 12.5,5.9 12.5,8.4 3.5,9.9" fill="#DC2626"/>
  <polygon points="3.5,11.1 12.5,9.6 12.5,12.1 3.5,13.6" fill="#EF4444"/>
</svg>"##;

/// C: blue hexagon with bold white C.
const SVG_C: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="8,1.3 13.8,4.65 13.8,11.35 8,14.7 2.2,11.35 2.2,4.65" fill="#5C8DBC"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.85" stroke-linecap="round" d="M10.4 5.9A3.1 3.1 0 1 0 10.4 10.1"/>
</svg>"##;

/// C++: deep blue hexagon with C++.
const SVG_CPP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="8,1.3 13.8,4.65 13.8,11.35 8,14.7 2.2,11.35 2.2,4.65" fill="#4D76B8"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.65" stroke-linecap="round" d="M7.9 5.9A2.6 2.6 0 1 0 7.9 10.1"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.1" stroke-linecap="round" d="M9.6 7.1v1.8M8.7 8h1.8M12 7.1v1.8M11.1 8h1.8"/>
</svg>"##;

/// SQL: teal-cyan database cylinder.
const SVG_SQL: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <ellipse cx="8" cy="3.8" rx="5.2" ry="2" fill="#38BDF8"/>
  <path fill="none" stroke="#0EA5E9" stroke-width="1.4" d="M2.8 3.8v8.4c0 1.1 2.33 2 5.2 2s5.2-.9 5.2-2V3.8"/>
  <path fill="none" stroke="#38BDF8" stroke-width="1.35" d="M2.8 7.9c0 1.1 2.33 2 5.2 2s5.2-.9 5.2-2"/>
  <path fill="none" stroke="#7DD3FC" stroke-width="1.1" d="M2.8 3.8c0 1.1 2.33 2 5.2 2s5.2-.9 5.2-2"/>
</svg>"##;

/// HTML: orange shield with white < >.
const SVG_HTML: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="2.3,1.8 13.7,1.8 12.6,12.5 8,14.3 3.4,12.5" fill="#E44D26"/>
  <polyline points="6.6,5.6 4.4,7.8 6.6,10" fill="none" stroke="#FFFFFF" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
  <polyline points="9.4,5.6 11.6,7.8 9.4,10" fill="none" stroke="#FFFFFF" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##;

/// CSS: blue shield with white #.
const SVG_CSS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="2.3,1.8 13.7,1.8 12.6,12.5 8,14.3 3.4,12.5" fill="#2965F1"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.3" stroke-linecap="round" d="M6.8 5l-.8 5.8M10 5l-.8 5.8M4.8 6.7h6.4M4.5 9.1h6.4"/>
</svg>"##;

/// XML: amber-orange </> brackets.
const SVG_XML: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polyline points="5.2,4.4 1.8,8 5.2,11.6" fill="none" stroke="#F59E0B" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"/>
  <polyline points="10.8,4.4 14.2,8 10.8,11.6" fill="none" stroke="#F59E0B" stroke-width="1.65" stroke-linecap="round" stroke-linejoin="round"/>
  <line x1="9.3" y1="3.4" x2="6.7" y2="12.6" stroke="#FBBF24" stroke-width="1.5" stroke-linecap="round"/>
</svg>"##;

/// SVG: colorful vector bezier nodes.
const SVG_SVG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <path fill="none" stroke="#FB923C" stroke-width="1.45" d="M3 12C3 6.2 6.2 3.5 13 3.5"/>
  <line x1="3" y1="3.5" x2="13" y2="3.5" stroke="#A78BFA" stroke-width="1.1"/>
  <circle cx="3" cy="3.5" r="1.4" fill="#A78BFA"/>
  <rect x="11.4" y="1.9" width="3.2" height="3.2" rx="0.6" fill="#FBBF24"/>
  <rect x="1.4" y="10.4" width="3.2" height="3.2" rx="0.6" fill="#FBBF24"/>
  <circle cx="11.2" cy="11.2" r="2.2" fill="#38BDF8"/>
</svg>"##;

/// JSON: golden curly braces { }.
const SVG_JSON: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <path fill="none" stroke="#FBBF24" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" d="M5.6 2.8c-1.1 0-1.6.5-1.6 1.6v1.9c0 .9-.5 1.4-1.3 1.7.8.3 1.3.8 1.3 1.7v1.9c0 1.1.5 1.6 1.6 1.6"/>
  <path fill="none" stroke="#FBBF24" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" d="M10.4 2.8c1.1 0 1.6.5 1.6 1.6v1.9c0 .9.5 1.4 1.3 1.7-.8.3-1.3.8-1.3 1.7v1.9c0 1.1-.5 1.6-1.6 1.6"/>
  <circle cx="8" cy="6.6" r="1" fill="#F59E0B"/>
  <circle cx="8" cy="9.6" r="1" fill="#F59E0B"/>
</svg>"##;

/// YAML: coral structured key-value bars & Y marker.
const SVG_YAML: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <path fill="none" stroke="#FB7185" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" d="M2.5 3.4l2.3 3.4 2.3-3.4M4.8 6.8v5.6"/>
  <line x1="9" y1="4.4" x2="13.8" y2="4.4" stroke="#F43F5E" stroke-width="1.6" stroke-linecap="round"/>
  <line x1="9" y1="8.1" x2="12.6" y2="8.1" stroke="#FDA4AF" stroke-width="1.6" stroke-linecap="round"/>
  <line x1="9" y1="11.8" x2="13.8" y2="11.8" stroke="#FB7185" stroke-width="1.6" stroke-linecap="round"/>
</svg>"##;

/// TOML: violet [T] brackets.
const SVG_TOML: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polyline points="4.8,2.8 2.4,2.8 2.4,13.2 4.8,13.2" fill="none" stroke="#A78BFA" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
  <polyline points="11.2,2.8 13.6,2.8 13.6,13.2 11.2,13.2" fill="none" stroke="#A78BFA" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"/>
  <path fill="none" stroke="#E2E8F0" stroke-width="1.6" stroke-linecap="round" d="M5.7 5.3h4.6M8 5.3v5.7"/>
</svg>"##;

/// Markdown: classic sky-blue rounded frame with M + ↓.
const SVG_MARKDOWN: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.3" y="3.2" width="13.4" height="9.6" rx="1.8" fill="none" stroke="#60A5FA" stroke-width="1.35"/>
  <polyline points="3.5,10.3 3.5,5.9 5.6,8.2 7.7,5.9 7.7,10.3" fill="none" stroke="#93C5FD" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>
  <line x1="11.2" y1="5.7" x2="11.2" y2="10.2" stroke="#60A5FA" stroke-width="1.35" stroke-linecap="round"/>
  <polyline points="9.6,8.7 11.2,10.4 12.8,8.7" fill="none" stroke="#60A5FA" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"##;

/// Shell / Bash: emerald terminal prompt >_.
const SVG_SHELL: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.5" y="2.6" width="13" height="10.8" rx="2" fill="#14532D" stroke="#4ADE80" stroke-width="1.25"/>
  <polyline points="4.4,6 6.8,8 4.4,10" fill="none" stroke="#4ADE80" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round"/>
  <line x1="8.4" y1="10" x2="11.8" y2="10" stroke="#86EFAC" stroke-width="1.45" stroke-linecap="round"/>
</svg>"##;

/// Ruby: faceted crimson gem.
const SVG_RUBY: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <polygon points="4.4,2.4 11.6,2.4 14.4,6.2 8,13.8 1.6,6.2" fill="#E11D48"/>
  <polygon points="4.4,2.4 11.6,2.4 10.2,6.2 5.8,6.2" fill="#FB7185"/>
  <polygon points="5.8,6.2 10.2,6.2 8,13.8" fill="#BE123C"/>
</svg>"##;

/// PHP: indigo pill with crisp white P-bars.
const SVG_PHP: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <ellipse cx="8" cy="8" rx="6.8" ry="4.5" fill="#777BB4"/>
  <path fill="none" stroke="#FFFFFF" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round" d="M4.2 10V6.1h1.5c.8 0 1.2.4 1.2 1s-.4 1-1.2 1H4.2M8.4 6.1V10M8.4 8h2M10.4 6.1V10M11.8 10V6.1"/>
</svg>"##;

/// Lua: deep blue planet with white crescent & moon dot.
const SVG_LUA: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <circle cx="7.4" cy="8.6" r="5.3" fill="#3B82F6"/>
  <circle cx="9.2" cy="6.8" r="1.45" fill="#FFFFFF"/>
  <circle cx="13.1" cy="3.1" r="1.55" fill="#60A5FA"/>
</svg>"##;

/// Makefile: warm amber gear wheel.
const SVG_MAKEFILE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <g fill="#FB923C">
    <rect x="7" y="1.2" width="2" height="2.4" rx="0.4"/>
    <rect x="7" y="12.4" width="2" height="2.4" rx="0.4"/>
    <rect x="1.2" y="7" width="2.4" height="2" rx="0.4"/>
    <rect x="12.4" y="7" width="2.4" height="2" rx="0.4"/>
    <rect x="7" y="1.2" width="2" height="2.4" rx="0.4" transform="rotate(45 8 8)"/>
    <rect x="7" y="12.4" width="2" height="2.4" rx="0.4" transform="rotate(45 8 8)"/>
    <rect x="1.2" y="7" width="2.4" height="2" rx="0.4" transform="rotate(45 8 8)"/>
    <rect x="12.4" y="7" width="2.4" height="2" rx="0.4" transform="rotate(45 8 8)"/>
  </g>
  <circle cx="8" cy="8" r="4.6" fill="#FB923C"/>
  <circle cx="8" cy="8" r="2.1" fill="#1E293B"/>
</svg>"##;

/// Diff / Patch: green + and red -.
const SVG_DIFF: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.6" y="1.6" width="12.8" height="12.8" rx="2.2" fill="#1E293B" stroke="#64748B" stroke-width="1.1"/>
  <path fill="none" stroke="#4ADE80" stroke-width="1.5" stroke-linecap="round" d="M5.6 3.9v3.6M3.8 5.7h3.6"/>
  <line x1="8.6" y1="10.7" x2="12.2" y2="10.7" stroke="#F87171" stroke-width="1.5" stroke-linecap="round"/>
</svg>"##;

/// Docker: docker-blue containers & whale body.
const SVG_DOCKER: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <g fill="#38BDF8">
    <rect x="4.5" y="4.2" width="2" height="1.8" rx="0.25"/>
    <rect x="7" y="4.2" width="2" height="1.8" rx="0.25"/>
    <rect x="9.5" y="4.2" width="2" height="1.8" rx="0.25"/>
    <rect x="7" y="2" width="2" height="1.8" rx="0.25"/>
    <rect x="2" y="6.4" width="2" height="1.8" rx="0.25"/>
    <rect x="4.5" y="6.4" width="2" height="1.8" rx="0.25"/>
    <rect x="7" y="6.4" width="2" height="1.8" rx="0.25"/>
    <rect x="9.5" y="6.4" width="2" height="1.8" rx="0.25"/>
  </g>
  <path fill="#2496ED" d="M1.4 9h11.3c.6-.8 1.5-1.1 2.2-.8-.2 1.1-.8 1.8-1.5 2.1-.6 2.1-2.5 3.3-5.7 3.3-3.6 0-6.3-1.6-6.3-4.6z"/>
  <circle cx="4.3" cy="10.6" r="0.65" fill="#FFFFFF"/>
</svg>"##;

/// Git: orange rotated diamond with commit branch.
const SVG_GIT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="3.2" y="3.2" width="9.6" height="9.6" rx="1.6" fill="#F05032" transform="rotate(45 8 8)"/>
  <line x1="6.4" y1="4.4" x2="9.9" y2="7.9" stroke="#FFFFFF" stroke-width="1.25" stroke-linecap="round"/>
  <line x1="7.4" y1="5.4" x2="7.4" y2="10.8" stroke="#FFFFFF" stroke-width="1.25" stroke-linecap="round"/>
  <circle cx="7.4" cy="5.7" r="1.05" fill="#FFFFFF"/>
  <circle cx="7.4" cy="10.8" r="1.05" fill="#FFFFFF"/>
  <circle cx="10.1" cy="8.1" r="1.05" fill="#FFFFFF"/>
</svg>"##;

/// CSV / TSV: emerald 3×3 spreadsheet grid.
const SVG_CSV: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.8" y="2.2" width="12.4" height="11.6" rx="1.8" fill="none" stroke="#34D399" stroke-width="1.35"/>
  <rect x="2.2" y="2.6" width="11.6" height="3.1" rx="0.8" fill="#10B981"/>
  <line x1="6.1" y1="5.7" x2="6.1" y2="13.4" stroke="#34D399" stroke-width="1.15"/>
  <line x1="10" y1="5.7" x2="10" y2="13.4" stroke="#34D399" stroke-width="1.15"/>
  <line x1="2.2" y1="9.6" x2="13.8" y2="9.6" stroke="#34D399" stroke-width="1.15"/>
</svg>"##;

/// Image files: violet frame with golden sun & mountains.
const SVG_IMAGE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <rect x="1.6" y="2.4" width="12.8" height="11.2" rx="1.8" fill="#2E1065" stroke="#C084FC" stroke-width="1.25"/>
  <circle cx="5.4" cy="5.8" r="1.25" fill="#FBBF24"/>
  <polygon points="2.6,12.5 6.8,8.2 9.4,10.7 11.2,9 13.4,12.5" fill="#A855F7"/>
</svg>"##;

/// Config / Env / Ini: horizontal sliders.
const SVG_CONFIG: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="32" viewBox="0 0 16 16">
  <line x1="2.2" y1="4.5" x2="13.8" y2="4.5" stroke="#94A3B8" stroke-width="1.4" stroke-linecap="round"/>
  <line x1="2.2" y1="8" x2="13.8" y2="8" stroke="#94A3B8" stroke-width="1.4" stroke-linecap="round"/>
  <line x1="2.2" y1="11.5" x2="13.8" y2="11.5" stroke="#94A3B8" stroke-width="1.4" stroke-linecap="round"/>
  <circle cx="5.5" cy="4.5" r="1.6" fill="#38BDF8"/>
  <circle cx="10.5" cy="8" r="1.6" fill="#38BDF8"/>
  <circle cx="6.8" cy="11.5" r="1.6" fill="#38BDF8"/>
</svg>"##;

#[cfg(test)]
mod tests {
    use super::{FileIconKind, cached_image, classify_file_icon};
    use std::path::Path;

    #[test]
    fn classifies_common_extensions_and_special_filenames() {
        let cases = [
            ("app.py", Some(FileIconKind::Python)),
            ("Main.java", Some(FileIconKind::Java)),
            ("src/lib.rs", Some(FileIconKind::Rust)),
            ("server.go", Some(FileIconKind::Go)),
            ("index.js", Some(FileIconKind::JavaScript)),
            ("index.ts", Some(FileIconKind::TypeScript)),
            ("App.tsx", Some(FileIconKind::React)),
            ("App.jsx", Some(FileIconKind::React)),
            ("build.gradle.kts", Some(FileIconKind::Kotlin)),
            ("SparkJob.scala", Some(FileIconKind::Scala)),
            ("util.c", Some(FileIconKind::C)),
            ("engine.cpp", Some(FileIconKind::Cpp)),
            ("query.sql", Some(FileIconKind::Sql)),
            ("index.html", Some(FileIconKind::Html)),
            ("style.css", Some(FileIconKind::Css)),
            ("pom.xml", Some(FileIconKind::Xml)),
            ("logo.svg", Some(FileIconKind::Svg)),
            ("data.jsonl", Some(FileIconKind::Json)),
            ("ci.yml", Some(FileIconKind::Yaml)),
            ("Cargo.toml", Some(FileIconKind::Toml)),
            ("Cargo.lock", Some(FileIconKind::Toml)),
            ("README.md", Some(FileIconKind::Markdown)),
            ("deploy.sh", Some(FileIconKind::Shell)),
            ("Gemfile", Some(FileIconKind::Ruby)),
            ("index.php", Some(FileIconKind::Php)),
            ("init.lua", Some(FileIconKind::Lua)),
            ("Makefile", Some(FileIconKind::Makefile)),
            ("changes.diff", Some(FileIconKind::Diff)),
            ("Dockerfile", Some(FileIconKind::Docker)),
            (".gitignore", Some(FileIconKind::Git)),
            ("metrics.csv", Some(FileIconKind::Csv)),
            ("photo.png", Some(FileIconKind::Image)),
            (".env.local", Some(FileIconKind::Config)),
            ("notes.txt", None),
            ("LICENSE", None),
        ];

        for (path, expected) in cases {
            assert_eq!(classify_file_icon(Path::new(path)), expected, "path={path}");
        }
    }

    #[test]
    fn every_icon_svg_is_valid_pure_vector_svg() {
        let all = [
            FileIconKind::Python,
            FileIconKind::Java,
            FileIconKind::Rust,
            FileIconKind::Go,
            FileIconKind::JavaScript,
            FileIconKind::TypeScript,
            FileIconKind::React,
            FileIconKind::Kotlin,
            FileIconKind::Scala,
            FileIconKind::C,
            FileIconKind::Cpp,
            FileIconKind::Sql,
            FileIconKind::Html,
            FileIconKind::Css,
            FileIconKind::Xml,
            FileIconKind::Svg,
            FileIconKind::Json,
            FileIconKind::Yaml,
            FileIconKind::Toml,
            FileIconKind::Markdown,
            FileIconKind::Shell,
            FileIconKind::Ruby,
            FileIconKind::Php,
            FileIconKind::Lua,
            FileIconKind::Makefile,
            FileIconKind::Diff,
            FileIconKind::Docker,
            FileIconKind::Git,
            FileIconKind::Csv,
            FileIconKind::Image,
            FileIconKind::Config,
        ];
        for kind in all {
            let image = cached_image(kind);
            let svg = std::str::from_utf8(image.bytes()).expect("valid utf-8 svg");
            assert!(svg.starts_with("<svg "), "{kind:?} missing <svg");
            assert!(svg.trim_end().ends_with("</svg>"), "{kind:?} missing </svg>");
            assert!(!svg.contains("<text"), "{kind:?} must not use <text>");
        }
    }
}
