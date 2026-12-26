#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' client/Cargo.toml)"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
# The Rust signer and preview verifier read this same flat list.
files=()
while IFS= read -r name; do
    [[ "$name" =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]*$ ]] || exit 1
    files+=("$name")
done < bootstrap/package-files.txt
archives=()
for arch in x86_64 aarch64; do
    name="MuseLink-$version-linux-$arch"
    dir="dist/$name"
    mkdir -p "$dir"
    for file in "${files[@]}"; do
        mode=644
        case "$file" in
            muselink) source="dist/muselink-linux-$arch"; mode=755 ;;
            LICENSE) source=LICENSE ;;
            *.md) source="docs/$file" ;;
            config.example.toml) source="client/$file" ;;
            *) source="bootstrap/templates/$file" ;;
        esac
        install -m "$mode" "$source" "$dir/$file"
    done
    (cd "$dir" && shasum -a 256 "${files[@]}" > SHA256SUMS && shasum -a 256 -c SHA256SUMS)
    # Package only the allowlisted files. Normalize timestamps and ownership so
    # repacking identical inputs never leaks host metadata or changes the hash.
    python3 - "$dir" "$arch" "${files[@]}" SHA256SUMS <<'PY'
import gzip, pathlib, struct, sys, tarfile
root = pathlib.Path(sys.argv[1])
machine = {'x86_64': 62, 'aarch64': 183}[sys.argv[2]]
with (root / 'muselink').open('rb') as binary:
    header = binary.read(20)
if header[:6] != b'\x7fELF\x02\x01' or struct.unpack_from('<H', header, 18)[0] != machine:
    sys.exit(f'Mismatched architecture for {root.name}')
with gzip.GzipFile(str(root) + '.tar.gz', 'wb', mtime=0) as output:
    with tarfile.open(fileobj=output, mode='w', format=tarfile.USTAR_FORMAT) as archive:
        for name in sys.argv[3:]:
            source = root / name
            if source.is_symlink() or not source.is_file():
                sys.exit(f'Expected a regular file for {name}')
            entry = tarfile.TarInfo(f'{root.name}/{name}')
            entry.mode = 0o755 if name == 'muselink' else 0o644
            entry.size = source.stat().st_size
            with source.open('rb') as data:
                archive.addfile(entry, data)
PY
    archives+=("$name.tar.gz")
done
(cd dist && shasum -a 256 "${archives[@]}" > SHA256SUMS && shasum -a 256 -c SHA256SUMS)
