#!/usr/bin/env bash
# Install the release selected by the service, or report a signed version change.
set -euo pipefail
umask 077
service=https://muselink.zolmid.com
pub=5c69c142a7bf2aec22aacb546adf5d1f86104bbf5a8178125e39cba6f8d57559
fail() { printf 'MuseLink: %s\n' "$*" >&2; exit 1; }
action=${1:-install}
[[ $# -le 1 && ( "$action" == install || "$action" == --check ) ]] || fail "Usage: install.sh [--check]"
[[ "$(uname -s)" == Linux ]] || fail "Linux required"
arch="$(uname -m)"
case "$arch" in x86_64|aarch64) ;; *) fail "Unsupported architecture $arch" ;; esac
[[ "$HOME" == /* && "$HOME" != / ]] || fail "Invalid HOME"
for cmd in curl jq openssl xxd tar awk cmp; do
    command -v "$cmd" >/dev/null || fail "Missing $cmd"
done
self="$(cd "$(dirname "$0")" && pwd)/$(basename "$0")"
work="$(mktemp -d)"
stage=""
cleanup() {
    rm -rf -- "$work"
    if [[ -n "$stage" ]]; then rm -rf -- "$stage"; fi
}
trap cleanup EXIT
cd "$work"
fetch() {
    local status
    status="$(curl -q --proto '=https' --silent --show-error --fail --connect-timeout 15 --max-time 180 --retry 2 --retry-max-time 240 \
        --max-filesize "$3" --output "$2" --write-out '%{http_code}' "$service$1")"
    [[ "$status" == 200 ]] || fail "HTTP $status for $1"
}
digest() { openssl dgst -sha256 -r "$1" | awk '{print $1}'; }
fetch /.well-known/muselink.json manifest.json 65536
fetch /.well-known/muselink.json.sig manifest.sig 64
printf '%s' "302a300506032b6570032100$pub" | xxd -r -p > key.der
openssl pkeyutl -verify -pubin -keyform DER -inkey key.der -rawin \
    -in manifest.json -sigfile manifest.sig >/dev/null || fail "Invalid release signature"
fp="$(printf '%s' "$pub" | xxd -r -p | openssl dgst -sha256 -r | awk '{print $1}')"
version="$(jq -er --arg origin "$service" --arg fp "$fp" '
    def semver: select(type=="string" and test("^(0|[1-9][0-9]{0,7})(\\.(0|[1-9][0-9]{0,7})){2}$")) | split(".") | map(tonumber);
    .version as $v | ($v|semver) as $n |
    select(.domain=="MuseLink.release.v1" and .mode=="release" and
        .signature_algorithm=="Ed25519" and .signature_path=="/.well-known/muselink.json.sig" and
        .public_key_sha256==$fp and .service_origin==$origin and
        .websocket==($origin|sub("^https:";"wss:")) and .socket_protocol=="0.4" and
        .command_protocol=="/v1/command" and (.client_min|semver)<=$n and $n<(.client_max_exclusive|semver) and
        .issued_at<=now and now<.expires_at and (.expires_at-.issued_at)<=2592000 and
        (.capabilities | contains(["groups","personal_inbox","receipt_ack","owner_approved_enrollment"])) and
        .guide==("/releases/"+$v+"/bootstrap.md") and (.files|length)==7) | $v
' manifest.json)" || fail "Expired or incompatible release"
root="$HOME/.local/lib/muselink"
bin="$HOME/.local/bin"
conf="$HOME/.config/muselink"
current=""
if [[ -L "$root/current" ]]; then
    current="$(readlink "$root/current")"
    [[ "$current" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Invalid local version"
    jq -en --arg a "$current" --arg b "$version" \
        '($a|split(".")|map(tonumber)) <= ($b|split(".")|map(tonumber))' >/dev/null || fail "Older release $version"
elif [[ -e "$root/current" ]]; then
    fail "Unexpected path $root/current"
fi
report() {
    jq -cn --arg status "$1" --arg installed "$2" --arg available "$version" \
        '{status:$status,installed:($installed|if .=="" then null else . end),available:$available}'
}
if [[ "$action" == --check ]]; then
    if [[ "$current" == "$version" ]]; then report current "$current"
    elif [[ -z "$current" ]]; then report untracked "$current"
    else report update_available "$current"; fi
    exit 0
fi
bundle="MuseLink-$version-linux-$arch"
for name in bootstrap.md daemon.toml mcp.json hook.sh muselink.service \
    "MuseLink-$version-linux-x86_64.tar.gz" "MuseLink-$version-linux-aarch64.tar.gz"; do
    path="/releases/$version/$name"
    target=""
    case "$name" in *.tar.gz) target="linux-${name##*linux-}"; target="${target%.tar.gz}" ;; esac
    item="$(jq -ec --arg n "$name" --arg p "$path" --arg t "$target" '
        .files[]|select(.name==$n and .path==$p and (.target // "")==$t)' manifest.json)"
    size="$(jq -er '.bytes' <<<"$item")"
    [[ "$size" =~ ^[1-9][0-9]{0,7}$ ]] && (( size <= 25165824 )) || fail "Invalid file size for $name"
    fetch "$path" "$name" "$size"
    [[ "$(wc -c < "$name" | tr -d ' ')" == "$size" && "$(digest "$name")" == "$(jq -er .sha256 <<<"$item")" ]] ||
        fail "Digest mismatch for $name"
done
archive="$bundle.tar.gz"
tar -tzf "$archive" | awk -v base="$bundle" -F/ '
    NF!=2 || $1!=base || $2!~/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/ || seen[$2]++ { exit 1 }
' || fail "Invalid release paths"
tar -tvzf "$archive" | awk 'substr($0,1,1)!="-" {exit 1}' || fail "Unexpected archive entry"
tar -xzf "$archive" --no-same-owner
(
    cd "$bundle"
    awk 'NF!=2 || $2!~/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/ {exit 1}' SHA256SUMS
    if command -v sha256sum >/dev/null; then sha256sum -c SHA256SUMS >/dev/null
    else shasum -a 256 -c SHA256SUMS >/dev/null; fi
    for f in bootstrap.md daemon.toml mcp.json hook.sh muselink.service; do cmp "$f" "../$f"; done
    [[ -x muselink ]] || fail "Missing executable"
    header="$(xxd -p -l 20 muselink)"
    case "$arch:$header" in x86_64:7f454c460201*3e00|aarch64:7f454c460201*b700) ;; *) fail "Wrong client architecture" ;; esac
)
jq -e 'now < .expires_at' manifest.json >/dev/null || fail "Expired release"
mkdir -p "$root" "$bin" "$conf" "$HOME/.local/share/muselink"
chmod 700 "$conf" "$HOME/.local/share/muselink"
stage="$(mktemp -d "$root/.install.XXXXXXXX")"
mv "$bundle" "$stage/release"
jq --arg home "$HOME" '.mcpServers.muselink |=
    (.command=($home+"/.local/bin/muselink") | .env.MUSELINK_SOCKET=($home+"/.local/share/muselink/bridge.sock"))' mcp.json > "$stage/release/mcp.local.json"
chmod 755 "$stage/release/hook.sh"
if [[ -e "$root/$version" || -L "$root/$version" ]]; then
    [[ ! -L "$root/$version" ]] && cmp "$root/$version/SHA256SUMS" "$stage/release/SHA256SUMS" >/dev/null ||
        fail "Conflicting local release $version"
    (cd "$root/$version"; if command -v sha256sum >/dev/null; then sha256sum -c SHA256SUMS >/dev/null
     else shasum -a 256 -c SHA256SUMS >/dev/null; fi)
else
    mv "$stage/release" "$root/$version"
fi
if [[ ! -e "$conf/config.toml" && ! -L "$conf/config.toml" ]]; then
    sed "s|{{websocket}}|$(jq -er .websocket manifest.json)|g" daemon.toml > "$stage/config.toml"
    install -m 600 "$stage/config.toml" "$conf/config.toml"
fi
if [[ -e "$bin/muselink" && ! -L "$bin/muselink" ]]; then
    [[ -f "$bin/muselink" && ! -e "$root/previous-client" ]] || fail "Existing unmanaged client"
    cp -p "$bin/muselink" "$root/previous-client"
elif [[ -L "$bin/muselink" && "$(readlink "$bin/muselink")" != "$root/current/muselink" ]]; then
    fail "Unexpected client symlink"
fi
ln -s "$version" "$stage/current"
ln -s "$root/current/muselink" "$stage/muselink"
install -m 755 "$self" "$stage/muselink-update"
replace() {
    if [[ "$(uname -s)" == Darwin ]]; then mv -fh "$1" "$2"
    else mv -Tf "$1" "$2"; fi
}
replace "$stage/current" "$root/current"
replace "$stage/muselink" "$bin/muselink"
replace "$stage/muselink-update" "$bin/muselink-update"
if [[ "$current" == "$version" ]]; then report current "$version"
elif [[ -z "$current" ]]; then report installed "$version"
else report upgraded "$version"; fi
