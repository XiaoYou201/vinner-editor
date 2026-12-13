#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

NO_BUILD=0
CARGO_EXTRA_ARGS=""
INSTALL_DIR=""
MAKE_DMG=0

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Builds the release binary (unless --no-build) and packages a macOS .app bundle at:
  target/release/bundle/osx/Vinner Editor.app

Options:
  --no-build             Skip cargo build --release
  --cargo-args "<args>"  Extra args passed to cargo build
  --install [dir]        Install the app into dir (default /Applications), quitting and
                         relaunching a running copy and repointing ~/.local/bin/ve
  --dmg                  Also create a drag-to-install disk image next to the bundle
  -h, --help             Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --cargo-args)
            CARGO_EXTRA_ARGS="$2"
            shift 2
            ;;
        --install)
            INSTALL_DIR="/Applications"
            if [[ $# -gt 1 && "$2" != --* ]]; then
                INSTALL_DIR="$2"
                shift
            fi
            shift
            ;;
        --dmg)
            MAKE_DMG=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

cd "${REPO_ROOT}"

if [[ ${NO_BUILD} -eq 0 ]]; then
    echo "=== Building release binary ==="
    # shellcheck disable=SC2086
    cargo build --release -p vinner-editor ${CARGO_EXTRA_ARGS}
fi

BIN="${REPO_ROOT}/target/release/vinner-editor"
if [[ ! -x "${BIN}" ]]; then
    echo "Error: release binary not found at ${BIN}" >&2
    exit 1
fi

VERSION="$(awk -F'"' '/^version *= *"/ { print $2; exit }' "${REPO_ROOT}/Cargo.toml")"
VERSION="${VERSION:-0.1.0}"
# Changes on every package so macOS treats each install as an update.
BUILD_NUMBER="$(date +%Y%m%d.%H%M%S)"

BUNDLE_ROOT="${REPO_ROOT}/target/release/bundle/osx"
APP_BUNDLE="${BUNDLE_ROOT}/Vinner Editor.app"
CONTENTS_DIR="${APP_BUNDLE}/Contents"
MACOS_DIR="${CONTENTS_DIR}/MacOS"
RESOURCES_DIR="${CONTENTS_DIR}/Resources"

echo "=== Assembling ${APP_BUNDLE} (v${VERSION}) ==="
rm -rf "${APP_BUNDLE}"
mkdir -p "${MACOS_DIR}" "${RESOURCES_DIR}"

cp "${BIN}" "${MACOS_DIR}/vinner-editor"
chmod +x "${MACOS_DIR}/vinner-editor"

# Generate AppIcon.icns using Swift CoreGraphics + iconutil.
# assets/icon/app-icon.jpg (a square artwork crop) is laid out on Apple's macOS icon grid;
# without it, a minimalist glyph icon is drawn instead.
ICON_SOURCE="${REPO_ROOT}/assets/icon/app-icon.jpg"
[[ -f "${ICON_SOURCE}" ]] || ICON_SOURCE=""
TMP_DIR="$(mktemp -d /tmp/vinner_icon_XXXXXX)"
trap 'rm -rf "${TMP_DIR}"' EXIT
ICONSET_DIR="${TMP_DIR}/AppIcon.iconset"
mkdir -p "${ICONSET_DIR}"

echo "=== Generating AppIcon.icns${ICON_SOURCE:+ from ${ICON_SOURCE#"${REPO_ROOT}"/}} ==="
swift - "${ICONSET_DIR}" "${ICON_SOURCE}" <<'SWIFT'
import AppKit
import CoreGraphics
import Foundation
import ImageIO

let iconsetDir = CommandLine.arguments[1]
let sourcePath = CommandLine.arguments.count > 2 ? CommandLine.arguments[2] : ""

let artwork: CGImage? = {
    guard !sourcePath.isEmpty,
          let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: sourcePath) as CFURL, nil)
    else { return nil }
    return CGImageSourceCreateImageAtIndex(src, 0, nil)
}()

func writePNG(_ ctx: CGContext, to outPath: String) {
    guard let image = ctx.makeImage(),
          let png = NSBitmapImageRep(cgImage: image).representation(using: .png, properties: [:])
    else { fatalError("Failed to encode \(outPath)") }
    try! png.write(to: URL(fileURLWithPath: outPath))
}

func makeContext(_ pixelSize: Int) -> CGContext {
    guard let ctx = CGContext(
        data: nil,
        width: pixelSize,
        height: pixelSize,
        bitsPerComponent: 8,
        bytesPerRow: pixelSize * 4,
        space: CGColorSpaceCreateDeviceRGB(),
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else { fatalError("Failed to create CGContext") }
    ctx.interpolationQuality = .high
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    return ctx
}

/// Apple's macOS icon grid: on a 1024 canvas the rounded square is 824 wide (100 inset),
/// corner radius ~185, with a soft drop shadow underneath.
func renderArtworkIcon(_ art: CGImage, pixelSize: Int, outPath: String) {
    let s = CGFloat(pixelSize)
    let ctx = makeContext(pixelSize)
    let inset = s * 100 / 1024
    let rect = CGRect(x: inset, y: inset, width: s - inset * 2, height: s - inset * 2)
    let radius = rect.width * 0.225
    let tile = CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)

    ctx.saveGState()
    ctx.setShadow(
        offset: CGSize(width: 0, height: -s * 10 / 1024),
        blur: s * 20 / 1024,
        color: CGColor(gray: 0, alpha: 0.32)
    )
    ctx.addPath(tile)
    ctx.setFillColor(CGColor(gray: 1, alpha: 1))
    ctx.fillPath()
    ctx.restoreGState()

    // Aspect-fill the artwork into the tile.
    ctx.saveGState()
    ctx.addPath(tile)
    ctx.clip()
    let scale = max(rect.width / CGFloat(art.width), rect.height / CGFloat(art.height))
    let drawSize = CGSize(width: CGFloat(art.width) * scale, height: CGFloat(art.height) * scale)
    ctx.draw(art, in: CGRect(
        x: rect.midX - drawSize.width / 2,
        y: rect.midY - drawSize.height / 2,
        width: drawSize.width,
        height: drawSize.height
    ))
    ctx.restoreGState()

    // Hairline edge so light artwork still reads as a tile on light backgrounds.
    ctx.saveGState()
    ctx.addPath(tile)
    ctx.setStrokeColor(CGColor(gray: 0, alpha: 0.12))
    ctx.setLineWidth(max(0.5, s / 512))
    ctx.strokePath()
    ctx.restoreGState()

    writePNG(ctx, to: outPath)
}

func renderIcon(pixelSize: Int, outPath: String) {
    if let art = artwork {
        renderArtworkIcon(art, pixelSize: pixelSize, outPath: outPath)
        return
    }
    let s = CGFloat(pixelSize)
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    guard let ctx = CGContext(
        data: nil,
        width: pixelSize,
        height: pixelSize,
        bitsPerComponent: 8,
        bytesPerRow: pixelSize * 4,
        space: colorSpace,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fatalError("Failed to create CGContext")
    }

    ctx.interpolationQuality = .high
    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)

    // macOS app icon safe inset (~10% padding) + rounded squircle
    let inset = s * 0.08
    let rect = CGRect(x: inset, y: inset, width: s - inset * 2, height: s - inset * 2)
    let cornerRadius = rect.width * 0.225
    let roundedPath = CGPath(roundedRect: rect, cornerWidth: cornerRadius, cornerHeight: cornerRadius, transform: nil)

    // Tokyo Night dark gradient background
    ctx.saveGState()
    ctx.addPath(roundedPath)
    ctx.clip()
    let colors = [
        CGColor(red: 0.141, green: 0.157, blue: 0.231, alpha: 1.0), // #24283b
        CGColor(red: 0.086, green: 0.090, blue: 0.133, alpha: 1.0), // #161722
    ] as CFArray
    if let gradient = CGGradient(colorsSpace: colorSpace, colors: colors, locations: [0.0, 1.0]) {
        ctx.drawLinearGradient(
            gradient,
            start: CGPoint(x: rect.midX, y: rect.maxY),
            end: CGPoint(x: rect.midX, y: rect.minY),
            options: []
        )
    }

    // Subtle top highlight sheen
    let sheenRect = CGRect(x: rect.minX, y: rect.midY, width: rect.width, height: rect.height * 0.5)
    let sheenColors = [
        CGColor(red: 0.478, green: 0.635, blue: 0.969, alpha: 0.14),
        CGColor(red: 0.478, green: 0.635, blue: 0.969, alpha: 0.0),
    ] as CFArray
    if let sheen = CGGradient(colorsSpace: colorSpace, colors: sheenColors, locations: [0.0, 1.0]) {
        ctx.drawLinearGradient(
            sheen,
            start: CGPoint(x: sheenRect.midX, y: sheenRect.maxY),
            end: CGPoint(x: sheenRect.midX, y: sheenRect.minY),
            options: []
        )
    }
    ctx.restoreGState()

    // Crisp outer border
    ctx.saveGState()
    ctx.addPath(roundedPath)
    ctx.setStrokeColor(CGColor(red: 0.337, green: 0.373, blue: 0.537, alpha: 0.85))
    ctx.setLineWidth(max(1.0, s * 0.018))
    ctx.strokePath()
    ctx.restoreGState()

    // Minimalist geometric "V" glyph in Tokyo Night blue (#7aa2f7)
    let vPath = CGMutablePath()
    let strokeW = max(1.6, s * 0.095)
    let leftTop = CGPoint(x: s * 0.27, y: s * 0.69)
    let bottom = CGPoint(x: s * 0.49, y: s * 0.28)
    let rightTop = CGPoint(x: s * 0.71, y: s * 0.69)
    vPath.move(to: leftTop)
    vPath.addLine(to: bottom)
    vPath.addLine(to: rightTop)

    ctx.saveGState()
    ctx.addPath(vPath)
    ctx.setStrokeColor(CGColor(red: 0.478, green: 0.635, blue: 0.969, alpha: 1.0)) // #7aa2f7
    ctx.setLineWidth(strokeW)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)
    ctx.strokePath()
    ctx.restoreGState()

    // Minimalist code-cursor underline accent in green (#9ece6a)
    let barW = s * 0.16
    let barH = max(1.2, s * 0.052)
    let barRect = CGRect(x: s * 0.62, y: s * 0.255, width: barW, height: barH)
    let barPath = CGPath(roundedRect: barRect, cornerWidth: barH * 0.45, cornerHeight: barH * 0.45, transform: nil)
    ctx.saveGState()
    ctx.addPath(barPath)
    ctx.setFillColor(CGColor(red: 0.620, green: 0.808, blue: 0.416, alpha: 1.0)) // #9ece6a
    ctx.fillPath()
    ctx.restoreGState()

    writePNG(ctx, to: outPath)
}

let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]

for (name, px) in specs {
    renderIcon(pixelSize: px, outPath: "\(iconsetDir)/\(name)")
}
SWIFT

iconutil -c icns "${ICONSET_DIR}" -o "${RESOURCES_DIR}/AppIcon.icns"

cat > "${CONTENTS_DIR}/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Vinner Editor</string>
    <key>CFBundleExecutable</key>
    <string>vinner-editor</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIdentifier</key>
    <string>com.vinner.editor</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Vinner Editor</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundleVersion</key>
    <string>${BUILD_NUMBER}</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>CFBundleDocumentTypes</key>
    <array>
        <!-- Every claim carries the icon: when several claims match a file, Finder takes the
             icon from whichever one it picks. -->
        <dict>
            <key>CFBundleTypeName</key>
            <string>Text File</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeIconFile</key>
            <string>AppIcon.icns</string>
            <key>CFBundleTypeExtensions</key>
            <array>
                <string>json</string>
                <string>jsonl</string>
                <string>ndjson</string>
                <string>jsonc</string>
                <string>json5</string>
                <string>cfg</string>
                <string>conf</string>
                <string>ini</string>
                <string>toml</string>
                <string>yaml</string>
                <string>yml</string>
                <string>env</string>
                <string>properties</string>
                <string>xml</string>
                <string>xsd</string>
                <string>xsl</string>
                <string>plist</string>
                <string>txt</string>
                <string>text</string>
                <string>log</string>
                <string>md</string>
                <string>markdown</string>
                <string>csv</string>
                <string>tsv</string>
            </array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Text Document</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeIconFile</key>
            <string>AppIcon.icns</string>
            <key>LSItemContentTypes</key>
            <array>
                <string>public.plain-text</string>
                <string>public.source-code</string>
                <string>public.script</string>
                <string>public.json</string>
                <string>public.xml</string>
                <string>com.vinner.editor.json-lines</string>
                <string>com.vinner.editor.config-file</string>
            </array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Data</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeIconFile</key>
            <string>AppIcon.icns</string>
            <key>LSItemContentTypes</key>
            <array>
                <string>public.text</string>
                <string>public.data</string>
            </array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Any File</string>
            <key>CFBundleTypeRole</key>
            <string>Editor</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>CFBundleTypeIconFile</key>
            <string>AppIcon.icns</string>
            <key>CFBundleTypeExtensions</key>
            <array>
                <string>*</string>
            </array>
        </dict>
        <dict>
            <key>CFBundleTypeName</key>
            <string>Folder</string>
            <key>CFBundleTypeRole</key>
            <string>Viewer</string>
            <key>LSHandlerRank</key>
            <string>Alternate</string>
            <key>LSItemContentTypes</key>
            <array>
                <string>public.folder</string>
            </array>
        </dict>
    </array>
    <!-- Identifiers are versioned by name: renaming one gives Finder a type it has no cached
         icon for. -->
    <key>UTImportedTypeDeclarations</key>
    <array>
        <dict>
            <key>UTTypeIdentifier</key>
            <string>com.vinner.editor.json-lines</string>
            <key>UTTypeDescription</key>
            <string>JSON Lines</string>
            <key>UTTypeConformsTo</key>
            <array>
                <string>public.plain-text</string>
            </array>
            <key>UTTypeTagSpecification</key>
            <dict>
                <key>public.filename-extension</key>
                <array>
                    <string>jsonl</string>
                    <string>ndjson</string>
                </array>
            </dict>
        </dict>
        <dict>
            <key>UTTypeIdentifier</key>
            <string>com.vinner.editor.config-file</string>
            <key>UTTypeDescription</key>
            <string>Configuration File</string>
            <key>UTTypeConformsTo</key>
            <array>
                <string>public.plain-text</string>
            </array>
            <key>UTTypeTagSpecification</key>
            <dict>
                <key>public.filename-extension</key>
                <array>
                    <string>cfg</string>
                    <string>conf</string>
                </array>
            </dict>
        </dict>
    </array>
</dict>
</plist>
EOF

# Ad-hoc sign so macOS LaunchServices opens the local bundle cleanly.
if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "${APP_BUNDLE}" >/dev/null 2>&1 || true
fi

# Let Finder offer the app in "Open With" and accept files dropped on its Dock icon. When
# installing, only the installed copy is registered so Finder does not list the app twice.
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [[ -z "${INSTALL_DIR}" && -x "${LSREGISTER}" ]]; then
    "${LSREGISTER}" -f "${APP_BUNDLE}" >/dev/null 2>&1 || true
fi

if [[ ${MAKE_DMG} -eq 1 ]]; then
    DMG="${BUNDLE_ROOT}/Vinner Editor ${VERSION}.dmg"
    STAGING="$(mktemp -d)"
    ditto "${APP_BUNDLE}" "${STAGING}/Vinner Editor.app"
    ln -s /Applications "${STAGING}/Applications"
    rm -f "${DMG}"
    hdiutil create -volname "Vinner Editor" -srcfolder "${STAGING}" -ov -format UDZO "${DMG}" >/dev/null
    rm -rf "${STAGING}"
fi

APP_PROCESS="Vinner Editor.app/Contents/MacOS/vinner-editor"
LAUNCH_TARGET="${APP_BUNDLE}"
if [[ -n "${INSTALL_DIR}" ]]; then
    INSTALLED="${INSTALL_DIR}/Vinner Editor.app"
    LAUNCH_TARGET="${INSTALLED}"
    WAS_RUNNING=0
    if pgrep -f "${APP_PROCESS}" >/dev/null; then
        WAS_RUNNING=1
        echo "=== Quitting the running Vinner Editor (edited files are saved first) ==="
        osascript -e 'tell application id "com.vinner.editor" to quit' >/dev/null 2>&1 || true
        for _ in $(seq 60); do
            pgrep -f "${APP_PROCESS}" >/dev/null || break
            sleep 0.25
        done
        if pgrep -f "${APP_PROCESS}" >/dev/null; then
            echo "Error: Vinner Editor is still running (unsaved changes?). Quit it and run again." >&2
            exit 1
        fi
    fi

    echo "=== Installing ${INSTALLED} ==="
    mkdir -p "${INSTALL_DIR}"
    rm -rf "${INSTALLED}"
    ditto "${APP_BUNDLE}" "${INSTALLED}"
    if [ -x "${LSREGISTER}" ]; then
        "${LSREGISTER}" -u "${APP_BUNDLE}" >/dev/null 2>&1 || true
        "${LSREGISTER}" -f "${INSTALLED}" >/dev/null 2>&1 || true
    fi
    CLI_LINK="${HOME}/.local/bin/ve"
    if [[ -L "${CLI_LINK}" ]]; then
        ln -sf "${INSTALLED}/Contents/MacOS/vinner-editor" "${CLI_LINK}"
    fi
    if [[ ${WAS_RUNNING} -eq 1 ]]; then
        open "${INSTALLED}"
    fi
fi

BUNDLE_SIZE="$(du -sh "${APP_BUNDLE}" | awk '{print $1}')"
echo ""
echo "=== Packaged successfully ==="
echo "Bundle:  ${APP_BUNDLE}"
echo "Size:    ${BUNDLE_SIZE}"
echo "ID:      com.vinner.editor"
echo "Version: ${VERSION}"
if [[ -n "${INSTALL_DIR}" ]]; then
    echo "Installed: ${INSTALLED}"
fi
if [[ ${MAKE_DMG} -eq 1 ]]; then
    echo "DMG:     ${DMG}"
fi
echo ""
echo "Launch via Finder, Launchpad, or Terminal:"
echo "  open \"${LAUNCH_TARGET}\""
echo ""
echo "Optional \`ve\` command: folders open as project windows, files in a single-file"
echo "window, and paths go to the running instance when there is one:"
echo "  mkdir -p ~/.local/bin && ln -sf \"${LAUNCH_TARGET}/Contents/MacOS/vinner-editor\" ~/.local/bin/ve"
