#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

NO_BUILD=0
WAIT_SECS=6
RUNS=3
LIMIT_REPO_MIB=100
LIMIT_TABS_MIB=120
LIMIT_GIT_MIB=120
LIMIT_SEARCH_MIB=120
LIMIT_CPU_PCT=1.0

usage() {
    cat <<EOF
Usage: $(basename "$0") [options]

Runs release-binary memory & idle-CPU regression scenarios for vinner-editor
(median of ${RUNS} runs per scenario):
  1. repo-only           (limit: ${LIMIT_REPO_MIB} MiB, CPU <= ${LIMIT_CPU_PCT}%)
  2. 10k-fixture-5-tabs  (limit: ${LIMIT_TABS_MIB} MiB, CPU <= ${LIMIT_CPU_PCT}%)
  3. git-panel-diff      (limit: ${LIMIT_GIT_MIB} MiB, CPU <= ${LIMIT_CPU_PCT}%)
  4. search-results      (limit: ${LIMIT_SEARCH_MIB} MiB, CPU <= ${LIMIT_CPU_PCT}%)

Exits non-zero if any scenario's median phys_footprint or idle CPU exceeds its threshold.

Options:
  --no-build             Skip cargo build --release
  --wait <secs>          Seconds to wait before sampling idle metrics (default: ${WAIT_SECS})
  --runs <n>             Runs per scenario for median calculation (default: ${RUNS})
  -h, --help             Show this help
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)
            NO_BUILD=1
            shift
            ;;
        --wait)
            WAIT_SECS="$2"
            shift 2
            ;;
        --runs)
            RUNS="$2"
            shift 2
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
    cargo build --release -p vinner-editor
fi

BIN="${REPO_ROOT}/target/release/vinner-editor"
if [[ ! -x "${BIN}" ]]; then
    echo "Error: release binary not found at ${BIN}" >&2
    exit 1
fi

TMP_ROOT="$(mktemp -d /tmp/vinner_mem_reg_XXXXXX)"
trap 'rm -rf "${TMP_ROOT}"' EXIT

# 1. Create 10k-file fixture + 10k-line Chinese Python file + 4 additional tabs (5 tabs total)
FIXTURE_10K="${TMP_ROOT}/fixture_10k"
echo "=== Preparing 10k fixture & demo git repo ==="
python3 - "${FIXTURE_10K}" <<'PY'
import os, sys
root = sys.argv[1]
os.makedirs(root, exist_ok=True)
# 100 dirs x 100 files = 10,000 files
for d in range(100):
    ddir = os.path.join(root, f"pkg_{d:02d}")
    os.makedirs(ddir, exist_ok=True)
    for f in range(100):
        with open(os.path.join(ddir, f"mod_{f:02d}.rs"), "w", encoding="utf-8") as fh:
            fh.write(f"pub fn fn_{d}_{f}() -> usize {{ {d * 100 + f} }}\n")

with open(os.path.join(root, "tab2.rs"), "w", encoding="utf-8") as fh:
    fh.write("// Rust sample tab 2\n" + "\n".join(f"fn helper_{i}() -> i32 {{ {i} }}" for i in range(200)) + "\n")
with open(os.path.join(root, "tab3.ts"), "w", encoding="utf-8") as fh:
    fh.write("// TypeScript sample tab 3\n" + "\n".join(f"export const item{i}: number = {i};" for i in range(200)) + "\n")
with open(os.path.join(root, "tab4.md"), "w", encoding="utf-8") as fh:
    fh.write("# 文档标题\n\n" + "\n".join(f"- 第 {i} 条回归测试说明" for i in range(200)) + "\n")
with open(os.path.join(root, "tab5.json"), "w", encoding="utf-8") as fh:
    fh.write("{\n" + ",\n".join(f'  "key_{i}": {i}' for i in range(200)) + "\n}\n")
PY
python3 "${REPO_ROOT}/scripts/gen_fixture.py" -o "${FIXTURE_10K}/fixture_10k.py" -n 10000 >/dev/null

# 2. Create demo git repo with commits + unstaged changes
DEMO_GIT="${TMP_ROOT}/demo_git"
mkdir -p "${DEMO_GIT}/src"
GIT_CONFIG_GLOBAL=/dev/null git -C "${DEMO_GIT}" init -q -b main
GIT_CONFIG_GLOBAL=/dev/null git -C "${DEMO_GIT}" config user.name "Bench User"
GIT_CONFIG_GLOBAL=/dev/null git -C "${DEMO_GIT}" config user.email "bench@example.com"
cat > "${DEMO_GIT}/src/app.rs" <<'RS'
// 极简编辑器回归测试模块
pub fn greet(name: &str) -> String {
    format!("Hello, {name}!")
}

pub fn add(a: i32, b: i32) -> i32 {
    a + b
}

pub fn version() -> &'static str {
    "0.1.0"
}
RS
GIT_CONFIG_GLOBAL=/dev/null git -C "${DEMO_GIT}" add -A
GIT_CONFIG_GLOBAL=/dev/null git -C "${DEMO_GIT}" commit -q -m "Initial commit"
cat > "${DEMO_GIT}/src/app.rs" <<'RS'
// 极简编辑器回归测试模块（已修改）
pub fn greet(name: &str) -> String {
    format!("你好, {name}!")
}

pub fn add(a: i32, b: i32) -> i32 {
    a.saturating_add(b)
}

pub fn multiply(a: i32, b: i32) -> i32 {
    a * b
}

pub fn version() -> &'static str {
    "0.2.0"
}
RS

parse_footprint_mib() {
    local pid="$1"
    local raw=""
    raw="$(footprint -p "${pid}" 2>/dev/null || true)"
    local mib
    mib="$(python3 -c '
import re, sys
txt = sys.stdin.read()
m = re.search(r"phys_footprint:\s*([0-9]+(?:\.[0-9]+)?)\s*([KMG]?i?B)", txt, re.I)
if not m:
    sys.exit(1)
val = float(m.group(1))
unit = m.group(2).upper()
if unit in ("B",):
    mib = val / (1024 * 1024)
elif unit in ("KB", "KIB"):
    mib = val / 1024.0
elif unit in ("MB", "MIB"):
    mib = val
elif unit in ("GB", "GIB"):
    mib = val * 1024.0
else:
    sys.exit(1)
print(f"{mib:.2f}")
' <<< "${raw}" 2>/dev/null || true)"

    if [[ -n "${mib}" ]]; then
        echo "${mib}"
        return 0
    fi

    # Fallback to vmmap --summary
    raw="$(vmmap --summary "${pid}" 2>/dev/null || true)"
    python3 -c '
import re, sys
txt = sys.stdin.read()
m = re.search(r"Physical footprint:\s*([0-9]+(?:\.[0-9]+)?)\s*([KMG])", txt, re.I)
if not m:
    sys.exit(1)
val = float(m.group(1))
unit = m.group(2).upper()
if unit == "K":
    mib = val / 1024.0
elif unit == "M":
    mib = val
elif unit == "G":
    mib = val * 1024.0
else:
    sys.exit(1)
print(f"{mib:.2f}")
' <<< "${raw}"
}

RESULTS_FILE="${TMP_ROOT}/results.tsv"
: > "${RESULTS_FILE}"
OVERALL_FAIL=0

run_scenario() {
    local name="$1"
    local limit_mib="$2"
    shift 2
    local exit_ms="$(( (WAIT_SECS + 6) * 1000 ))"

    local fp_samples=()
    local cpu_samples_all=()
    local run_failed=0

    echo "Running scenario: ${name} (${RUNS} runs, limit <= ${limit_mib} MiB) ..."
    for (( r = 1; r <= RUNS; r++ )); do
        "${BIN}" "$@" --no-session --exit-after-ms "${exit_ms}" >/dev/null 2>&1 &
        local pid=$!

        sleep "${WAIT_SECS}"

        if ! kill -0 "${pid}" 2>/dev/null; then
            echo "  run ${r}: ERROR: process exited prematurely" >&2
            run_failed=1
            wait "${pid}" || true
            continue
        fi

        # Sample idle CPU 3 times @ 1s intervals
        local cpu_samples=()
        for i in 1 2 3; do
            local c
            c="$(ps -o %cpu= -p "${pid}" 2>/dev/null | tr -d ' ' || echo "99.9")"
            cpu_samples+=("${c:-0.0}")
            if [[ $i -lt 3 ]]; then
                sleep 1
            fi
        done

        local cpu_avg
        cpu_avg="$(python3 -c '
import sys
vals = [float(x) for x in sys.argv[1:]]
print(f"{sum(vals)/len(vals):.2f}")
' "${cpu_samples[@]}")"

        local fp_mib
        fp_mib="$(parse_footprint_mib "${pid}" || echo "ERR")"

        wait "${pid}" || true

        if [[ "${fp_mib}" == "ERR" ]]; then
            echo "  run ${r}: ERROR: failed to parse footprint" >&2
            run_failed=1
        else
            echo "  run ${r}: footprint=${fp_mib} MiB, idle_cpu=${cpu_avg}%"
            fp_samples+=("${fp_mib}")
            cpu_samples_all+=("${cpu_avg}")
        fi
    done

    if [[ ${run_failed} -ne 0 || ${#fp_samples[@]} -eq 0 ]]; then
        printf "%s\tERR\t%s\tERR\t-\tFAIL\n" "${name}" "${limit_mib}" >> "${RESULTS_FILE}"
        OVERALL_FAIL=1
        return
    fi

    local fp_med cpu_med runs_str
    fp_med="$(python3 -c 'import statistics, sys; print(f"{statistics.median(float(x) for x in sys.argv[1:]):.2f}")' "${fp_samples[@]}")"
    cpu_med="$(python3 -c 'import statistics, sys; print(f"{statistics.median(float(x) for x in sys.argv[1:]):.2f}")' "${cpu_samples_all[@]}")"
    runs_str="$(IFS=,; echo "${fp_samples[*]}")"

    local status="PASS"
    if ! python3 -c "import sys; sys.exit(0 if (float('${fp_med}') <= float('${limit_mib}') and float('${cpu_med}') <= float('${LIMIT_CPU_PCT}')) else 1)"; then
        status="FAIL"
        OVERALL_FAIL=1
    fi

    printf "%s\t%s\t%s\t%s\t%s\t%s\n" "${name}" "${fp_med}" "${limit_mib}" "${cpu_med}" "${runs_str}" "${status}" >> "${RESULTS_FILE}"
}

run_scenario "repo-only" "${LIMIT_REPO_MIB}" "${REPO_ROOT}"
run_scenario "10k-fixture-5-tabs" "${LIMIT_TABS_MIB}" "${FIXTURE_10K}" \
    --open "${FIXTURE_10K}/fixture_10k.py" \
    --open "${FIXTURE_10K}/tab2.rs" \
    --open "${FIXTURE_10K}/tab3.ts" \
    --open "${FIXTURE_10K}/tab4.md" \
    --open "${FIXTURE_10K}/tab5.json"
run_scenario "git-panel-diff" "${LIMIT_GIT_MIB}" "${DEMO_GIT}" \
    --focus-git --open-diff src/app.rs
run_scenario "search-results" "${LIMIT_SEARCH_MIB}" "${REPO_ROOT}" \
    --focus-search --search WorkspaceView

echo ""
echo "=== Memory & Idle CPU Regression Summary (median of ${RUNS} runs) ==="
printf "%-20s | %12s | %10s | %9s | %-24s | %s\n" "Scenario" "Median(MiB)" "Limit(MiB)" "Idle CPU%" "Runs(MiB)" "Status"
printf "%-20s-+-%12s-+-%10s-+-%9s-+-%-24s-+-%s\n" "--------------------" "------------" "----------" "---------" "------------------------" "------"
while IFS=$'\t' read -r name fp lim cpu runs st; do
    printf "%-20s | %12s | %10s | %9s | %-24s | %s\n" "${name}" "${fp}" "${lim}" "${cpu}" "${runs}" "${st}"
done < "${RESULTS_FILE}"

if [[ ${OVERALL_FAIL} -ne 0 ]]; then
    echo ""
    echo "FAILED: one or more scenarios exceeded memory or idle CPU (<= ${LIMIT_CPU_PCT}%) thresholds." >&2
    exit 1
fi

echo ""
echo "PASSED: all scenarios within memory and idle CPU budgets."
