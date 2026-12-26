#!/usr/bin/env bash
# Build glibc Linux x86_64 and ARM64 daemons, CLIs and stdio MCP servers.
# Requirements: stable Rust via rustup, Python 3 with pip, a native C compiler.
# Set ZIG=/absolute/path/to/zig to use an existing installation instead of PyPI.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd -P)"
cd "$root"
work="$root/.local-tools/linux"
mkdir -p "$work" "$root/dist"
chmod 700 "$work"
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
# Use Zig's glibc 2.28 headers and ELF archiver for SQLite and rustls's native code.
# Host build scripts still run with the native compiler.
cat > "$work/cc" <<'CC'
#!/usr/bin/env bash
# cc-rs injects a Rust/LLVM triple. Zig accepts a target without the vendor.
args=()
for arg in "$@"; do
    case "$arg" in
        # Zig links compiler-rt and libunwind instead of GCC's runtime.
        --target=*|-lgcc|-lgcc_s|-Wl,-O1|-Wl,--fix-cortex-a53-843419) continue ;;
        -Wl,-Bdynamic) args+=("$arg" "-lunwind") ;;
        *) args+=("$arg") ;;
    esac
done
exec "$MUSELINK_BUILD_ZIG" cc -target "$MUSELINK_ZIG_TARGET" -fno-sanitize=all "${args[@]}"
CC
cat > "$work/ar" <<'AR'
#!/bin/sh
exec "$MUSELINK_BUILD_ZIG" ar "$@"
AR
chmod 700 "$work/cc" "$work/ar"

build_muse_client() {
    local arch="$1" target="$1-unknown-linux-gnu" key binary
    if ! rustup target list --installed | grep -Fxq "$target"; then
        rustup target add "$target"
    fi
    key="$(printf '%s' "${target//-/_}" | LC_ALL=C tr '[:lower:]' '[:upper:]')"
    # Cargo separates target objects by triple and reuses only host build tools.
    env MUSELINK_ZIG_TARGET="$arch-linux-gnu.2.28" ZIG_LOCAL_CACHE_DIR="$work/zig-$arch" \
        "CC_${target//-/_}=$work/cc" "AR_${target//-/_}=$work/ar" \
        "CARGO_TARGET_${key}_LINKER=$work/cc" \
        "CARGO_TARGET_${key}_RUSTFLAGS=-C strip=symbols" \
        cargo build --manifest-path client/Cargo.toml --locked --target "$target" \
        --target-dir "$work/target" --release --bin muselink

    binary="$work/target/$target/release/muselink"
    # Use the VM's glibc and resolver for both HTTPS and WebSockets.
    python3 - "$binary" "$arch" <<'PY'
import hashlib, pathlib, struct, sys
elf = pathlib.Path(sys.argv[1]).read_bytes()
arch = sys.argv[2]
machine = {'x86_64': 62, 'aarch64': 183}[arch]
if elf[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', elf, 18)[0] != machine:
    sys.exit(f'Expected little-endian {arch} ELF')
start, = struct.unpack_from('<Q', elf, 32)
size, count = struct.unpack_from('<HH', elf, 54)
if size < 56 or count == 0:
    sys.exit('Invalid ELF program headers')
loader = {"x86_64": b"/lib64/ld-linux-x86-64.so.2", "aarch64": b"/lib/ld-linux-aarch64.so.1"}[arch]
import re
for i in range(count):
    kind, _, off, _, _, length, _, _ = struct.unpack_from('<IIQQQQQQ', elf, start + i*size)
    if kind == 3:
        if elf[off:off+length] != loader + b'\0':
            sys.exit('Unexpected glibc loader')
        break
else:
    sys.exit('Missing glibc loader')
versions = [tuple(map(int, s.split(b'.'))) for s in re.findall(rb'GLIBC_([0-9.]+)\0', elf)]
if not versions or max(versions) > (2, 28) or b'getaddrinfo\0' not in elf:
    sys.exit('Expected system getaddrinfo with glibc <= 2.28')
print(f'ELF {arch}, glibc {max(versions)}, system resolver. SHA-256', hashlib.sha256(elf).hexdigest())
PY
    install -m 755 "$binary" "$root/dist/muselink-linux-$arch"
    file "$root/dist/muselink-linux-$arch"
}

for arch in x86_64 aarch64; do
    build_muse_client "$arch"
done
