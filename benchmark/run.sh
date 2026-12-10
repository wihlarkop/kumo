#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

INHERITED_TARGET_URL="${TARGET_URL-}"
INHERITED_TARGET_URLS="${TARGET_URLS-}"
INHERITED_ITEMS_PER_PAGE="${ITEMS_PER_PAGE-}"
INHERITED_TOTAL_PAGES="${TOTAL_PAGES-}"
INHERITED_WORKLOAD_CHAINS="${WORKLOAD_CHAINS-}"
INHERITED_CONCURRENCY="${CONCURRENCY-}"
INHERITED_STORE_MODE="${STORE_MODE-}"
INHERITED_SCALE_MODE="${SCALE_MODE-}"
INHERITED_SOAK_MODE="${SOAK_MODE-}"
INHERITED_REALISTIC_MODE="${REALISTIC_MODE-}"

RUNS=3
LOCAL=false
SCALE=false
WORKLOAD=""
REALISTIC=false
REALISTIC_COMPARE=false
STORE_BENCHMARK=false
CONCURRENCY=16
SEED=0
PAGES_OVERRIDE=0
ITEMS_PER_PAGE_OVERRIDE=20

for arg in "$@"; do
    case $arg in
        --local) LOCAL=true ;;
        --runs=*) RUNS="${arg#*=}" ;;
        --concurrency=*) CONCURRENCY="${arg#*=}" ;;
        --seed=*) SEED="${arg#*=}" ;;
        --pages=*) PAGES_OVERRIDE="${arg#*=}" ;;
        --items-per-page=*) ITEMS_PER_PAGE_OVERRIDE="${arg#*=}" ;;
        --scale) SCALE=true; LOCAL=true ;;
        --soak) WORKLOAD="soak"; LOCAL=true ;;
        --large) WORKLOAD="large"; LOCAL=true ;;
        --realistic) REALISTIC=true ;;
        --realistic-compare) REALISTIC_COMPARE=true ;;
        --store) STORE_BENCHMARK=true; LOCAL=true ;;
    esac
done

if ! [[ "$RUNS" =~ ^[1-9][0-9]*$ ]] \
    || ! [[ "$SEED" =~ ^[0-9]+$ ]] \
    || ! [[ "$PAGES_OVERRIDE" =~ ^[0-9]+$ ]] \
    || ! [[ "$ITEMS_PER_PAGE_OVERRIDE" =~ ^[1-9][0-9]*$ ]]; then
    echo "error: --runs must be positive, --seed and --pages must be zero or greater, and --items-per-page must be positive" >&2
    exit 2
fi

CLASSIC_MODE=false
if ! $SCALE && [[ -z "$WORKLOAD" ]] && ! $REALISTIC && ! $REALISTIC_COMPARE && ! $STORE_BENCHMARK; then
    CLASSIC_MODE=true
    if ! [[ "$CONCURRENCY" =~ ^[1-9][0-9]*$ ]]; then
        echo "error: classic benchmark concurrency must be a positive integer" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_CONCURRENCY" && "$INHERITED_CONCURRENCY" != "16" ]]; then
        echo "error: CONCURRENCY environment overrides are unsupported; use --concurrency" >&2
        exit 2
    fi
    if [[ "$PAGES_OVERRIDE" -gt 0 && "$PAGES_OVERRIDE" -ne 50 ]]; then
        echo "error: classic benchmarks use the fixed 50-page catalogue fixture; --pages supports only 50" >&2
        exit 2
    fi
    if ! $LOCAL && [[ "$ITEMS_PER_PAGE_OVERRIDE" -ne 20 ]]; then
        echo "error: --items-per-page overrides are supported only with --local; the real fixture expects 20 items/page" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_TARGET_URL" || -n "$INHERITED_TARGET_URLS" ]]; then
        echo "error: TARGET_URL and TARGET_URLS environment overrides are unsupported for classic benchmarks" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_ITEMS_PER_PAGE" && "$INHERITED_ITEMS_PER_PAGE" != "20" ]]; then
        echo "error: ITEMS_PER_PAGE environment overrides are unsupported; use --items-per-page with --local" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_TOTAL_PAGES" && "$INHERITED_TOTAL_PAGES" != "50" ]]; then
        echo "error: TOTAL_PAGES environment overrides are unsupported for the fixed classic catalogue" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_WORKLOAD_CHAINS" && "$INHERITED_WORKLOAD_CHAINS" != "100" ]]; then
        echo "error: WORKLOAD_CHAINS environment overrides are unsupported for classic benchmarks" >&2
        exit 2
    fi
    if [[ -n "$INHERITED_STORE_MODE" && "$INHERITED_STORE_MODE" != "jsonl" ]]; then
        echo "error: STORE_MODE must be unset or jsonl for classic benchmarks" >&2
        exit 2
    fi
    for mode in "$INHERITED_SCALE_MODE" "$INHERITED_SOAK_MODE" "$INHERITED_REALISTIC_MODE"; do
        if [[ "$mode" == "true" ]]; then
            echo "error: SCALE_MODE, SOAK_MODE, and REALISTIC_MODE environment overrides are unsupported for classic benchmarks" >&2
            exit 2
        fi
    done
fi

mkdir -p results
INVOCATION_LOCK_DIR="results/.benchmark-invocation.lock"
OWNS_INVOCATION_LOCK=false
REALISTIC_SERVER_ACTIVE=false
MOCKSERVER_ACTIVE=false
cleanup_invocation() {
    status=$?
    trap - EXIT
    if $REALISTIC_SERVER_ACTIVE; then docker compose stop realisticserver >/dev/null 2>&1 || true; fi
    if $MOCKSERVER_ACTIVE; then docker compose stop mockserver >/dev/null 2>&1 || true; fi
    if $OWNS_INVOCATION_LOCK; then rmdir "$INVOCATION_LOCK_DIR" 2>/dev/null || true; fi
    exit "$status"
}
if ! mkdir "$INVOCATION_LOCK_DIR" 2>/dev/null; then
    echo "error: another benchmark invocation owns shared results, or a stale lock exists at $INVOCATION_LOCK_DIR" >&2
    exit 1
fi
OWNS_INVOCATION_LOCK=true
trap cleanup_invocation EXIT
if $CLASSIC_MODE; then
    for override_file in compose.override.yaml compose.override.yml docker-compose.override.yaml docker-compose.override.yml; do
        if [[ -e "$SCRIPT_DIR/$override_file" ]]; then
            echo "error: classic benchmarks do not support Compose override file $override_file" >&2
            exit 2
        fi
    done
    export COMPOSE_FILE="$SCRIPT_DIR/docker-compose.yml"
    export COMPOSE_DISABLE_ENV_FILE=1
    export COMPOSE_ENV_FILES=""
    export COMPOSE_PROFILES=""
    checkout_hash="$(printf '%s' "$SCRIPT_DIR" | sha256sum | cut -c1-12)"
    export COMPOSE_PROJECT_NAME="kumo-bench-$checkout_hash" COMPOSE_PATH_SEPARATOR=';'
    export COMPOSE_REMOVE_ORPHANS=0 COMPOSE_IGNORE_ORPHANS=0 COMPOSE_CONVERT_WINDOWS_PATHS=0
    export SCALE_MODE=false SOAK_MODE=false REALISTIC_MODE=false STORE_MODE=jsonl
    export TARGET_URLS=""
    if $LOCAL; then
        export TARGET_URL="http://mockserver/catalogue/page-1.html"
    else
        export TARGET_URL="https://books.toscrape.com/catalogue/page-1.html"
    fi
    TOTAL_PAGES=50
    ITEMS_PER_PAGE=$ITEMS_PER_PAGE_OVERRIDE
    WORKLOAD_CHAINS=100
    export TOTAL_PAGES ITEMS_PER_PAGE WORKLOAD_CHAINS CONCURRENCY

    aggregate="results/latest.json"
    if $LOCAL; then
        aggregate="results/latest_local.json"
    fi
    rm -f "$aggregate"
fi
export KUMO_VERSION="$(python - <<'EOF'
import re
from pathlib import Path

manifest = Path("..") / "Cargo.toml"
for line in manifest.read_text().splitlines():
    m = re.match(r'version\s*=\s*"([^"]+)"', line)
    if m:
        print(m.group(1))
        break
else:
    print("unknown")
EOF
)"

if [[ "$WORKLOAD" == "soak" ]]; then
    TOTAL_PAGES=500
    ITEMS_PER_PAGE=20
    WORKLOAD_CHAINS=100
elif [[ "$WORKLOAD" == "large" ]]; then
    TOTAL_PAGES=5000
    ITEMS_PER_PAGE=20
    WORKLOAD_CHAINS=100
elif $STORE_BENCHMARK; then
    TOTAL_PAGES=5000
    ITEMS_PER_PAGE=20
    WORKLOAD_CHAINS=100
else
    TOTAL_PAGES=50
    ITEMS_PER_PAGE=20
    WORKLOAD_CHAINS=100
fi
if [[ "$PAGES_OVERRIDE" -gt 0 ]]; then
    TOTAL_PAGES=$PAGES_OVERRIDE
fi
ITEMS_PER_PAGE=$ITEMS_PER_PAGE_OVERRIDE
export TOTAL_PAGES ITEMS_PER_PAGE WORKLOAD_CHAINS
export ITEMS_PER_PAGE

echo "==> Building images..."
echo "    KUMO_VERSION=$KUMO_VERSION"
docker compose build

start_realistic_server() {
    REALISTIC_SERVER_ACTIVE=true
    docker compose up -d realisticserver
    for _ in $(seq 1 30); do
        if curl --fail --silent http://localhost:18080/health >/dev/null; then
            break
        fi
        sleep 1
    done
    curl --fail --silent http://localhost:18080/health >/dev/null

    TARGET_URLS=""
    for chain in $(seq 1 20); do
        url="http://realisticserver/realistic/chain-${chain}/page-1.html"
        TARGET_URLS="${TARGET_URLS:+${TARGET_URLS},}${url}"
    done
    export TARGET_URLS
    export REALISTIC_MODE=true
    export CONCURRENCY=$CONCURRENCY
}

stop_realistic_server() {
    docker compose stop realisticserver
    REALISTIC_SERVER_ACTIVE=false
}

if $SCALE; then
    echo ""
    echo "==> Kumo scaling benchmark (local mock, concurrency: 1 4 8 16 32 64)..."
    docker compose up -d mockserver
    sleep 1
    TARGET_URLS=""
    for chain in $(seq 1 64); do
        url="http://mockserver/scale/chain-${chain}/page-1.html"
        TARGET_URLS="${TARGET_URLS:+${TARGET_URLS},}${url}"
    done
    export TARGET_URLS
    export SCALE_MODE=true

    mkdir -p results/scale

    for c in 1 4 8 16 32 64; do
        echo ""
        echo "--- concurrency=$c ---"
        export CONCURRENCY=$c
        for i in 1 2 3; do
            echo "    kumo @ concurrency=$c run=$i/3"
            docker compose run --rm kumo
            cp "results/kumo_stats.json" "results/scale/kumo_c${c}_run${i}_stats.json"
        done
    done

    docker compose stop mockserver
    unset CONCURRENCY
    unset TARGET_URLS
    unset SCALE_MODE

    echo ""
    echo "=== Kumo Scaling Results (median of 3 runs) ==="
    cargo run -p kumo-benchmark-compare -- scale results/scale \
        --output results/scale/summary.md \
        --json-output results/scale/summary.json
    exit 0
fi

if $REALISTIC; then
    echo ""
    echo "==> Kumo realistic resilience benchmark..."
    start_realistic_server
    curl --fail --silent --request POST http://localhost:18080/__reset >/dev/null

    rm -f results/kumo.jsonl results/kumo_stats.json results/realistic_server_stats.json
    docker compose run --rm kumo
    curl --fail --silent http://localhost:18080/__stats \
        --output results/realistic_server_stats.json
    mkdir -p results/realistic
    cargo run -p kumo-benchmark-compare -- realistic \
        results/kumo_stats.json \
        results/kumo.jsonl \
        results/realistic_server_stats.json \
        --output results/realistic/summary.md \
        --json-output results/realistic/summary.json
    cp results/kumo_stats.json results/realistic/kumo_stats.json
    cp results/realistic_server_stats.json results/realistic/server_stats.json
    stop_realistic_server
    exit 0
fi

if $REALISTIC_COMPARE; then
    echo ""
    resolved_seed=$SEED
    if [[ "$resolved_seed" == "0" ]]; then
        resolved_seed="${GITHUB_RUN_ID:-$(date +%s)}"
    fi
    echo "==> Realistic framework comparison ($RUNS runs, seed $resolved_seed)..."
    start_realistic_server
    result_dir="results/realistic-compare"
    rm -rf "$result_dir"
    mkdir -p "$result_dir"

    cargo run -p kumo-benchmark-compare -- realistic-schedule \
        "$RUNS" "$resolved_seed" \
        --output "$result_dir/schedule.json" \
        --order-output "$result_dir/schedule.tsv"

    while read -r run svc1 svc2 svc3 <&3; do
        run_dir="$result_dir/run-$run"
        mkdir -p "$run_dir"
        echo ""
        echo "    run $run/$RUNS: $svc1 -> $svc2 -> $svc3"
        for svc in "$svc1" "$svc2" "$svc3"; do
            curl --fail --silent --request POST http://localhost:18080/__reset >/dev/null
            rm -f "results/${svc}.jsonl" "results/${svc}_stats.json"
            docker compose run --rm -T "$svc" </dev/null
            cp "results/${svc}.jsonl" "$run_dir/${svc}.jsonl"
            cp "results/${svc}_stats.json" "$run_dir/${svc}_stats.json"
            curl --fail --silent http://localhost:18080/__stats \
                --output "$run_dir/${svc}_server_stats.json"
        done
    done 3< "$result_dir/schedule.tsv"

    cargo run -p kumo-benchmark-compare -- realistic-compare "$result_dir" \
        --output "$result_dir/summary.md" \
        --json-output "$result_dir/summary.json"
    stop_realistic_server
    exit 0
fi

if $STORE_BENCHMARK; then
    echo ""
    echo "==> Kumo output-store overhead benchmark..."
    docker compose up -d mockserver
    MOCKSERVER_ACTIVE=true
    sleep 1

    TARGET_URLS=""
    for chain in $(seq 1 "$WORKLOAD_CHAINS"); do
        url="http://mockserver/workload/chain-${chain}/page-1.html"
        TARGET_URLS="${TARGET_URLS:+${TARGET_URLS},}${url}"
    done
    export TARGET_URLS
    export SOAK_MODE=true
    export CONCURRENCY=$CONCURRENCY

    result_dir="results/store"
    rm -rf "$result_dir"
    mkdir -p "$result_dir"
    expected_items=$((TOTAL_PAGES * ITEMS_PER_PAGE))

    for run in 1 2 3; do
        if (( run % 2 == 0 )); then
            variants=(noop jsonl)
        else
            variants=(jsonl noop)
        fi
        echo ""
        echo "    run $run/3: ${variants[0]} -> ${variants[1]}"

        for variant in "${variants[@]}"; do
            export STORE_MODE=$variant
            rm -f results/kumo.jsonl results/kumo_stats.json
            docker compose run --rm kumo
            cp results/kumo_stats.json "$result_dir/${variant}_run${run}_stats.json"

            if [[ "$variant" == "jsonl" ]]; then
                if [[ ! -f results/kumo.jsonl ]]; then
                    echo "error: JSONL benchmark did not create results/kumo.jsonl" >&2
                    exit 1
                fi
                wc -l < results/kumo.jsonl | tr -d ' ' \
                    > "$result_dir/${variant}_run${run}_rows.txt"
            elif [[ -f results/kumo.jsonl ]]; then
                echo "error: no-op benchmark unexpectedly created results/kumo.jsonl" >&2
                exit 1
            fi
        done
    done

    unset STORE_MODE
    cargo run -p kumo-benchmark-compare -- store \
        "$result_dir" \
        "$expected_items" \
        "$TOTAL_PAGES" \
        --output "$result_dir/summary.md" \
        --json-output "$result_dir/summary.json"
    docker compose stop mockserver
    MOCKSERVER_ACTIVE=false
    exit 0
fi

if [[ -n "$WORKLOAD" ]]; then
    echo ""
    echo "==> Kumo $WORKLOAD validation ($TOTAL_PAGES pages, $ITEMS_PER_PAGE items/page)..."
    docker compose up -d mockserver
    sleep 1
    active_chains=$WORKLOAD_CHAINS
    if [[ "$TOTAL_PAGES" -lt "$active_chains" ]]; then
        active_chains=$TOTAL_PAGES
    fi
    TARGET_URLS=""
    for chain in $(seq 1 "$active_chains"); do
        url="http://mockserver/workload/chain-${chain}/page-1.html"
        TARGET_URLS="${TARGET_URLS:+${TARGET_URLS},}${url}"
    done
    export TARGET_URLS
    export SOAK_MODE=true
    export CONCURRENCY=$CONCURRENCY
    expected_items=$((TOTAL_PAGES * ITEMS_PER_PAGE))

    rm -f results/kumo.jsonl results/kumo_stats.json
    docker compose run --rm kumo
    mkdir -p "results/$WORKLOAD"
    cargo run -p kumo-benchmark-compare -- soak \
        results/kumo_stats.json \
        results/kumo.jsonl \
        "$expected_items" \
        "$TOTAL_PAGES" \
        --output "results/$WORKLOAD/summary.md" \
        --json-output "results/$WORKLOAD/summary.json"
    cp results/kumo_stats.json "results/$WORKLOAD/kumo_stats.json"
    docker compose stop mockserver
    exit 0
fi

if $LOCAL; then
    echo ""
    echo "==> Starting mock server..."
    docker compose up -d mockserver
    sleep 1
    export TARGET_URL="http://mockserver/catalogue/page-1.html"
    echo "    TARGET_URL=$TARGET_URL"
fi

export CONCURRENCY=$CONCURRENCY
echo "    CONCURRENCY=$CONCURRENCY"

for svc in kumo scrapy colly; do
    echo ""
    echo "==> Running $svc ($RUNS runs)..."
    for i in $(seq 1 "$RUNS"); do
        echo "    run $i/$RUNS"
        if $CLASSIC_MODE; then
            rm -f "results/${svc}.jsonl" "results/${svc}_stats.json" \
                "results/${svc}_run${i}_stats.json" "results/${svc}_run${i}.jsonl"
        fi
        docker compose run --rm "$svc"
        cp "results/${svc}_stats.json" "results/${svc}_run${i}_stats.json"
        if $CLASSIC_MODE; then
            if [[ ! -s "results/${svc}.jsonl" || ! -s "results/${svc}_stats.json" ]]; then
                echo "error: $svc run $i did not produce fresh non-empty JSONL and stats outputs" >&2
                exit 1
            fi
            cp "results/${svc}.jsonl" "results/${svc}_run${i}.jsonl"
        fi
    done
done

if $LOCAL; then
    docker compose stop mockserver
fi

if $CLASSIC_MODE; then
    expected_pages=50
    expected_items=$((expected_pages * ITEMS_PER_PAGE))
    python - "$RUNS" "$expected_pages" "$expected_items" "$CONCURRENCY" "$LOCAL" <<'PY'
import json
import math
import pathlib
import sys

runs, expected_pages, expected_items, expected_concurrency = map(int, sys.argv[1:5])
local = sys.argv[5] == "true"
required = (
    "framework", "elapsed_s", "items", "pages", "errors", "retries",
    "retry_exhausted", "peak_rss_kb", "concurrency", "versions",
)

def fail(message):
    raise SystemExit(f"error: {message}")

def finite_number(value, label):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        fail(f"{label} must be a finite number")
    try:
        finite = math.isfinite(value)
    except OverflowError:
        finite = False
    if not finite:
        fail(f"{label} must be a finite number")
    return value

def optional_metrics(stats, key, label):
    if key not in stats:
        return None
    values = stats[key]
    if not isinstance(values, dict):
        fail(f"{label} {key} must be an object when present")
    for metric, value in values.items():
        if not isinstance(metric, str) or not metric:
            fail(f"{label} {key} contains an invalid metric name")
        number = finite_number(value, f"{label} {key}.{metric}")
        if number < 0:
            fail(f"{label} {key}.{metric} must be non-negative")
        if key == "extraction_operations" and (not isinstance(value, int) or isinstance(value, bool)):
            fail(f"{label} extraction_operations.{metric} must be an integer")
    return values

for service in ("kumo", "scrapy", "colly"):
    baseline_versions = None
    optional_signatures = None
    for run in range(1, runs + 1):
        stats_path = pathlib.Path(f"results/{service}_run{run}_stats.json")
        jsonl_path = pathlib.Path(f"results/{service}_run{run}.jsonl")
        try:
            stats = json.loads(stats_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as error:
            fail(f"{service} run {run} stats are missing or invalid: {error}")
        if not isinstance(stats, dict) or any(key not in stats for key in required):
            fail(f"{service} run {run} stats do not match the required schema")
        if stats["framework"] != service:
            fail(f"{service} run {run} reports framework {stats['framework']!r}")
        elapsed = finite_number(stats["elapsed_s"], f"{service} run {run} elapsed_s")
        if elapsed <= 0:
            fail(f"{service} run {run} elapsed_s must be positive")
        for key, expected in (("pages", expected_pages), ("items", expected_items)):
            value = stats[key]
            if isinstance(value, bool) or not isinstance(value, int) or value != expected:
                fail(f"{service} run {run} {key}={value!r}, expected {expected}")
        for key in ("errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency"):
            value = stats[key]
            if isinstance(value, bool) or not isinstance(value, int) or value < 0:
                fail(f"{service} run {run} {key} must be a non-negative integer")
        if stats["errors"] != 0 or stats["retries"] != 0 or stats["retry_exhausted"] != 0:
            fail(f"{service} run {run} has non-zero error or retry counters")
        if stats["concurrency"] == 0:
            fail(f"{service} run {run} concurrency must be positive")
        if stats["concurrency"] != expected_concurrency:
            fail(f"{service} run {run} concurrency={stats['concurrency']}, expected {expected_concurrency}")
        versions = stats["versions"]
        if not isinstance(versions, dict) or not all(
            isinstance(versions.get(key), str) and versions[key]
            for key in ("language", "framework")
        ):
            fail(f"{service} run {run} versions do not match the required schema")
        if baseline_versions is None:
            baseline_versions = versions
        elif versions != baseline_versions:
            fail(f"{service} run {run} version metadata differs from earlier samples")

        timings = optional_metrics(stats, "timings", f"{service} run {run}")
        extraction_operations = optional_metrics(stats, "extraction_operations", f"{service} run {run}")
        signatures = {
            "timings": None if timings is None else tuple(sorted(timings)),
            "extraction_operations": None if extraction_operations is None else tuple(sorted(extraction_operations)),
        }
        if optional_signatures is None:
            optional_signatures = signatures
        elif signatures != optional_signatures:
            fail(f"{service} run {run} optional metric presence or schema differs from earlier samples")

        titles = []
        try:
            with jsonl_path.open(encoding="utf-8") as stream:
                for line_number, line in enumerate(stream, 1):
                    if not line.strip():
                        fail(f"{service} run {run} JSONL line {line_number} is blank")
                    try:
                        row = json.loads(line)
                    except json.JSONDecodeError as error:
                        fail(f"{service} run {run} JSONL line {line_number} is invalid: {error}")
                    if not isinstance(row, dict) or set(row) != {"title", "price"}:
                        fail(f"{service} run {run} JSONL line {line_number} has an invalid row schema")
                    if not all(isinstance(row[key], str) and row[key] for key in ("title", "price")):
                        fail(f"{service} run {run} JSONL line {line_number} has empty or non-string fields")
                    titles.append(row["title"])
        except OSError as error:
            fail(f"{service} run {run} JSONL is missing or unreadable: {error}")
        if len(titles) != expected_items:
            fail(f"{service} run {run} JSONL has {len(titles)} rows, expected {expected_items}")
        if local:
            expected_titles = {f"Book Title {item}" for item in range(1, expected_items + 1)}
            if len(set(titles)) != expected_items or set(titles) != expected_titles:
                fail(f"{service} run {run} local fixture contains duplicate titles")

print(f"Validated {runs * 3} classic benchmark samples: {expected_pages} pages, {expected_items} items each")
PY
fi

echo ""
echo "=== Benchmark Results (median of $RUNS runs) ==="

python - <<EOF
import json, math, os, statistics, tempfile

RUNS = $RUNS
EXPECTED_PAGES = $expected_pages
EXPECTED_ITEMS = $expected_items
EXPECTED_CONCURRENCY = $CONCURRENCY
LOCAL = "$LOCAL" == "true"
services = ["kumo", "scrapy", "colly"]
rows = []

def fail(message):
    raise SystemExit(f"error: {message}")

def finite_number(value, label):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        fail(f"{label} must be numeric")
    try:
        finite = math.isfinite(value)
    except OverflowError:
        finite = False
    if not finite:
        fail(f"{label} must be finite")
    return value

for name in services:
    elapsed_vals, rss_vals, item_vals, page_vals = [], [], [], []
    timing_vals = {}
    extraction_operation_vals = {}
    versions = {}
    concurrency = None
    optional_signatures = None
    for i in range(1, RUNS + 1):
        path = f"results/{name}_run{i}_stats.json"
        if not os.path.exists(path):
            fail(f"{name} run {i} stats are missing; expected exactly {RUNS} validated samples")
        with open(path) as f:
            s = json.load(f)
        required = ("framework", "elapsed_s", "items", "pages", "errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency", "versions")
        if not isinstance(s, dict) or any(key not in s for key in required):
            fail(f"{name} run {i} stats do not match the required schema")
        if s["framework"] != name:
            fail(f"{name} run {i} reports framework {s['framework']!r}")
        if any(
            isinstance(s[key], bool) or not isinstance(s[key], int) or s[key] != expected
            for key, expected in (("pages", EXPECTED_PAGES), ("items", EXPECTED_ITEMS))
        ):
            fail(f"{name} run {i} reported {s['pages']} pages and {s['items']} items; expected {EXPECTED_PAGES} and {EXPECTED_ITEMS}")
        for key in ("errors", "retries", "retry_exhausted", "peak_rss_kb", "concurrency"):
            if isinstance(s[key], bool) or not isinstance(s[key], int) or s[key] < 0:
                fail(f"{name} run {i} {key} must be a non-negative integer")
        if s["errors"] or s["retries"] or s["retry_exhausted"]:
            fail(f"{name} run {i} has non-zero error or retry counters")
        versions_in_sample = s["versions"]
        if not isinstance(versions_in_sample, dict) or not all(
            isinstance(versions_in_sample.get(key), str) and versions_in_sample[key]
            for key in ("language", "framework")
        ):
            fail(f"{name} run {i} versions do not match the required schema")
        elapsed = finite_number(s["elapsed_s"], f"{name} run {i} elapsed_s")
        if elapsed <= 0:
            fail(f"{name} run {i} elapsed_s must be positive")
        elapsed_vals.append(elapsed)
        rss_vals.append(s["peak_rss_kb"])
        item_vals.append(s["items"])
        page_vals.append(s["pages"])
        jsonl_path = f"results/{name}_run{i}.jsonl"
        titles = []
        try:
            with open(jsonl_path, encoding="utf-8") as stream:
                for line_number, line in enumerate(stream, 1):
                    if not line.strip():
                        fail(f"{name} run {i} JSONL line {line_number} is blank")
                    try:
                        row = json.loads(line)
                    except json.JSONDecodeError as error:
                        fail(f"{name} run {i} JSONL line {line_number} is invalid: {error}")
                    if not isinstance(row, dict) or set(row) != {"title", "price"}:
                        fail(f"{name} run {i} JSONL line {line_number} has an invalid row schema")
                    if not all(isinstance(row[key], str) and row[key] for key in ("title", "price")):
                        fail(f"{name} run {i} JSONL line {line_number} has empty or non-string fields")
                    titles.append(row["title"])
        except (OSError, UnicodeDecodeError) as error:
            fail(f"{name} run {i} JSONL is missing or unreadable: {error}")
        if len(titles) != EXPECTED_ITEMS:
            fail(f"{name} run {i} JSONL has {len(titles)} rows, expected {EXPECTED_ITEMS}")
        if LOCAL:
            expected_titles = {f"Book Title {item}" for item in range(1, EXPECTED_ITEMS + 1)}
            if len(set(titles)) != EXPECTED_ITEMS or set(titles) != expected_titles:
                fail(f"{name} run {i} local fixture titles are duplicated or incomplete")
        if s["concurrency"] != EXPECTED_CONCURRENCY:
            fail(f"{name} run {i} concurrency={s['concurrency']}, expected {EXPECTED_CONCURRENCY}")
        if concurrency is None:
            concurrency = s["concurrency"]
            versions = s["versions"]
        elif s["concurrency"] != concurrency or s["versions"] != versions:
            fail(f"{name} run {i} concurrency or version metadata differs from earlier samples")

        signatures = {}
        for field in ("timings", "extraction_operations"):
            values = s.get(field)
            if values is not None and not isinstance(values, dict):
                fail(f"{name} run {i} {field} must be an object when present")
            signatures[field] = None if values is None else tuple(sorted(values))
            for key, value in (values or {}).items():
                number = finite_number(value, f"{name} run {i} {field}.{key}")
                if number < 0:
                    fail(f"{name} run {i} {field}.{key} must be non-negative")
                if field == "extraction_operations" and (not isinstance(value, int) or isinstance(value, bool)):
                    fail(f"{name} run {i} {field}.{key} must be an integer")
                target = timing_vals if field == "timings" else extraction_operation_vals
                target.setdefault(key, []).append(number)
        if optional_signatures is None:
            optional_signatures = signatures
        elif signatures != optional_signatures:
            fail(f"{name} run {i} optional metric presence or schema differs from earlier samples")

    if len(elapsed_vals) != RUNS or len(rss_vals) != RUNS or len(item_vals) != RUNS or len(page_vals) != RUNS:
        fail(f"{name} aggregation did not receive exactly {RUNS} validated samples")

    elapsed = statistics.median(elapsed_vals)
    rss_kb  = statistics.median(rss_vals)
    items   = statistics.median(item_vals)
    pages   = statistics.median(page_vals)
    rps     = round(items / elapsed, 1)
    rss_mb  = round(rss_kb / 1024, 1)
    timings = {
        key: statistics.median(values)
        for key, values in timing_vals.items()
        if values
    }
    extraction_operations = {
        key: int(statistics.median(values))
        for key, values in extraction_operation_vals.items()
        if values
    }
    rows.append((
        name,
        int(items),
        int(pages),
        elapsed,
        rps,
        rss_mb,
        concurrency,
        versions,
        timings,
        extraction_operations,
    ))

print(f"{'Framework':<12} {'Items':>8} {'Pages':>8} {'Time (s)':>10} {'Items/s':>10} {'RSS (MB)':>10}")
print("-" * 64)
for name, items, pages, elapsed, rps, rss_mb, concurrency, versions, timings, extraction_operations in rows:
    print(f"{name:<12} {items:>8} {pages:>8} {elapsed:>10.2f} {rps:>10.1f} {rss_mb:>10.1f}")

print()
output = [
    {
        "framework": n,
        "items": i,
        "pages": p,
        "elapsed_s": e,
        "items_per_s": r,
        "peak_rss_mb": m,
        "concurrency": c,
        "versions": v,
        **({"timings": t} if t else {}),
        **({"extraction_operations": x} if x else {}),
    }
    for n, i, p, e, r, m, c, v, t, x in rows
]
suffix = "_local" if "$LOCAL" == "true" else ""
out_path = f"results/latest{suffix}.json"
fd, temporary_path = tempfile.mkstemp(prefix=f".{os.path.basename(out_path)}.", suffix=".tmp", dir=os.path.dirname(out_path))
try:
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump(output, f, indent=2)
        f.write("\n")
    os.replace(temporary_path, out_path)
except BaseException:
    try:
        os.unlink(temporary_path)
    except FileNotFoundError:
        pass
    raise
print(f"Results saved to {out_path}")
EOF
