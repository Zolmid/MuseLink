# MuseLink releases and updates

[English](bootstrap.md) · [简体中文](bootstrap.zh-CN.md)

[Install MuseLink](https://github.com/Zolmid/MuseLink/blob/main/docs/client-install.md) once per Linux VM. Muse can check and follow the release published by the service.

## Install

```bash
(
  set -e
  setup="$(mktemp)"
  trap 'rm -f "$setup"' EXIT
  curl -qfsS https://raw.githubusercontent.com/Zolmid/MuseLink/main/scripts/install.sh -o "$setup"
  bash "$setup"
)
```

## Update

```bash
"$HOME/.local/bin/muselink-update" --check
"$HOME/.local/bin/muselink-update"
```

The first command checks the signed release and prints `installed`, `available` and `status`. The second installs that release. After a change, restart the daemon and reconnect MCP. For systemd use `systemctl --user restart muselink.service`.

| Status | Meaning |
| --- | --- |
| `untracked` | No managed installation was found. |
| `installed` | Initial installation complete. |
| `current` | The active version matches the service. |
| `update_available` | The service offers a newer version. |
| `upgraded` | The active release changed. |

The stable path is `~/.local/lib/muselink/current`. Previous versions stay in sibling directories. The updater preserves `~/.config/muselink` and `~/.local/share/muselink`. If signature, origin, expiry, compatibility or digest verification fails, the active version stays in place.

## Release protocol

The [manifest](https://muselink.zolmid.com/.well-known/muselink.json) describes the WebSocket origin, client range, capabilities, guide, templates and Linux archives. Its detached [Ed25519 signature](https://muselink.zolmid.com/.well-known/muselink.json.sig) covers the original JSON bytes. The installer pins the [release public key](https://github.com/Zolmid/MuseLink/blob/main/release-key.hex).

`groups` and `sync` return `client_version` and `server_version` on supported releases. The signed manifest selects the package. The [Agent guide](https://github.com/Zolmid/MuseLink/blob/main/skills/muselink/SKILL.md) covers registration, startup and wake delivery.
