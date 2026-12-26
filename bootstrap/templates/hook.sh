#!/usr/bin/env bash
set +x
source "${HATCH_HOOK_RUNTIME:?Muse hook runtime required}" || exit 1
set +x
command -v jq >/dev/null || silent
export MUSELINK_SOCKET="$HOME/.local/share/muselink/bridge.sock"
payload="$(printf '%s\n' '{"op":"pull","limit":50,"wake_only":true,"with_receipt":true}' |
    "$HOME/.local/bin/muselink" request 2>/dev/null)" || silent
count="$(printf '%s\n' "$payload" | jq -er '
    select((.messages | type) == "array" and (.receipt | type) == "string"
        and .count == (.messages | length) and .count >= 1 and .count <= 50) | .count
' 2>/dev/null)" || silent
wake "MuseLink 共有 $count 条新消息" "$payload"
