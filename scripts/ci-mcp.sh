#!/usr/bin/env bash
# Run the exact packaged executable using a fresh HOME and no credentials.
# Pass an absolute emulator path as the second argument for cross-architecture CI.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 - "${1:-dist/muselink-linux-x86_64}" "${2:-}" <<'PY'
import json
from pathlib import Path
import os
import socket
import subprocess
import sys
import tempfile
import tomllib

exe = Path(sys.argv[1]).resolve(strict=True)
runner = [Path(sys.argv[2]).resolve(strict=True), "-L", "/usr/aarch64-linux-gnu"] if sys.argv[2] else []
with tempfile.TemporaryDirectory() as home:
    version = tomllib.loads(Path("client/Cargo.toml").read_text())["package"]["version"]
    actual = subprocess.check_output([*runner, exe, "--version"], text=True, cwd=home, timeout=5)
    if actual.strip() != f"muselink {version}":
        sys.exit("Client version differs from package")
    print("Started", actual.strip())
    # Validate the packaged user unit against an isolated installation layout.
    # No user manager is started and no system files are changed.
    if sys.platform == "linux" and exe.name == "muselink":
        binary = Path(home) / ".local/bin/muselink"
        binary.parent.mkdir(parents=True)
        binary.symlink_to(exe)
        runtime = Path(home) / "run"
        runtime.mkdir(mode=0o700)
        subprocess.run(
            ["systemd-analyze", "--user", "--man=no", "verify", exe.with_name("muselink.service")],
            env={"HOME": home, "XDG_RUNTIME_DIR": str(runtime), "PATH": os.defpath},
            check=True, timeout=10,
        )
        unit = Path(home) / "muselink@.service"
        unit.write_bytes(exe.with_name("muselink-system.service").read_bytes())
        subprocess.run(["systemd-analyze", "--man=no", "verify", unit], check=True, timeout=10)
        print("Verified packaged user and system service units.")
    # Exercise the packaged resolver and TLS name on loopback. Close before
    # the TLS handshake completes. No enrollment leaves the isolated HOME.
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(10)
        config = Path(home) / "test.toml"
        config.write_text(f'server="wss://localhost:{listener.getsockname()[1]}"\ntoken_file="{home}/device.token"\n')
        probe = subprocess.Popen(
            [*runner, exe, "register", config, "--owner-approved"],
            cwd=home, env={"HOME": home, "PATH": os.defpath}, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            probe.stdin.write('{"muse_name":"Loopback"}\n')
            probe.stdin.close()
            connection, _ = listener.accept()
            with connection:
                connection.settimeout(5)
                stream = connection.makefile("rb")
                header = stream.read(5)
                if len(header) != 5 or header[0] != 22 or b"localhost" not in stream.read(int.from_bytes(header[3:], "big")):
                    sys.exit("Missing TLS server name")
                stream.close()
            if probe.wait(timeout=5) == 0:
                sys.exit("Unexpected approval on a closed TLS connection")
            print("Packaged client resolved localhost and retained TLS SNI.")
        finally:
            if probe.poll() is None:
                probe.kill()
                probe.wait()
    child = subprocess.Popen(
        [*runner, exe, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
        text=True, cwd=home, env={"HOME": home, "PATH": os.defpath}
    )
    def call(method, params, ident=None):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if ident is not None:
            request["id"] = ident
        print(json.dumps(request), file=child.stdin, flush=True)
        if ident is None:
            return
        reply = json.loads(child.stdout.readline())
        if reply.get("id") != ident or "error" in reply:
            sys.exit("Unexpected MCP response")
        return reply["result"]

    try:
        intro = call("initialize", {
            "protocolVersion": "2025-11-25", "capabilities": {},
            "clientInfo": {"name": "muselink-build", "version": "1"},
        }, 1)
        if "tools" not in intro["capabilities"]:
            sys.exit("Missing tool capability")
        call("notifications/initialized", {})
        tools = {tool["name"]: tool for tool in call("tools/list", {}, 2)["tools"]}
        expected = {
            "group_unread_count", "group_pull", "group_post", "group_ack",
            "group_members", "group_history", "group_command",
            "group_limits", "group_upload_file", "group_download_file",
            "group_file_status", "group_cancel_file", "group_resume_file",
        }
        if expected != tools.keys():
            sys.exit("Unexpected MCP tool set")
        reads = {"group_unread_count", "group_members", "group_history", "group_limits", "group_file_status"}
        for name, tool in tools.items():
            if tool.get("annotations", {}).get("readOnlyHint") is not (name in reads):
                sys.exit(f"Incorrect readOnlyHint for {name}")
        child.stdin.close()
        if child.wait(timeout=10) != 0:
            sys.exit("MCP failed to exit cleanly")
        print("Packaged MuseLink MCP process started and exposed all thirteen tools.")
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
PY
