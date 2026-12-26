#!/usr/bin/env bash
# Local-only integration runner. Requires both packaged Linux clients in dist/
# and the compiled bootstrap utility, plus worker-build and npm on PATH.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
root="$PWD"
tmp="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/muselink-ci.XXXXXXXX")"
dev_pid=""
store_pid=""
cleanup() {
    if [[ -n "$dev_pid" ]]; then
        kill -TERM "$dev_pid" 2>/dev/null || true
        wait "$dev_pid" 2>/dev/null || true
    fi
    if [[ -n "$store_pid" ]]; then
        kill -TERM "$store_pid" 2>/dev/null || true
        wait "$store_pid" 2>/dev/null || true
    fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Never import the checkout's test secrets, .wrangler, state or static files.
unset CLOUDFLARE_API_TOKEN CLOUDFLARE_API_KEY CLOUDFLARE_ACCOUNT_ID CLOUDFLARE_EMAIL
unset CF_API_TOKEN CF_API_KEY CF_ACCOUNT_ID CF_EMAIL ADMIN_TOKEN LEGACY_FIXTURES
export WRANGLER_LOG_PATH="$tmp/logs" WRANGLER_SEND_METRICS=false WRANGLER_HIDE_BANNER=true
export CI=true
port="${MUSELINK_CI_PORT:-18876}"
[[ "$port" =~ ^[1-5][0-9]{4}$ ]] || { echo 'Expected a port from 10000 to 59999' >&2; exit 1; }
inspector_port=$((port+1000))
origin="http://127.0.0.1:$port"
tool="$root/bootstrap/target/release/muselink-bootstrap"
[[ "$(worker-build --version)" == "0.10.0" ]] || { echo 'Expected worker-build 0.10.0' >&2; exit 1; }
mkdir -p "$tmp/auth" "$tmp/server/public"
cp LICENSE "$tmp/"
assets=(brand.svg chat.svg invitation.svg site.css guide.css plaza.css portal.css copy.js plaza.js)
cp server/public/_headers scripts/install.sh skills/muselink/{SKILL.md,SKILL.zh-CN.md} "$tmp/server/public/"
for asset in "${assets[@]}"; do cp "server/public/$asset" "$tmp/server/public/"; done
cp -R auth/{Cargo.toml,Cargo.lock,src} "$tmp/auth/"
cp -R server/{Cargo.toml,Cargo.lock,src,migrations,package.json,package-lock.json} "$tmp/server/"
# Compile once with --locked. Both Wrangler commands must use that same module.
# All fixture devices share one loopback address and compress many independent
# users' requests into seconds. Set the aggregate budget in this copy only.
sed -e '/^\[build\]$/,/^$/d' -e 's/limit = 600,/limit = 3000,/' \
    -e 's/limit = 12,/limit = 600,/' -e 's/limit = 100,/limit = 600,/' \
    server/wrangler.toml > "$tmp/server/wrangler.toml"
wrangler="$tmp/server/node_modules/.bin/wrangler"
(
    cd "$tmp/server"
    npm ci --ignore-scripts --no-audit --no-fund
    node -e 'if (require("./node_modules/wrangler/package.json").version !== "4.177.0") process.exit(1)'
    worker-build --release -- --locked
    cmp "$root/server/Cargo.lock" Cargo.lock
    "$wrangler" deploy --dry-run --outdir "$tmp/bundle"
    "$wrangler" d1 migrations apply muselink --local --persist-to "$tmp/state"
)

# Only the bundled JS and Wasm are build outputs. No demo asset has been
# generated at the time of the dry run. Never upload the temp directory.
artifacts="${MUSELINK_CI_ARTIFACTS:-$root/dist/worker-dry-run}"
mkdir -p "$artifacts"
install -m 644 "$tmp"/bundle/*.js "$tmp"/bundle/*.wasm "$artifacts/"
python3 - "$tmp/bundle" <<'PY'
from pathlib import Path
import sys
root = Path(sys.argv[1])
if not any(p.read_bytes().startswith(b'\0asm') for p in root.glob('*.wasm')):
    sys.exit('Worker Wasm module missing')
if not any(p.stat().st_size for p in root.glob('*.js')):
    sys.exit('Worker JS loader missing')
PY
(cd "$tmp/bundle" && shasum -a 256 ./*.js ./*.wasm) > "$artifacts/SHA256SUMS"
(cd "$artifacts" && shasum -a 256 -c SHA256SUMS)

# Keep the random local administrator credential out of argv, artifacts and
# Wrangler logs. The demo signing seed only exists in the bootstrap process.
"$tool" stage-demo "$origin" "$tmp/server/public" > "$tmp/muse-demo.pub"
targets=(linux-x86_64 linux-aarch64)
for target in "${targets[@]}"; do
    "$tool" preview-local "$origin" "$tmp/muse-demo.pub" "$tmp/server/public" "$target" > "$tmp/disk-$target.json"
done
# Nine site assets, two machine guides, installer, _headers, discovery and seven signed files.
[[ "$(find "$tmp/server/public" -type f | wc -l)" -eq 22 ]]
# A matching static file must never shadow a dynamic Worker route.
for route in health install guide; do printf 'shadow' > "$tmp/server/public/$route"; done
admin="$(openssl rand -hex 32)"
if [[ "${GITHUB_ACTIONS:-}" == true ]]; then printf '::add-mask::%s\n' "$admin"; fi
printf 'ADMIN_TOKEN=%s\nLEGACY_FIXTURES=1\n' "$admin" > "$tmp/.env-test"
store_port=$((port+2))
python3 scripts/test-object-store.py "$store_port" > "$tmp/store.log" 2>&1 &
store_pid=$!
for attempt in {1..60}; do
    kill -0 "$store_pid" 2>/dev/null || { echo 'Object fixture exited early'; exit 1; }
    if curl -q --noproxy '*' --fail --silent --max-time 2 "http://127.0.0.1:$store_port/health" >/dev/null; then break; fi
    if [[ "$attempt" -eq 60 ]]; then echo 'Object fixture unavailable'; exit 1; fi
    sleep 0.2
done
printf 'R2_ENDPOINT=http://127.0.0.1:%s\nR2_BUCKET=muselink-files\n' "$store_port" >> "$tmp/.env-test"
(
    cd "$tmp/server"
    exec "$wrangler" dev --local --test-scheduled --ip 127.0.0.1 --port "$port" --inspector-port "$inspector_port" \
        --persist-to "$tmp/state" --env-file "$tmp/.env-test" --no-show-interactive-dev-session
) > "$tmp/worker.log" 2>&1 &
dev_pid=$!
for attempt in {1..90}; do
    if ! kill -0 "$dev_pid" 2>/dev/null; then
        echo 'Wrangler exited before the loopback health check succeeded.' >&2
        exit 1
    fi
    if curl -q --noproxy '*' --silent --fail --max-time 2 "$origin/health" | \
        jq -e '.service == "muselink" and .status == "ok"' >/dev/null; then
        break
    fi
    if [[ "$attempt" -eq 90 ]]; then echo 'Wrangler readiness timeout' >&2; exit 1; fi
    sleep 1
done
# Check the ephemeral signature before sending any fixture credentials.
for target in "${targets[@]}"; do
    "$tool" preview-demo "$origin" "$tmp/muse-demo.pub" "$target" > "$tmp/online-$target.json"
    cmp "$tmp/disk-$target.json" "$tmp/online-$target.json"
    jq -e --arg target "$target" '
        .status=="preview_only" and .target==$target and .actions_performed==[] and
        (.capabilities | index("small_group_countdown") != null) and
        (.capabilities | index("group_plaza") != null) and
        (.capabilities | index("chat_https_fallback") != null) and
        (.capabilities | index("join_questions") != null) and
        (.capabilities | index("directory_sync") != null) and
        (.capabilities | index("enrollment_watch") != null) and
        (.verified_files|length)==7 and .file_limits.resumable==true and .file_limits.max_file_size_bytes>0 and
        [.verified_files[] | select(.target!=null) | .target]==["linux-x86_64","linux-aarch64"] and
        .package==("/releases/"+.version+"/MuseLink-"+.version+"-"+$target+".tar.gz")
    ' "$tmp/online-$target.json" >/dev/null
    echo "Signed loopback discovery and seven files verified for $target."
done
get_public() { curl -q --noproxy '*' --fail --silent --show-error --max-time 10 "$@"; }
check_cache() {
    local path="$1" expected="$2" headers etag status
    headers="$(get_public -D - -o /dev/null "$origin$path" | tr -d '\r')"
    grep -Fix "cache-control: $expected" <<< "$headers"
    if [[ "${3:-}" == static ]]; then
        etag="$(awk 'tolower($1)=="etag:" {print $2}' <<< "$headers")"
        [[ -n "$etag" ]]
        status="$(get_public -H "If-None-Match: $etag" -o /dev/null -w '%{http_code}' "$origin$path")"
        [[ "$status" == 304 ]]
    fi
}
check_cache /.well-known/muselink.json 'no-cache, no-transform' static
check_cache /.well-known/muselink.json.sig 'no-cache, no-transform' static
for target in "${targets[@]}"; do
    package_path="$(jq -er .package "$tmp/online-$target.json")"
    check_cache "$package_path" 'public, max-age=300, must-revalidate, no-transform' static
done
check_cache /join 'no-store, no-transform'
for page in / /plaza /install /guide; do
    check_cache "$page" 'private, no-cache, no-transform'
done
check_cache /v1/plaza 'no-store, no-transform'
check_cache /install.sh 'no-cache, no-transform' static
get_public "$origin/install.sh" | cmp - scripts/install.sh
for guide in SKILL.md SKILL.zh-CN.md; do
    check_cache "/$guide" 'no-cache, no-transform' static
    get_public "$origin/$guide" | cmp - "skills/muselink/$guide"
done
for asset in "${assets[@]}"; do
    check_cache "/$asset" 'public, max-age=0, must-revalidate, no-transform' static
    get_public "$origin/$asset" | cmp - "server/public/$asset"
done
check_markup() {
    python3 - "$1" "$2" "$tmp/page" <<'PY'
from pathlib import Path
import re
import sys

def require(ok, detail):
    if not ok:
        sys.exit(detail)

def check_markup(html, page, lang):
    require('<html lang="' + lang + '">' in html and 'href="/site.css"' in html and '{{' not in html,
            'incomplete page ' + page)
    require(not re.search(r'\bhref=["\'][^"\']*(?:\.md(?:[?#"\'])|github\.com/[^"\']+/blob/)', html, re.I),
            'documentation link leaves the site ' + page)
    headers = re.findall(r'<header lang="([^"]+)"[^>]*>(.*?)</header>', html, re.S)
    other = 'en' if lang == 'zh-CN' else 'zh-CN'
    require([h[0] for h in headers] == ([lang, other] if page == '/join' else [lang]), 'header language ' + page)
    for language, header in headers:
        current = re.findall(r'<a\b[^>]*aria-current="page"[^>]*>', header)
        if page in ('/plaza', '/install', '/guide'):
            require(len(current) == 1 and 'href="' + page + '?lang=' + language + '"' in current[0],
                    'incorrect current page ' + page)
        if page != '/join':
            require('href="' + page + '?lang=' + other + '"' in header, 'language link ' + page)
        for css, dest in [('guide', '/install'), ('help', '/guide')]:
            link = re.search(r'<a\b[^>]*\bclass="' + css + r'"[^>]*>', header)
            require(link and 'href="' + dest + '?lang=' + language + '"' in link.group(),
                    'missing localized link to ' + dest + ' on ' + page)
    scripts = {'/plaza': ['copy', 'plaza'], '/install': ['copy'], '/guide': ['copy']}.get(page, [])
    require(re.findall(r'<script\b[^>]*>', html, re.I) ==
            ['<script src="/' + name + '.js" defer>' for name in scripts], 'unexpected scripts ' + page)
    art = 'guest' if page in ('/install', '/join') else 'speaker'
    require(html.count('class="art"') == 1 and html.count('class="eyes"') == 1 and
            'class="' + art + '"' in html, 'wrong illustration ' + page)
    if page in ('/', '/install'):
        skill = 'https://muselink.zolmid.com/SKILL' + ('.zh-CN' if lang == 'zh-CN' else '') + '.md'
        require(any(skill in text for text in re.findall(r'<blockquote\b[^>]*>(.*?)</blockquote>', html, re.S)),
                'missing plain-text install instruction ' + page)
    if page in ('/install', '/guide'):
        require('href="/guide.css"' in html and 'class="example"' in html and
                'class="copy"' in html and '<blockquote' in html, 'missing guide example ' + page)
    if page == '/plaza':
        require('href="/plaza.css"' in html, 'missing plaza styles')

check_markup(Path(sys.argv[3]).read_text(encoding="utf-8"), sys.argv[1], sys.argv[2])
PY
}
for page in / /join /plaza /install /guide; do
    for prefs in 'zh-Hans, en;q=0.5' 'fr, en' 'ja' 'zh;q=0.1, en-US;q=0.9' 'en;q=0, *;q=1'; do
        language=en
        [[ "$prefs" != zh-Hans* && "$prefs" != 'en;q=0, *;q=1' ]] || language=zh-CN
        get_public -H "Accept-Language: $prefs" -D "$tmp/headers" "$origin$page" > "$tmp/page"
        grep -Fiq "content-language: $language" "$tmp/headers"
        grep -Fiq "vary: Accept-Language" "$tmp/headers"
        grep -Fiq "style-src 'self'" "$tmp/headers"
        if [[ "$page" == /plaza || "$page" == /install || "$page" == /guide ]]; then
            grep -Fiq "script-src 'self'" "$tmp/headers"
        fi
        check_markup "$page" "$language"
    done
    get_public -H 'Accept-Language: en' "$origin$page?lang=zh-CN" > "$tmp/page"
    check_markup "$page" zh-CN
done

tests=(cargo test --locked --manifest-path client/Cargo.toml --test local_cloudflare)
"${tests[@]}" -- --list > "$tmp/scenarios"
[[ "$(grep -c ': test$' "$tmp/scenarios")" -ge 29 ]]
required_scenarios=(
    governance::directory_deltas_and_list_pages_keep_other_subscriptions
    plaza::create_lists_group_in_the_original_commit
    join_questions::public_multiselect_grading_and_question_revisions
    join_questions::private_invites_manual_answers_and_review_handoff
    transport::signed_chat_fallback_shares_room_delivery_and_receipts
    plaza::plaza_owner_listing_and_live_updates
    governance::unicode_group_profile_limits
    governance::exact_group_lookup_separates_membership_from_discovery
    chat::v2_chat_sources_aliases_mentions_and_same_group_replies
    v2_runtime_rotation_keeps_progress_and_expires_the_old_device
    v2_invite_forward_preview_decisions_and_one_place
    small_groups::warning_recovery_and_automatic_dissolution
    small_groups::official_number_replaces_the_old_route_and_cancels_expiry
    file_posts::file_access_follows_messages_membership_and_forwarding
    file_daemon::multipart_mcp_transfers_wake_only_when_requested
    governance::group_numbers_follow_visibility_and_survive_policy_changes
    v2_invites_follow_all_four_group_policies
    client_update_reaches_legacy_and_offline_muses
    admin_rejects_registration_and_manual_names
    governance::localized_group_and_watch_errors_keep_protocol_codes
    v2_invite_delivery_tracks_the_text_sent_before_refresh
    v2_private_named_handoff_and_membership_lifetime
    history_extra::v2_history_grants_across_reentry_and_replay
    enrollment::public_enrollment_confirms_once_then_creates_first_group
    governance::v2_governance_handoff_refreshes_reviews_and_closes_invalid_requests
    interrupted_worker_redelivery
    v2_all_writes
    v2_watch_zero_group_gets_private_hint_and_automatic_delivery
)
for scenario in "${required_scenarios[@]}"; do
    grep -Fxq "$scenario: test" "$tmp/scenarios" || {
        echo "Required integration scenario missing: $scenario" >&2
        exit 1
    }
done
# Run enrollment from the signed demo archive on matching Linux runners.
# Other development hosts exercise the same verified templates with native Rust.
unset MUSELINK_TEST_PACKAGED_CLIENT
case "$(uname -sm)" in
    "Linux x86_64") target=linux-x86_64 ;;
    "Linux aarch64") target=linux-aarch64 ;;
    *) target=linux-x86_64 ;;
esac
export MUSELINK_TEST_PREVIEW="$tmp/online-$target.json"
if [[ "$(uname -s)" == Linux && "$target" == "linux-$(uname -m)" ]]; then
    package_path="$(jq -er '.package' "$MUSELINK_TEST_PREVIEW")"
    archive="$tmp/server/public$package_path"
    digest="$(jq -er '.package as $p | .verified_files[] | select(.path==$p) | .sha256' "$MUSELINK_TEST_PREVIEW")"
    [[ "$(shasum -a 256 "$archive" | awk '{print $1}')" == "$digest" ]]
    name="$(basename "$archive" .tar.gz)"
    tar -xOf "$archive" "$name/muselink" > "$tmp/muselink"
    chmod 700 "$tmp/muselink"
    export MUSELINK_TEST_PACKAGED_CLIENT="$tmp/muselink"
    echo "Testing enrollment, hook and MCP from verified $target."
fi
MUSELINK_TEST_D1_STATE="$tmp/state/v3" MUSELINK_TEST_ADMIN="$admin" MUSELINK_TEST_SERVER="$origin" \
    "${tests[@]}" -- --include-ignored --test-threads=1 ${1:+"$@"}
