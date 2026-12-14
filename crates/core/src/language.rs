//! Maps file paths (by filename or extension) to supported tree-sitter language IDs.

use std::path::Path;

/// The fixed set of syntax-highlighting language IDs supported by `vinner-editor`.
pub const SUPPORTED_LANGUAGES: &[&str] = &[
    "rust",
    "python",
    "go",
    "java",
    "kotlin",
    "scala",
    "javascript",
    "typescript",
    "tsx",
    "html",
    "css",
    "sql",
    "json",
    "yaml",
    "toml",
    "markdown",
    "bash",
    "c",
    "cpp",
    "ruby",
    "php",
    "lua",
    "make",
    "diff",
    "xml",
];

/// Maps a file path to a supported language ID, or `None` for plain text.
///
/// Matches well-known filenames first (e.g. `.bashrc`, `Cargo.lock`, `SConstruct`),
/// then falls back to case-insensitive file extension matching.
///
/// Files whose syntax is not among [`SUPPORTED_LANGUAGES`] (such as `Makefile` or
/// `Dockerfile`) return `None` so the editor displays them as plain text.
pub fn detect_language(path: &Path) -> Option<&'static str> {
    let file_name = path.file_name()?.to_str()?;

    if let Some(lang) = match_filename(file_name) {
        return lang;
    }

    let ext = path.extension()?.to_str()?;
    match_extension(ext)
}

/// Detects a language from a script's first line shebang (e.g. `#!/usr/bin/env python3`).
///
/// Useful as a fallback when [`detect_language`] returns `None` for extensionless scripts.
pub fn detect_language_from_shebang(first_line: &str) -> Option<&'static str> {
    let rest = first_line.strip_prefix("#!")?.trim();
    let mut parts = rest.split_whitespace();
    let first = parts.next()?;
    let bin_name = Path::new(first).file_name()?.to_str()?;

    let interp = if bin_name == "env" {
        // Skip flags like `-S` before the interpreter name.
        parts.find(|tok| !tok.starts_with('-'))?
    } else {
        bin_name
    };

    // Strip path prefix if env was given a path, and lowercase for matching.
    let interp = Path::new(interp)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(interp)
        .to_ascii_lowercase();

    if interp == "sh"
        || interp == "bash"
        || interp == "zsh"
        || interp == "ksh"
        || interp == "dash"
        || interp == "ash"
    {
        Some("bash")
    } else if interp == "python" || interp.starts_with("python2") || interp.starts_with("python3") {
        Some("python")
    } else if interp == "node" || interp.starts_with("nodejs") || interp == "deno" || interp == "bun" {
        Some("javascript")
    } else if interp == "ruby" || interp.starts_with("ruby2") || interp.starts_with("ruby3") {
        Some("ruby")
    } else if interp == "php" {
        Some("php")
    } else if interp == "lua" || interp == "luajit" {
        Some("lua")
    } else {
        None
    }
}

/// Detects language by path first, falling back to shebang inspection on `first_line`.
pub fn detect_language_with_shebang(path: &Path, first_line: Option<&str>) -> Option<&'static str> {
    detect_language(path).or_else(|| first_line.and_then(detect_language_from_shebang))
}

/// Returns `Some(Some(lang))` for a matched filename, `Some(None)` to explicitly force
/// plain text, or `None` to fall through to extension matching.
fn match_filename(file_name: &str) -> Option<Option<&'static str>> {
    match file_name {
        // Shell dotfiles and scripts
        ".bashrc"
        | ".bash_profile"
        | ".bash_logout"
        | ".bash_aliases"
        | ".profile"
        | ".zshrc"
        | ".zprofile"
        | ".zshenv"
        | ".zlogin"
        | ".zlogout"
        | "bashrc"
        | "zshrc"
        | "PKGBUILD"
        | "APKBUILD" => Some(Some("bash")),

        // TOML lockfiles / manifests without `.toml` extension
        "Cargo.lock" | "Pipfile" | "poetry.lock" | "uv.lock" | "pdm.lock" | "Gopkg.lock" => {
            Some(Some("toml"))
        }

        // Python build scripts without `.py` extension
        "SConstruct" | "SConscript" => Some(Some("python")),

        // JSON config dotfiles
        ".babelrc" | ".eslintrc" | ".prettierrc" | ".swcrc" | ".jshintrc" | "flake.lock"
        | "composer.lock" => Some(Some("json")),

        // YAML config dotfiles
        ".clang-format" | ".clang-tidy" | ".gemrc" => Some(Some("yaml")),

        // Ruby project files without `.rb` extension
        "Gemfile" | "Rakefile" | "Podfile" | "Fastfile" | "Appfile" | "Brewfile"
        | "Vagrantfile" => Some(Some("ruby")),

        // Makefiles
        "Makefile" | "makefile" | "GNUmakefile" => Some(Some("make")),

        // Explicitly plain text: no dedicated grammar in SUPPORTED_LANGUAGES
        "Dockerfile" | "Containerfile" => Some(None),

        _ => None,
    }
}

fn match_extension(ext: &str) -> Option<&'static str> {
    match ext.to_ascii_lowercase().as_str() {
        "rs" => Some("rust"),
        "py" | "pyi" | "pyw" | "py3" => Some("python"),
        "go" => Some("go"),
        "java" => Some("java"),
        "kt" | "kts" | "ktm" => Some("kotlin"),
        "scala" | "sc" | "sbt" => Some("scala"),
        "js" | "mjs" | "cjs" | "jsx" => Some("javascript"),
        "ts" | "mts" | "cts" => Some("typescript"),
        "tsx" => Some("tsx"),
        "html" | "htm" | "xhtml" => Some("html"),
        "css" | "scss" => Some("css"),
        "sql" | "ddl" | "dml" => Some("sql"),
        "json" | "jsonc" | "json5" | "geojson" | "ipynb" | "webmanifest" => Some("json"),
        "yaml" | "yml" => Some("yaml"),
        "toml" => Some("toml"),
        "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx" => Some("markdown"),
        "sh" | "bash" | "zsh" | "ksh" | "bats" | "ebuild" | "eclass" | "command" => Some("bash"),
        "c" | "h" => Some("c"),
        "cpp" | "cc" | "cxx" | "c++" | "hpp" | "hh" | "hxx" | "h++" | "ipp" | "tpp" | "inl"
        | "cu" | "cuh" => Some("cpp"),
        "rb" | "rake" | "gemspec" => Some("ruby"),
        "php" | "phtml" => Some("php"),
        "lua" => Some("lua"),
        "mk" | "mak" => Some("make"),
        "diff" | "patch" => Some("diff"),
        "xml" | "xsd" | "xsl" | "xslt" | "svg" | "plist" | "xaml" | "csproj" | "fsproj"
        | "vbproj" | "props" | "targets" | "resx" | "wsdl" | "xlf" | "xliff" | "rss" | "atom"
        | "kml" | "gpx" | "xib" | "storyboard" | "iml" | "pom" => Some("xml"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_supported_extensions() {
        let cases = [
            ("src/main.rs", Some("rust")),
            ("src/MAIN.RS", Some("rust")),
            ("script.py", Some("python")),
            ("types.pyi", Some("python")),
            ("cmd/server.go", Some("go")),
            ("Main.java", Some("java")),
            ("App.kt", Some("kotlin")),
            ("build.gradle.kts", Some("kotlin")),
            ("Job.scala", Some("scala")),
            ("build.sbt", Some("scala")),
            ("index.js", Some("javascript")),
            ("app.jsx", Some("javascript")),
            ("mod.mjs", Some("javascript")),
            ("index.ts", Some("typescript")),
            ("App.tsx", Some("tsx")),
            ("index.html", Some("html")),
            ("styles.css", Some("css")),
            ("schema.sql", Some("sql")),
            ("config.json", Some("json")),
            ("tsconfig.jsonc", Some("json")),
            ("ci.yml", Some("yaml")),
            ("deploy.yaml", Some("yaml")),
            ("Cargo.toml", Some("toml")),
            ("README.md", Some("markdown")),
            ("guide.markdown", Some("markdown")),
            ("run.sh", Some("bash")),
            ("init.zsh", Some("bash")),
            ("lib.c", Some("c")),
            ("lib.h", Some("c")),
            ("engine.cpp", Some("cpp")),
            ("engine.cc", Some("cpp")),
            ("engine.hpp", Some("cpp")),
            ("app.rb", Some("ruby")),
            ("index.php", Some("php")),
            ("init.lua", Some("lua")),
            ("rules.mk", Some("make")),
            ("fix.patch", Some("diff")),
            ("pom.xml", Some("xml")),
            ("Info.plist", Some("xml")),
            ("icon.SVG", Some("xml")),
            ("App.csproj", Some("xml")),
            ("notes.txt", None),
            ("LICENSE", None),
        ];

        for (path, expected) in cases {
            assert_eq!(
                detect_language(Path::new(path)),
                expected,
                "path={path}"
            );
        }
    }

    #[test]
    fn maps_special_filenames() {
        assert_eq!(detect_language(Path::new("/home/u/.bashrc")), Some("bash"));
        assert_eq!(detect_language(Path::new(".zshrc")), Some("bash"));
        assert_eq!(detect_language(Path::new("Cargo.lock")), Some("toml"));
        assert_eq!(detect_language(Path::new("SConstruct")), Some("python"));
        assert_eq!(detect_language(Path::new(".eslintrc")), Some("json"));
        assert_eq!(detect_language(Path::new(".clang-format")), Some("yaml"));
        assert_eq!(detect_language(Path::new("Gemfile")), Some("ruby"));
        assert_eq!(detect_language(Path::new("Makefile")), Some("make"));
        assert_eq!(detect_language(Path::new("Dockerfile")), None);
    }

    #[test]
    fn maps_shebangs() {
        assert_eq!(
            detect_language_with_shebang(Path::new("deploy"), Some("#!/usr/bin/env bash")),
            Some("bash")
        );
        assert_eq!(
            detect_language_with_shebang(Path::new("tool"), Some("#!/usr/bin/env -S python3 -u")),
            Some("python")
        );
        assert_eq!(
            detect_language_with_shebang(Path::new("cli"), Some("#!/usr/bin/env node")),
            Some("javascript")
        );
        assert_eq!(
            detect_language_with_shebang(Path::new("rake_task"), Some("#!/usr/bin/env ruby")),
            Some("ruby")
        );
        assert_eq!(
            detect_language_with_shebang(Path::new("plain"), Some("hello world")),
            None
        );
    }

    #[test]
    fn every_returned_id_is_in_supported_languages() {
        let samples = [
            "a.rs", "a.py", "a.go", "a.java", "a.kt", "a.scala", "a.js", "a.ts", "a.tsx",
            "a.html", "a.css", "a.sql", "a.json", "a.yaml", "a.toml", "a.md", "a.sh", "a.c",
            "a.cpp", "a.rb", "a.php", "a.lua", "Makefile", "a.diff", "a.xml", ".bashrc",
            "Cargo.lock",
        ];
        for s in samples {
            let lang = detect_language(Path::new(s)).unwrap();
            assert!(SUPPORTED_LANGUAGES.contains(&lang), "unexpected id {lang}");
        }
    }
}
