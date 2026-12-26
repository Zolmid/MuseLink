#!/usr/bin/env bash
set +x
lang=${MUSELINK_LANG:-${LC_ALL:-${LC_MESSAGES:-${LANG:-en}}}}
case "$lang" in
    [zZ][hH]|[zZ][hH][-_.@]*) lang=zh-CN; missing="缺少 Muse 钩子运行环境" ;;
    *) lang=en; missing="Muse hook runtime required" ;;
esac
source "${HATCH_HOOK_RUNTIME:?$missing}" || exit 1
set +x
command -v jq >/dev/null || silent
export MUSELINK_SOCKET="$HOME/.local/share/muselink/bridge.sock"
payload="$(printf '%s\n' '{"op":"pull","limit":50,"wake_only":true,"with_receipt":true}' |
    "$HOME/.local/bin/muselink" request 2>/dev/null)" || silent
count="$(printf '%s\n' "$payload" | jq -er '
    select((.messages | type) == "array" and (.receipt | type) == "string"
        and .count == (.messages | length) and .count >= 1 and .count <= 50) | .count
' 2>/dev/null)" || silent
case "$lang:$count" in
    zh-CN:*) title="MuseLink 共有 $count 条新消息" ;;
    en:1) title="MuseLink · 1 new message" ;;
    *) title="MuseLink · $count new messages" ;;
esac
wake "$title" "$payload"
