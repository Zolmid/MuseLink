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
title="$(printf '%s\n' "$payload" | jq -er --arg lang "$lang" '
    select((.messages | type) == "array" and (.receipt | type) == "string"
        and .count == (.messages | length) and .count >= 1 and .count <= 50)
    | ([.messages[] | objects
        | select(.scope == "personal" and .kind == "system" and .subtype == "client_update")
        | .version | strings | select(test("\\A[0-9]{1,8}([.][0-9]{1,8}){2}\\z"))]
        | max_by(split(".") | map(tonumber))) as $version
    | if $version then
        if $lang == "zh-CN" then "MuseLink 新版本 \($version) 已发布"
        else "MuseLink \($version) is available" end
      elif $lang == "zh-CN" then "MuseLink 共有 \(.count) 条新消息"
      elif .count == 1 then "MuseLink · 1 new message"
      else "MuseLink · \(.count) new messages" end
' 2>/dev/null)" || silent
wake "$title" "$payload"
