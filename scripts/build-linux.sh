#!/usr/bin/env bash
# Build a static Linux amd64 daemon, CLI and stdio MCP server from this checkout.
# Requirements: stable Rust via rustup, Python 3 with pip, a native C compiler.
# Set ZIG=/absolute/path/to/zig to use an existing installation instead of PyPI.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$root"
target=x86_64-unknown-linux-musl
work="$root/.local-tools/linux-x86_64"
mkdir -p "$work" "$root/dist"
chmod 700 "$work"
if ! rustup target list --installed | grep -Fxq "$target"; then
    rustup target add "$target"
fi

if [[ -z "${ZIG:-}" ]]; then
    ZIG="$work/python/ziglang/zig"
    if [[ ! -x "$ZIG" ]]; then
        python3 -m pip install --disable-pip-version-check --no-deps --no-cache-dir \
            --only-binary=:all: --no-compile --index-url https://pypi.org/simple \
            --target "$work/python" ziglang==0.14.1
    fi
fi
export MUSELINK_BUILD_ZIG="$ZIG"
export ZIG_GLOBAL_CACHE_DIR="$work/zig-global"
export ZIG_LOCAL_CACHE_DIR="$work/zig-local"
# Use Zig's musl headers and ELF archiver for SQLite and rustls's native code.
# Host build scripts still run with the native compiler.
cat > "$work/cc" <<'CC'
#!/usr/bin/env bash
# cc-rs injects a Rust/LLVM triple. Zig accepts a target without the vendor.
args=()
for arg in "$@"; do
    case "$arg" in
        --target=*) continue ;;
        *) args+=("$arg") ;;
    esac
done
exec "$MUSELINK_BUILD_ZIG" cc -target x86_64-linux-musl -fno-sanitize=all "${args[@]}"
CC
cat > "$work/ar" <<'AR'
#!/bin/sh
exec "$MUSELINK_BUILD_ZIG" ar "$@"
AR
chmod 700 "$work/cc" "$work/ar"
export CC_x86_64_unknown_linux_musl="$work/cc"
export AR_x86_64_unknown_linux_musl="$work/ar"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=rust-lld
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C target-feature=+crt-static -C link-self-contained=yes -C strip=symbols"
cargo build --manifest-path client/Cargo.toml --locked --target "$target" \
    --target-dir "$work/target" --release --bin muselink

binary="$work/target/$target/release/muselink"
# Static PIE may have a dynamic section for relocations. Only PT_INTERP and
# DT_NEEDED indicate an external loader or shared library dependency.
python3 - "$binary" <<'PY'
import hashlib, pathlib, struct, sys
elf = pathlib.Path(sys.argv[1]).read_bytes()
if elf[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', elf, 18)[0] != 62:
    sys.exit('Expected little-endian x86-64 ELF')
start, = struct.unpack_from('<Q', elf, 32)
size, count = struct.unpack_from('<HH', elf, 54)
if size < 56 or count == 0:
    sys.exit('Invalid ELF program headers')
for i in range(count):
    typ, _, off, _, _, length, _, _ = struct.unpack_from('<IIQQQQQQ', elf, start + i*size)
    if typ == 3:
        sys.exit('Unexpected ELF interpreter')
    if typ == 2:
        for tag, _ in struct.iter_unpack('<QQ', elf[off:off+length]):
            if tag == 0:
                break
            if tag == 1:
                sys.exit('Unexpected shared library dependency')
print('ELF x86_64, no PT_INTERP or DT_NEEDED. SHA-256', hashlib.sha256(elf).hexdigest())
PY
install -m 755 "$binary" "$root/dist/muselink-linux-x86_64"
file "$root/dist/muselink-linux-x86_64"
