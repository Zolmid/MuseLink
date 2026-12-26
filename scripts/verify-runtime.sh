#!/usr/bin/env bash
# Run from the repository root using the pinned Wrangler and worker-build.
set -euo pipefail
umask 077
root="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$root"
[[ $# -eq 0 ]] || { echo 'Usage: bash scripts/verify-runtime.sh' >&2; exit 2; }
mkdir -p dist
report="$(mktemp -d "$root/dist/runtime.XXXXXXXX")"
echo "Report: $report"
export MUSE_SAMPLE_DIR="$report"
test -f "$root/client/tests/local_cloudflare.rs"
tmp="$(mktemp -d "${TMPDIR:-/tmp}/muselink-latency.XXXXXXXX")"
dev_pid=""
stop_local() {
    if [[ -n "$dev_pid" ]]; then
        kill -TERM "$dev_pid" 2>/dev/null || true
        wait "$dev_pid" 2>/dev/null || true
        dev_pid=""
    fi
}
cleanup() {
    stop_local
    rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
unset CLOUDFLARE_API_TOKEN CLOUDFLARE_API_KEY CLOUDFLARE_ACCOUNT_ID CLOUDFLARE_EMAIL
unset CF_API_TOKEN CF_API_KEY CF_ACCOUNT_ID CF_EMAIL ADMIN_TOKEN LEGACY_FIXTURES
export WRANGLER_SEND_METRICS=false WRANGLER_LOG_PATH="$tmp/logs" CI=true WRANGLER_HIDE_BANNER=true
export PATH="$root/server/node_modules/.bin:$PATH"
[[ "$(wrangler --version)" == *"4.177.0"* ]] || { echo 'Expected Wrangler 4.177.0' >&2; exit 1; }
port=26783
origin="http://127.0.0.1:$port"
cp LICENSE "$tmp/"
for crate in auth server client; do
    mkdir -p "$tmp/$crate"
    cp -R "$crate/"{src,Cargo.toml,Cargo.lock} "$tmp/$crate/"
done
cp -R client/tests "$tmp/client/"
mkdir -p "$tmp/bootstrap"
cp -R bootstrap/templates "$tmp/bootstrap/"
cp -R server/migrations "$tmp/server/"
mkdir "$tmp/server/public"
cp server/public/{_headers,chat.svg,invitation.svg} "$tmp/server/public/"
sed '/^\[build\]$/,/^$/d' server/wrangler.toml > "$tmp/server/wrangler.toml"
printf '\ninclude!("scenarios/runtime_observation.rs");\n' >> "$tmp/client/tests/local_cloudflare.rs"
rustfmt --edition 2024 --check "$tmp/client/tests/scenarios/runtime_observation.rs"
[[ "$(worker-build --version)" == "0.10.0" ]]
cd "$tmp/server"
worker-build --release -- --locked > "$tmp/build.log" 2>&1
wrangler d1 migrations apply muselink --local --persist-to "$tmp/state" > "$tmp/d1.log"
admin="$(openssl rand -hex 32)"
printf 'ADMIN_TOKEN=%s\nLEGACY_FIXTURES=1\n' "$admin" > "$tmp/env"
start_local() {
    wrangler dev --local --ip 127.0.0.1 --port "$port" --inspector-port 26784 \
        --persist-to "$tmp/state" --env-file "$tmp/env" --no-show-interactive-dev-session > "$tmp/worker.log" 2>&1 &
    dev_pid=$!
    for attempt in {1..60}; do
        kill -0 "$dev_pid" || return 1
        if curl -q --noproxy '*' --silent --fail --max-time 2 "$origin/health" | jq -e '.status=="ok"' >/dev/null; then
            return 0
        fi
        sleep 1
    done
    return 1
}
start_local
MUSELINK_TEST_SERVER="$origin" MUSELINK_TEST_ADMIN="$admin" MUSE_TEST_RUN="$tmp" \
    cargo test --release --locked --manifest-path "$tmp/client/Cargo.toml" --test local_cloudflare \
    -- --ignored --exact measure_group_delivery_and_restart --nocapture > "$tmp/test.log" 2>&1 &
test_pid=$!
while kill -0 "$test_pid" 2>/dev/null; do
    if [[ -f "$tmp/restart" && ! -f "$tmp/worker_ready" ]]; then
        stop_local
        sleep 3
        start_local
        touch "$tmp/worker_ready"
    fi
    if [[ -f "$tmp/worker_ready" ]]; then sleep 2; else sleep 0.25; fi
done
if ! wait "$test_pid"; then
    grep -E '^error|^Error|^test result|timed out|panicked' "$tmp/test.log" | tail -12
    exit 1
fi
python3 - "$tmp" "$report" <<'PY'
import json, pathlib, sys
tmp, report=map(pathlib.Path, sys.argv[1:])
rows=[json.loads(s) for s in (report/'samples.jsonl').read_text().splitlines()]
warm=sorted(r['send_to_pull_us'] for r in rows if not r['after_restart'])
queue=sorted(r['server_to_queue_ms'] for r in rows)
logs=(tmp/'test.log').read_text().splitlines()
def count(pattern): return sum(pattern in s for s in logs if 'group=' in s)
if not ((tmp/'worker_ready').is_file() and len(rows)==41 and len(warm)==40 and count(' ready seq=')>=4):
    sys.exit('Incomplete restart or delivery sample')
result=dict(deliveries=len(rows),queued=sum(row['queued'] for row in rows),retries=sum(row['retried'] for row in rows),
    warm_send_to_pull_p50_us=warm[19],warm_send_to_pull_p95_us=warm[37],
    queue_max_ms=max(queue),queue_under_one_second=sum(n<1000 for n in queue),
    first_after_restart_send_to_pull_us=rows[20]['send_to_pull_us'],
    first_after_restart_to_queue_ms=rows[20]['server_to_queue_ms'],
    group_disconnect_logs=count('disconnected'),group_ready_logs=count(' ready seq='))
print(json.dumps(result))
(report/'summary.json').write_text(json.dumps(result,indent=2)+'\n')
PY
