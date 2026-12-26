#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export COPYFILE_DISABLE=1
version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' client/Cargo.toml)"
name="MuseLink-$version-linux-x86_64"
dir="dist/$name"
mkdir -p "$dir"
file dist/muselink-linux-x86_64 | grep -Eq 'ELF 64-bit.*x86-64'
install -m 755 dist/muselink-linux-x86_64 "$dir/muselink"
install -m 644 LICENSE docs/{api,admission,bootstrap,client-install}.md client/config.example.toml bootstrap/templates/{mcp.json,muselink.service,hook.sh,daemon.toml} "$dir/"
files=(muselink LICENSE api.md admission.md bootstrap.md client-install.md config.example.toml mcp.json muselink.service hook.sh daemon.toml)
(cd "$dir" && shasum -a 256 "${files[@]}" > SHA256SUMS && shasum -a 256 -c SHA256SUMS)
files+=(SHA256SUMS)
(cd dist && tar -czf "$name.tar.gz" "${files[@]/#/$name/}" && shasum -a 256 "$name.tar.gz" > SHA256SUMS && shasum -a 256 -c SHA256SUMS)
