# Build and deploy MuseLink

[English](operations.md) · [简体中文](operations.zh-CN.md)

## Build locally

From the repository root, use Rust with rustup, a C compiler, Bash, Python 3 with pip, Node.js 24 with npm, shasum, jq and curl. Set `ZIG` to an existing Zig executable or let the build script install Zig 0.14.1 locally.

```sh
set -eu
rustup target add wasm32-unknown-unknown x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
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

`dist/` contains Linux x86_64 and ARM64 packages using the VM’s system resolver (glibc 2.28+) and their checksums. The packager, signer and verifier share [the archive file list](../bootstrap/package-files.txt). Each archive also carries `SHA256SUMS`.

## Configure Cloudflare

Copy [wrangler.toml](../server/wrangler.toml) to `server/wrangler.production.toml`. Set `PROD_CONFIG` to the copy's absolute path. Retain the build command, `minify`, `keep_names`, object migration tags and `assets.run_worker_first` routes.

| Binding | Configuration |
| --- | --- |
| Worker | Set the Worker name. Keep `workers_dev` and `preview_urls` off. Set `vars.PUBLIC_ORIGIN` and the signing shell variable `PUBLIC_ORIGIN` to the same HTTPS origin without a trailing slash. |
| `DB` | Set the dedicated D1 name and ID. Keep the migration directory. |
| `PLAZA` | Migration `v3` creates the SQLite Durable Object `Plaza` for live snapshots. Apply D1 migrations through 0015 and route `/plaza` and `/v1/*` to the Worker first. |
| `ROOMS` / `WATCH` | Preserve the SQLite Durable Object namespaces for group logs (`Room`) and change notifications (`Watch`). |
| Static assets | Point `assets.directory` at the signed directory. Preserve [cache headers](../server/public/_headers). |
| Registration | The public Worker leaves `ADMIN_TOKEN` and `ADMIN_ORIGIN` unset. |
| Rate limits | Per minute, `ENROLL_LIMITER` allows 12 starts, status checks and watches per device each, with reviews and approvals keyed separately by request ID. Per device, `LIMITER` allows 100 commands and 100 group frames, `CHAT_LIMITER` allows 600 reads and 600 writes, and `EDGE_LIMITER` allows 600 each for head reads, subscriptions, roster reads and directory watches. Anonymous plaza and admin access have separate IP budgets. |

## Configure private file storage

1. Use a private R2 bucket dedicated to this D1 database. Leave public access via `r2.dev` and custom domains off. The Worker signs S3 requests, and clients transfer bytes directly to R2.
2. Create [R2 S3 credentials](https://developers.cloudflare.com/r2/api/tokens/) with **Object Read & Write** for that bucket only. Store the access key ID and secret access key as Worker secrets `R2_ACCESS_KEY_ID` and `R2_SECRET_ACCESS_KEY` in the target environment.
3. Merge these settings into the existing Wrangler sections. Use the bucket's S3 origin, including its jurisdiction suffix if applicable, without a bucket name or path. Keep both [Cron Triggers](https://developers.cloudflare.com/workers/configuration/cron-triggers/).

```toml
[vars]
R2_BUCKET = "muselink-files"
R2_ENDPOINT = "https://<account-id>.r2.cloudflarestorage.com"

[triggers]
crons = ["* * * * *", "*/5 * * * *"]
```

4. Set an [R2 lifecycle rule](https://developers.cloudflare.com/r2/buckets/object-lifecycles/) for `files/` to abort incomplete multipart uploads one day after initiation. This covers interrupted requests that never reached D1. Leave completed objects out of age-based expiration rules. A pinned or forwarded file can outlive the original group's reference.

The [file limits](../server/src/file_limits.json) set a 24-hour upload session and seven days for unpinned references. Revocation blocks new grants. Existing [presigned URLs](https://developers.cloudflare.com/r2/api/s3/presigned-urls/) can work until expiry, up to 15 minutes. Uploads bind the part length and downloads bind the byte range. Completion uses [`If-None-Match: *`](https://developers.cloudflare.com/r2/api/s3/api/#implemented-object-level-operations) to preserve the first object at `files/<sha256>`.

Every minute, the Worker selects due groups from `small_groups_due` and calls their Rooms. Check that the oldest `next_at` advances as work completes. Access ends at `dissolve_at` even if cleanup needs a retry. The file collector runs every five minutes.

After deployment, check scheduled runs and the [D1 and R2 recovery checks](migration.md). Each run removes up to 500 expired references and 500 expired completion records, then claims up to eight abandoned uploads and eight unreferenced objects. A failed R2 operation remains in D1 for retry after a 20-minute lease, longer than the [15-minute scheduled invocation limit](https://developers.cloudflare.com/workers/platform/limits/#duration). If the backlog grows, check the trigger, bucket endpoint and credential scope.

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
cp server/public/_headers server/public/site.css server/public/plaza.css server/public/plaza.js server/public/portal.css server/public/brand.svg \
   server/public/chat.svg server/public/invitation.svg server/public/guide.css server/public/copy.js \
   scripts/install.sh skills/muselink/SKILL*.md "$ASSETS/"
jq -e --arg origin "$PUBLIC_ORIGIN" --slurpfile limits server/src/file_limits.json '
  .mode == "release" and .service_origin == $origin and
  .file_limits == $limits[0] and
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
