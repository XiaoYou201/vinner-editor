#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

TARGET_PATH="${REPO_ROOT}"
OPEN_FILE=""
WAIT_SECS=5
NO_BUILD=0
CARGO_EXTRA_ARGS=""
SCREENSHOT_PATH=""
EXTRA_APP_ARGS=()

usage() {
    cat <<EOF
Usage: $(basename "$0") [path] [options] [-- <extra-app-args>...]

Builds release binary (unless --no-build), launches vinner-editor, waits until
idle, and reports macOS footprint (phys_footprint), vmmap summary, ps idle CPU/RSS,
/usr/bin/time -l peak memory footprint & max RSS, startup time, and binary size.

Options:
  --open <file>          Open <file> automatically on startup
  --wait <secs>          Seconds to wait before sampling idle metrics (default: 5)
  --no-build             Skip cargo build --release
  --cargo-args "<args>"  Extra args passed to cargo build (e.g. "--features gpui-fast")
  --screenshot <path>    Attempt screencapture while window is open
  -- <args>...           Forward remaining arguments directly to vinner-editor
  -h, --help             Show this help
EOF
}

POSITIONAL_SET=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --open)
            OPEN_FILE="$2"
            shift 2
            ;;
        --wait)
            WAIT_SECS="$2"
            shift 2
            ;;
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --cargo-args)
            CARGO_EXTRA_ARGS="$2"
            shift 2
            ;;
        --screenshot)
            SCREENSHOT_PATH="$2"
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --)
            shift
            EXTRA_APP_ARGS+=("$@")
            break
            ;;
        *)
            if [[ $POSITIONAL_SET -eq 0 ]]; then
                TARGET_PATH="$1"
                POSITIONAL_SET=1
                shift
            else
                echo "Unknown argument: $1" >&2
                exit 2
            fi
            ;;
    esac
done

# Pick cargo command: honor CARGO_TOOLCHAIN if set; otherwise auto-use +1.100.0
# if active rustc is older than 1.95 and 1.100.0 is installed.
CARGO_CMD=(cargo)
if [[ -n "${CARGO_TOOLCHAIN:-}" ]]; then
    CARGO_CMD=(cargo "+${CARGO_TOOLCHAIN}")
else
    RUSTC_VER="$(rustc --version | awk '{print $2}')"
    RUSTC_MINOR="$(echo "${RUSTC_VER}" | cut -d. -f2)"
    if [[ "${RUSTC_MINOR}" -lt 95 ]] && rustup toolchain list 2>/dev/null | grep -q '^1\.100\.0'; then
        CARGO_CMD=(cargo "+1.100.0")
    fi
fi

cd "${REPO_ROOT}"

BUILD_ELAPSED=""
if [[ ${NO_BUILD} -eq 0 ]]; then
    echo "=== Building release (${CARGO_CMD[*]} build --release -p vinner-editor ${CARGO_EXTRA_ARGS}) ==="
    BUILD_START="$(python3 -c 'import time; print(time.monotonic())')"
    # shellcheck disable=SC2086
    "${CARGO_CMD[@]}" build --release -p vinner-editor ${CARGO_EXTRA_ARGS}
    BUILD_END="$(python3 -c 'import time; print(time.monotonic())')"
    BUILD_ELAPSED="$(python3 -c "print(f'{${BUILD_END} - ${BUILD_START}:.2f}s')")"
    echo "Release build time: ${BUILD_ELAPSED}"
fi

BIN="${REPO_ROOT}/target/release/vinner-editor"
if [[ ! -x "${BIN}" ]]; then
    echo "Error: release binary not found at ${BIN}" >&2
    exit 1
fi

BIN_BYTES="$(stat -f%z "${BIN}")"
BIN_MIB="$(python3 -c "print(f'{${BIN_BYTES} / (1024*1024):.2f}')")"
echo ""
echo "=== Binary ==="
echo "Path: ${BIN}"
echo "Size: ${BIN_BYTES} bytes (${BIN_MIB} MiB)"

EXIT_AFTER_MS="$(( (WAIT_SECS + 6) * 1000 ))"
APP_ARGS=("${TARGET_PATH}" "--exit-after-ms" "${EXIT_AFTER_MS}")
if [[ -n "${OPEN_FILE}" ]]; then
    APP_ARGS+=("--open" "${OPEN_FILE}")
fi
if [[ ${#EXTRA_APP_ARGS[@]} -gt 0 ]]; then
    APP_ARGS+=("${EXTRA_APP_ARGS[@]}")
fi

TMP_LOG="$(mktemp /tmp/vinner_mem_XXXXXX.log)"
trap 'rm -f "${TMP_LOG}"' EXIT

echo ""
echo "=== Launching ==="
echo "Command: ${BIN} ${APP_ARGS[*]}"

/usr/bin/time -l env VINNER_BENCH_TIMING=1 "${BIN}" "${APP_ARGS[@]}" > /dev/null 2> "${TMP_LOG}" &
TIME_PID=$!

# Resolve child PID spawned by /usr/bin/time
APP_PID=""
for _ in $(seq 1 50); do
    APP_PID="$(pgrep -P "${TIME_PID}" 2>/dev/null | head -n 1 || true)"
    if [[ -n "${APP_PID}" ]]; then
        break
    fi
    sleep 0.1
done

if [[ -z "${APP_PID}" ]]; then
    echo "Error: failed to locate vinner-editor child PID under time PID ${TIME_PID}" >&2
    wait "${TIME_PID}" || true
    cat "${TMP_LOG}" >&2
    exit 1
fi

echo "App PID: ${APP_PID} (waiting ${WAIT_SECS}s to settle to idle...)"
sleep "${WAIT_SECS}"

if ! kill -0 "${APP_PID}" 2>/dev/null; then
    echo "Error: app exited prematurely before measurement" >&2
    wait "${TIME_PID}" || true
    cat "${TMP_LOG}" >&2
    exit 1
fi

echo ""
echo "=== Idle CPU & RSS (ps -o %cpu,rss,vsz; 3 samples @ 1s) ==="
for i in 1 2 3; do
    PS_LINE="$(ps -o %cpu=,rss=,vsz= -p "${APP_PID}" 2>/dev/null || echo "exited")"
    echo "sample ${i}: ${PS_LINE}  (cpu%, rss_KiB, vsz_KiB)"
    if [[ $i -lt 3 ]]; then
        sleep 1
    fi
done

echo ""
echo "=== macOS footprint (phys_footprint) ==="
if footprint -p "${APP_PID}" 2>&1; then
    :
else
    echo "(footprint -p failed; trying footprint ${APP_PID})"
    footprint "${APP_PID}" 2>&1 || true
fi

echo ""
echo "=== vmmap --summary (Physical footprint lines) ==="
vmmap --summary "${APP_PID}" 2>&1 | grep -E '^(Physical footprint|REGION TYPE|TOTAL|TOTAL, minus)' || true

if [[ -n "${SCREENSHOT_PATH}" ]]; then
    echo ""
    echo "=== Screenshot ==="
    WIN_ID="$(swift -e '
import CoreGraphics
import Foundation
let targetPid = Int32(CommandLine.arguments[1]) ?? -1
if let list = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as? [[String: Any]] {
    for w in list {
        if let pid = w[kCGWindowOwnerPID as String] as? Int32, pid == targetPid,
           let layer = w[kCGWindowLayer as String] as? Int, layer == 0,
           let bounds = w[kCGWindowBounds as String] as? [String: Any],
           let width = bounds["Width"] as? Double, width >= 400,
           let height = bounds["Height"] as? Double, height >= 300,
           let num = w[kCGWindowNumber as String] as? Int {
            print(num)
            break
        }
    }
}
' "${APP_PID}" 2>/dev/null || true)"
    if [[ -n "${WIN_ID}" ]]; then
        if screencapture -x -l "${WIN_ID}" "${SCREENSHOT_PATH}" 2>&1; then
            echo "Saved window ${WIN_ID} screenshot to ${SCREENSHOT_PATH}"
        else
            echo "screencapture -l ${WIN_ID} failed (likely missing Screen Recording permission)"
        fi
    else
        echo "Could not resolve window ID for PID ${APP_PID}; skipping window screenshot"
    fi
fi

# Wait for clean shutdown via --exit-after-ms so /usr/bin/time -l flushes peak stats
wait "${TIME_PID}" || true

echo ""
echo "=== Startup Timing & /usr/bin/time -l ==="
cat "${TMP_LOG}"
