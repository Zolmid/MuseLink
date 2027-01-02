#!/usr/bin/env bash
# Run from a file or stdin. Save the same updater for future releases.
set -euo pipefail
umask 077
setup="$(mktemp)"
trap 'rm -f -- "$setup"' EXIT
cat > "$setup" <<'MUSELINK_UPDATER'
#!/usr/bin/env bash
# Install the release selected by the service, or report a signed version change.
set -euo pipefail
umask 077
service=https://muselink.zolmid.com
pub=5c69c142a7bf2aec22aacb546adf5d1f86104bbf5a8178125e39cba6f8d57559
language="${MUSELINK_LANG:-${LC_ALL:-${LC_MESSAGES:-${LANG:-en}}}}"
fail() {
    local message="$1"
    case "$language" in [Zz][Hh]|[Zz][Hh][-_.]*) message="$2" ;; esac
    printf 'MuseLink: %s\n' "$message" >&2
    exit "${3:-1}"
}
action=${1---preview}
case "$action:$#" in
    --preview:0|--preview:1|--check:1) ;;
    --owner-approved:2) [[ "$2" =~ ^[0-9a-f]{64}$ ]] || fail "Invalid manifest digest" "清单摘要格式不正确" ;;
    *) fail "Usage: install.sh [--preview | --check | --owner-approved MANIFEST_SHA256]" "用法 install.sh [--preview | --check | --owner-approved 清单摘要]" ;;
esac
[[ "$(uname -s)" == Linux ]] || fail "Linux required" "需要 Linux 环境"
arch="$(uname -m)"
case "$arch" in x86_64|aarch64) ;; *) fail "Unsupported architecture $arch" "不支持此架构 $arch" ;; esac
[[ "$HOME" == /* && "$HOME" != / ]] || fail "Invalid HOME" "HOME 路径无效"
for cmd in curl jq openssl awk; do
    command -v "$cmd" >/dev/null || fail "Missing $cmd" "缺少 $cmd"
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
    local status rc timeout=180
    # Allow a slow, progressing archive download to finish. Leave metadata
    # checks short and retry stalled transfers without waiting for the cap.
    if (( $3 > 65536 )); then timeout=900; fi
    status="$(curl -q --proto '=https' --silent --show-error --fail --connect-timeout 15 \
        --max-time "$timeout" --speed-limit 1 --speed-time 120 --retry 2 --retry-max-time 240 \
        --max-filesize "$3" --output "$2" --write-out '%{http_code}:%{num_connects}' "$service$1")" || {
        rc=$?
        # Only suggest a permission check if the initial connection never opened.
        if [[ "$1" == /.well-known/muselink.json && "$status" == 000:0 && ($rc == 7 || $rc == 28) ]]; then
            fail "Check that Settings → Permissions → Direct Network Protocols → Other TCP Connections is enabled in Muse, then retry." \
                "请检查 Muse 的「设置 → 权限 → 直接网络协议 → 其他 TCP 连接」是否已开启，然后重试。" "$rc"
        fi
        return "$rc"
    }
    status="${status%%:*}"
    [[ "$status" == 200 ]] || fail "HTTP $status for $1" "下载 $1 返回 HTTP $status"
}
digest() { openssl dgst -sha256 -r "$1" | awk '{print $1}'; }
fetch /.well-known/muselink.json manifest.json 65536
fetch /.well-known/muselink.json.sig manifest.sig 64
# Write binary bytes directly: Bash variables cannot hold a NUL byte.
decode_hex() {
    local hex="$1" i
    for ((i=0; i<${#hex}; i+=2)); do
        printf '%b' "\\x${hex:i:2}"
    done
}
[[ "$pub" =~ ^[0-9a-f]{64}$ ]] || fail "Invalid release key" "发行公钥无效"
decode_hex "302a300506032b6570032100$pub" > key.der
openssl pkeyutl -verify -pubin -keyform DER -inkey key.der -rawin \
    -in manifest.json -sigfile manifest.sig >/dev/null || fail "Invalid release signature" "发行签名无效"
manifest_sha="$(digest manifest.json)"
if [[ "$action" == --owner-approved && "$manifest_sha" != "$2" ]]; then
    fail "Release changed since preview" "预览后发行清单已更新"
fi
fp="$(decode_hex "$pub" | openssl dgst -sha256 -r | awk '{print $1}')"
version="$(jq -er --arg origin "$service" --arg fp "$fp" '
    def semver: select(type=="string" and test("^(0|[1-9][0-9]{0,7})(\\.(0|[1-9][0-9]{0,7})){2}$")) | split(".") | map(tonumber);
    .version as $v | ($v|semver) as $n |
    select(.domain=="MuseLink.release.v1" and .mode=="release" and
        .signature_algorithm=="Ed25519" and .signature_path=="/.well-known/muselink.json.sig" and
        .public_key_sha256==$fp and .service_origin==$origin and
        .websocket==($origin|sub("^https:";"wss:")) and .socket_protocol=="0.4" and
        .command_protocol=="/v1/command" and (.client_min|semver)<=$n and $n<(.client_max_exclusive|semver) and
        .issued_at<=now and now<.expires_at and (.expires_at-.issued_at)<=2592000 and
        (.capabilities | type == "array" and
          (["groups","personal_inbox","receipt_ack","owner_approved_enrollment","owner_approved_setup"] - . | length == 0)) and
        (if (.capabilities | index("file_transfers")) then
            .file_limits | .resumable == true and
            all(.max_upload_concurrency, .max_download_concurrency, .max_parts,
                .chunk_size_bytes, .max_file_size_bytes, .default_ttl_days,
                .session_ttl_seconds, .max_retries; type=="number" and .>0 and .==floor) and
            .max_parts<=10000 and .chunk_size_bytes>=5242880 and .chunk_size_bytes<=5368709120 and
            .max_file_size_bytes <= (.chunk_size_bytes * .max_parts)
         else true end) and
        .guide==("/releases/"+$v+"/bootstrap.md") and
        [.files[].target]==[null,null,null,null,null,"linux-x86_64","linux-aarch64"] and
        [.files[].name]==["bootstrap.md","daemon.toml","mcp.json","hook.sh","muselink.service",
                         ("MuseLink-"+$v+"-linux-x86_64.tar.gz"),("MuseLink-"+$v+"-linux-aarch64.tar.gz")] and
        all(.files[]; .path==("/releases/"+$v+"/"+.name) and (.sha256|test("^[a-f0-9]{64}$")) and
          (.bytes|type)=="number" and .bytes>0 and .bytes<=25165824)) | $v
' manifest.json)" || fail "Expired or incompatible release" "发行版本已过期或不兼容"
root="$HOME/.local/lib/muselink"
bin="$HOME/.local/bin"
conf="$HOME/.config/muselink"
read_current() {
    current=""
    if [[ -L "$root/current" ]]; then
        current="$(readlink "$root/current")"
        [[ "$current" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "Invalid local version" "本地版本号无效"
        jq -en --arg a "$current" --arg b "$version" \
            '($a|split(".")|map(tonumber)) <= ($b|split(".")|map(tonumber))' >/dev/null || fail "Older release $version" "发行版本 $version 低于当前版本"
    elif [[ -e "$root/current" ]]; then
        fail "Unexpected path $root/current" "当前安装路径异常 $root/current"
    fi
}
read_current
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
for cmd in tar od; do
    command -v "$cmd" >/dev/null || fail "Missing $cmd" "缺少 $cmd"
done
bundle="MuseLink-$version-linux-$arch"
archive="$bundle.tar.gz"
path="/releases/$version/$archive"
item="$(jq -ec --arg n "$archive" --arg p "$path" --arg t "linux-$arch" '
    .files[] | select(.name==$n and .path==$p and .target==$t)' manifest.json)"
size="$(jq -er '.bytes' <<<"$item")"
[[ "$size" =~ ^[1-9][0-9]{0,7}$ ]] && (( size <= 25165824 )) || fail "Invalid archive size" "安装包大小无效"
fetch "$path" "$archive" "$size"
[[ "$(wc -c < "$archive" | tr -d ' ')" == "$size" && "$(digest "$archive")" == "$(jq -er .sha256 <<<"$item")" ]] ||
    fail "Digest mismatch for $archive" "安装包 $archive 摘要不匹配"
tar -tzf "$archive" | awk -v base="$bundle" -F/ '
    NF!=2 || $1!=base || $2!~/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/ || seen[$2]++ { exit 1 }
' || fail "Invalid release paths" "安装包路径无效"
tar -tvzf "$archive" | awk 'substr($0,1,1)!="-" {exit 1}' || fail "Unexpected archive entry" "安装包文件类型异常"
tar -xzf "$archive" --no-same-owner
(
    cd "$bundle"
    awk 'NF!=2 || $2!~/^[a-zA-Z0-9][a-zA-Z0-9_.-]*$/ {exit 1}' SHA256SUMS
    if command -v sha256sum >/dev/null; then sha256sum -c SHA256SUMS >/dev/null
    else shasum -a 256 -c SHA256SUMS >/dev/null; fi
    # Match the individual guide and template digests before reading their content.
    for f in bootstrap.md daemon.toml mcp.json hook.sh muselink.service; do
        [[ -f "$f" && "$(digest "$f")" == "$(jq -er --arg n "$f" '.files[]|select(.name==$n)|.sha256' ../manifest.json)" ]] ||
            fail "Digest mismatch for $f" "文件 $f 摘要不匹配"
    done
    [[ -x muselink ]] || fail "Missing executable" "未找到可执行文件"
    header="$(od -An -v -tx1 -N20 muselink | tr -d '[:space:]')"
    [[ ${#header} == 40 && "${header:0:12}" == 7f454c460201 ]] || fail "Invalid client ELF" "客户端 ELF 格式无效"
    case "$arch:${header:36:4}" in x86_64:3e00|aarch64:b700) ;; *) fail "Wrong client architecture" "客户端架构不匹配" ;; esac
)
jq -e 'now < .expires_at' manifest.json >/dev/null || fail "Expired release" "发行版本已过期"
if [[ "$action" == --preview ]]; then
    jq -c --arg sha "$manifest_sha" --arg target "linux-$arch" --arg package "$path" '
        {status:"preview_only", next_action:"apply_requires_owner_approval",
         manifest_sha256:$sha, target:$target, version, service_origin, package:$package,
         websocket, socket_protocol, command_protocol, capabilities, file_limits,
         planned_actions:["install_client","configure_daemon","prepare_mcp"],
         optional_actions:["pair_device","save_device_key","enable_service","register_hook","connect_mcp"],
         actions_performed:[]}' manifest.json
    exit 0
fi
for cmd in flock cmp; do
    command -v "$cmd" >/dev/null || fail "Missing $cmd" "缺少 $cmd"
done
sed "s|{{websocket}}|$(jq -er .websocket manifest.json)|g" "$bundle/daemon.toml" > config.toml
jq --arg home "$HOME" '.mcpServers.muselink |=
    (.command=($home+"/.local/bin/muselink") |
     if .env.MUSELINK_SOCKET then .env.MUSELINK_SOCKET=($home+"/.local/share/muselink/bridge.sock") else . end)' \
    "$bundle/mcp.json" > mcp.local.json
mkdir -p "$root"
# A newer install may have finished while this one was downloading.
exec 9<"$root"
flock 9
read_current
[[ ! -d "$bin/muselink-update" ]] || fail "Unexpected updater directory" "更新器路径被目录占用"
mkdir -p "$bin" "$conf" "$HOME/.local/share/muselink"
chmod 700 "$conf" "$HOME/.local/share/muselink"
stage="$(mktemp -d "$root/.install.XXXXXXXX")"
replace() { mv -Tf "$1" "$2"; }
mv "$bundle" "$stage/release"
# Check the actual loader and libraries on the installation filesystem before
# replacing either entry point. The preview never executes the new client.
running="$("$stage/release/muselink" --version)" && [[ "$running" == "muselink $version" ]] ||
    fail "Cannot start MuseLink $version (Linux $arch, glibc 2.28+)" "无法启动 MuseLink ${version}（Linux ${arch}，glibc 2.28+）"
mv mcp.local.json "$stage/release/mcp.local.json"
chmod 755 "$stage/release/hook.sh"
if [[ -e "$root/$version" || -L "$root/$version" ]]; then
    [[ ! -L "$root/$version" ]] && cmp "$root/$version/SHA256SUMS" "$stage/release/SHA256SUMS" >/dev/null ||
        fail "Conflicting local release $version" "本机同版本文件冲突 $version"
    (cd "$root/$version"; if command -v sha256sum >/dev/null; then sha256sum -c SHA256SUMS >/dev/null
     else shasum -a 256 -c SHA256SUMS >/dev/null; fi)
    # This generated file is local to the VM, outside the archive checksums.
    # An approved reinstall restores the VM-specific paths.
    replace "$stage/release/mcp.local.json" "$root/$version/mcp.local.json"
else
    mv "$stage/release" "$root/$version"
fi
if [[ ! -e "$conf/config.toml" && ! -L "$conf/config.toml" ]]; then
    install -m 600 config.toml "$conf/config.toml"
fi
if [[ -e "$bin/muselink" && ! -L "$bin/muselink" ]]; then
    [[ -f "$bin/muselink" && ! -e "$root/previous-client" ]] || fail "Existing unmanaged client" "已存在手动安装的客户端"
    cp -p "$bin/muselink" "$root/previous-client"
elif [[ -L "$bin/muselink" && "$(readlink "$bin/muselink")" != "$root/current/muselink" ]]; then
    fail "Unexpected client symlink" "客户端符号链接指向异常"
fi
ln -s "$version" "$stage/current"
ln -s "$root/current/muselink" "$stage/muselink"
install -m 755 "$self" "$stage/muselink-update"
replace "$stage/muselink-update" "$bin/muselink-update"
if [[ -z "$current" ]]; then
    replace "$stage/current" "$root/current"
    replace "$stage/muselink" "$bin/muselink"
else
    # Keep the running release selected until both entry points are ready.
    replace "$stage/muselink" "$bin/muselink"
    replace "$stage/current" "$root/current"
fi
if [[ "$current" == "$version" ]]; then report current "$version"
elif [[ -z "$current" ]]; then report installed "$version"
else report upgraded "$version"; fi
MUSELINK_UPDATER
bash "$setup" "$@"
