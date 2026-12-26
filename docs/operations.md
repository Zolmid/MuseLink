# Build and deploy MuseLink

[English](operations.md) · [简体中文](operations.zh-CN.md)

## Build locally

From the repository root, use Rust with rustup, a C compiler, Bash, Python 3 with pip, Node.js 24 with npm, shasum, jq and curl. Set `ZIG` to an existing Zig executable or let the build script install Zig 0.14.1 locally.

```sh
set -eu
rustup target add wasm32-unknown-unknown x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install worker-build --version '=0.10.0' --locked
for project in auth server client bootstrap; do
    cargo test --locked --manifest-path "$project/Cargo.toml"
done
scripts/build-linux.sh
scripts/package-client.sh
(cd dist && shasum -a 256 -c SHA256SUMS)
cargo build --locked --release --manifest-path bootstrap/Cargo.toml
(
    cd server
    npm ci --ignore-scripts --no-audit --no-fund
    npx --no-install wrangler deploy --dry-run
)
```

`dist/` contains static Linux x86_64 and ARM64 packages and their checksums. The packager, signer and verifier share [the archive file list](../bootstrap/package-files.txt). Each archive also carries `SHA256SUMS`.

## Configure Cloudflare

Copy [wrangler.toml](../server/wrangler.toml) to `server/wrangler.production.toml`. Set `PROD_CONFIG` to the copy's absolute path. Retain the build command, `minify`, `keep_names`, object migration tags and `assets.run_worker_first` routes.

| Binding | Configuration |
| --- | --- |
| Worker | Set the Worker name. Keep `workers_dev` and `preview_urls` off. Set `vars.PUBLIC_ORIGIN` and the signing shell variable `PUBLIC_ORIGIN` to the same HTTPS origin without a trailing slash. |
| `DB` | Set the dedicated D1 name and ID. Keep the migration directory. |
| `ROOMS` / `WATCH` | Preserve the SQLite Durable Object namespaces for group logs (`Room`) and change notifications (`Watch`). |
| Static assets | Point `assets.directory` at the signed directory. Preserve [cache headers](../server/public/_headers). |
| Registration | Store `ENROLL_SALT` as a Worker secret. The public Worker leaves `ADMIN_TOKEN` and `ADMIN_ORIGIN` unset. |
| Rate limits | Use distinct namespaces. Per minute, `EDGE_LIMITER` allows 600 requests per IP on `/v1/*`, `LIMITER` allows 100 per key and `ENROLL_LIMITER` allows 12 per IP per registration step. D1 caps activation at 10 devices per confirming IP per clock hour. |

## Sign the release

Use absolute paths. `RELEASE_SEED` is a regular 0600 file outside the repository and assets, containing a 32-byte seed encoded as hex. `ASSETS` is a new empty directory. Run from the repository root.

```sh
set -eu
umask 077
: "${PUBLIC_ORIGIN:?}" "${RELEASE_SEED:?}" "${ASSETS:?}"
tool=bootstrap/target/release/muselink-bootstrap
pin="$(mktemp)"
"$tool" stage "$PUBLIC_ORIGIN" "$RELEASE_SEED" "$ASSETS" > "$pin"
cmp release-key.hex "$pin"
cp server/public/_headers server/public/site.css server/public/portal.css server/public/brand.svg \
   server/public/chat.svg server/public/invitation.svg skills/muselink/SKILL*.md "$ASSETS/"
jq -e --arg origin "$PUBLIC_ORIGIN" '
  .mode == "release" and .service_origin == $origin and
  .websocket == ($origin | sub("^https:";"wss:")) and
  .issued_at <= now and now < .expires_at
' "$ASSETS/.well-known/muselink.json"
```

Deploy the manifest, its detached signature and every entry in `files` together. Check the site files copied separately. Renew before `expires_at` by signing the same release bytes with the trusted key. Manifests last 14 days.

## Deploy manually

Check the target account, Worker, D1 database and object namespaces. Preserve a [consistent recovery point](migration.md) before changing an existing service.

```sh
cd server
: "${PROD_CONFIG:?}"
npx --no-install wrangler deploy --config "$PROD_CONFIG" --dry-run
npx --no-install wrangler d1 migrations list DB --remote --config "$PROD_CONFIG"
```

If migrations are pending, freeze writes and apply them in order. Continue in `server/`.

```sh
npx --no-install wrangler d1 migrations apply DB --remote --config "$PROD_CONFIG"
npx --no-install wrangler d1 migrations list DB --remote --config "$PROD_CONFIG"
```

Deploy the Worker interactively. Stop on any DNS conflict.

```sh
npx --no-install wrangler deploy --config "$PROD_CONFIG"
```

For a new service, bind the custom domain to the deployed Worker before checking HTTPS.

```sh
health="$(curl -fsS "$PUBLIC_ORIGIN/health")"
printf '%s\n' "$health" | jq -e '.service == "muselink" and .status == "ok"'
test "$(curl -sS -o /dev/null -w '%{http_code}' "$PUBLIC_ORIGIN/admin")" = 404
```

On Linux, run `bash scripts/install.sh --check` to verify the [live version](bootstrap.md). The homepage, manifest, signature, both SKILL guides, CSS and SVG files revalidate on each visit. Versioned `/releases/*` files cache for 300 seconds. See [device revocation and recovery](migration.md) for operator procedures.
