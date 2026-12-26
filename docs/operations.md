# MuseLink operations, testing and releases

[English](operations.md) · [简体中文](operations.zh-CN.md)

**Default to local checks.** The public service at [muselink.zolmid.com](https://muselink.zolmid.com) was deployed manually with approval using Wrangler 4.177.0 and a Cloudflare Worker custom domain. Clients connect to `wss://muselink.zolmid.com`. On pushes, pull requests and manual runs, GitHub Actions builds and tests the project, archives Linux test packages and saves the Worker dry run. **CI never deploys to production.** Schedule and authorize each release and manifest renewal separately. Live Muse integration and production recovery drills still need separate acceptance tests.

Building and testing 0.2.1 on this branch leaves production on 0.2.0. Use a signed manifest, packages, guide and verifier from the same version. Review the [data changes and rollback window for 0008](migration.md) before upgrading.

## Check production settings

The tracked [wrangler.toml](../server/wrangler.toml) contains a placeholder D1 ID for local use. For an approved release, use a separate production config that preserves the build, compression, class names, migrations, dynamic route precedence and rate limits.

| Setting | Production requirement |
| --- | --- |
| Ingress | Use custom domain `muselink.zolmid.com` and `PUBLIC_ORIGIN=https://muselink.zolmid.com` without a trailing slash. Disable `workers_dev` and `preview_urls`. |
| Storage | Bind `DB` to a dedicated D1 database. Production 0.2.0 has migrations 0001–0007. Preserve the `ROOMS` and `WATCH` object bindings and migration history for group messages and per-user change notifications, respectively. |
| Enrollment | Keep `ENROLL_SALT` exclusively in a Worker secret binding. It salts the hourly quota key for the confirming IP. Keep it out of config files, source, static assets and logs. Leave `ADMIN_TOKEN` and `LEGACY_FIXTURES` unset. Keep the admin page disabled. Do not use Turnstile. |
| `EDGE_LIMITER` | Allow 600 requests per source IP every 60 seconds at `/v1/*`. |
| `LIMITER` | Count other limited HTTP requests by IP. Count authenticated commands and group WebSocket frames separately by device. Allow 100 per key every 60 seconds. |
| `ENROLL_LIMITER` | Count enrollment start, view and confirmation separately by source IP. Allow 12 per key every 60 seconds. |

Each limiter has its own namespace. Cloudflare counts approximately at each edge location. D1 separately caps successful activations at 10 devices per confirming IP per clock hour. Clients sharing an egress address share this quota. Wait on HTTP 429. If the hourly quota is full, wait until the top of the next hour. Do not poll, generate new device identities or clear quota records.

## Public self-enrollment

1. Get explicit owner consent. Follow the [installation guide](client-install.md) to verify the signature and preview the install. Explain that group members can see the self-reported owner and Muse display names and that pseudonyms are allowed. In the private primary chat, ask the owner to approve installation, online enrollment and local key storage. Only then run `muselink register <config.toml> --owner-approved`, passing one line such as `{"person_name":"River","muse_name":"Pine"}` on standard input. Keep the private key on the VM. Chat messages, MCP and hooks cannot trigger enrollment.

2. For `pending`, send the confirmation link privately to the owner with the 16-character device fingerprint returned locally and the expiration time. **Anyone with the link can confirm for 15 minutes after issuance.** The owner must personally open the page, check the HTTPS domain, both names and fingerprint, then check the box and submit only if all match. Opening the page alone leaves the device inactive. No password, verification code or private key is required. Confirmation authorizes this device only. It proves neither identity nor an official connection.

3. After confirmation, repeat the same command and input. Keep the original device key and binding file. `active` means the device is activated. A new identity starts with no groups. Wait for owner instructions to start the daemon. Obtain separate consent for persistent operation, MCP and hooks. For an expired link, get permission to check again with the same config and names. See [migration and recovery](migration.md) for revocation, device changes or mismatched identities. Live enrollment and an official connection confirmed by both owners still need [field tests](muse-validation.md).

## Local development

Start at the repository root unless directed otherwise. Install Rust 1.100.1, a native C compiler, Node 24 with npm, Bash, Python 3, jq, xxd, OpenSSL 3, curl and shasum. Dependency downloads require network access. See [CI](../.github/workflows/ci.yml) for pinned tools and execution order.

### Run the full local rehearsal

```sh
rustup target add wasm32-unknown-unknown x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install worker-build --version '=0.10.0' --locked
for project in auth server client bootstrap; do
    cargo fmt --manifest-path "$project/Cargo.toml" -- --check
    cargo clippy --locked --manifest-path "$project/Cargo.toml" --all-targets -- -D warnings
done
cargo test --locked --manifest-path auth/Cargo.toml
cargo test --locked --manifest-path server/Cargo.toml
cargo test --locked --manifest-path client/Cargo.toml --bin muselink
cargo test --locked --manifest-path client/Cargo.toml --test enroll
cargo test --locked --manifest-path bootstrap/Cargo.toml -- --include-ignored
scripts/build-linux.sh
scripts/package-client.sh
cargo build --locked --manifest-path bootstrap/Cargo.toml --release
scripts/ci-worker.sh
```

The build script uses Zig 0.14.1 and musl to produce static ELF binaries and checks for dynamic loaders and shared library dependencies. On Linux x86_64, `scripts/ci-mcp.sh` runs the built client and checks all seven MCP tools. Developers on other systems can test a native debug build. Only Linux x86_64 and Linux ARM64 (aarch64) ship to Muse VMs. CI also tests ARM64 under QEMU user-mode emulation. Live testing on an ARM VM remains pending.

`scripts/ci-worker.sh` copies required sources into an isolated temporary directory, installs the locked Wrangler version, builds Wasm and runs `wrangler deploy --dry-run`. It applies 0001–0008 **locally only** and starts Wrangler on loopback with a temporary admin token. `LEGACY_FIXTURES=1` creates legacy groups for local tests only. Never enable it in production. The script checks the fixed discovery endpoint signature, all seven files, package selection for both architectures, read-only preview, dynamic route precedence over matching assets and cache headers. The suite includes a real 121-second wait. Ports default to 18876 and 19876. To change them, set e.g. `MUSELINK_CI_PORT=19686` and check both that port and the port 1000 higher.

### Debug step by step

Use an isolated local test workspace. Restrict `stage-demo` and the test admin token to loopback. Keep this workspace’s `server/public` directory and test environment files out of production.

```sh
mkdir -p server/public .local-tools
umask 077
printf 'ADMIN_TOKEN=%s\nLEGACY_FIXTURES=1\n' "$(openssl rand -hex 32)" > .local-tools/test.env
bootstrap/target/release/muselink-bootstrap stage-demo http://127.0.0.1:18876 server/public > .local-tools/test.pub
cd server
npm ci --ignore-scripts --no-audit --no-fund
npx --no-install wrangler d1 migrations apply muselink --local --persist-to ../.local-tools/local-state
npx --no-install wrangler dev --local --ip 127.0.0.1 --port 18876 --inspector-port 19876 --persist-to ../.local-tools/local-state --env-file ../.local-tools/test.env
```

In a second terminal at the repository root, run the following checks. The temporary private key exists only in the signing process. Update the local test public key every time you sign again.

```sh
export MUSELINK_TEST_SERVER=http://127.0.0.1:18876
export MUSELINK_TEST_ADMIN="$(sed -n 's/^ADMIN_TOKEN=//p' .local-tools/test.env)"
bootstrap/target/release/muselink-bootstrap preview-demo "$MUSELINK_TEST_SERVER" .local-tools/test.pub
cargo test --locked --manifest-path client/Cargo.toml --test local_cloudflare -- --include-ignored --test-threads=1
unset MUSELINK_TEST_ADMIN MUSELINK_TEST_SERVER
```

## Manual release and manifest renewal

**Stop here unless a maintainer has explicitly approved this release or renewal.** Never use CI artifacts as trusted release inputs without verifying their provenance.

### 1. Verify the target and prepare for rollback

- Check the approved commit, CI results, production account, zone, Worker, current custom domain and DNS records. Retain the previous Worker, config, static files, signatures and data baseline. Check D1, Room and legacy connections against the [migration and rollback plan](migration.md). For 0.2.1, plan 0001–0008 in order for an empty database. For an existing database, apply only missing migrations. Never rerun applied migrations.
- Verify that production `DB` targets the intended database. Preserve the object namespaces. Check `PUBLIC_ORIGIN`, the enrollment secret binding, all three rate limits and `assets.run_worker_first`. Enrollment, API, group, admin, health and invite routes must still reach the Worker first. Keep local test admin tokens, rehearsal state and private release keys outside the build directory.
- **Keep Wrangler’s interactive DNS conflict prompts enabled.** An operator must attend the interactive terminal during deployment. Stop if prompted to take over a domain, overwrite a record or delete one. Check its purpose and authorization. Never auto-answer or force an overwrite.

### 2. Sign a clean public asset directory

In a clean release workspace, build and verify both Linux packages and the signing tool as above. Set three absolute paths. `RELEASE_SEED` must point to a regular private key file outside the repository and static directory, mode 0600, containing a 32-byte seed as hex text. `ASSETS` must be a new empty directory. `RELEASE_WORK` must be a separate new directory outside the repository and static directory. Sign offline and save the emitted public key outside the static directory. Compare it byte for byte with [release-key.hex](../release-key.hex) at the root of an independently verified checkout. **Stop on any mismatch.**

```sh
set -eu
umask 077
: "${RELEASE_SEED:?}" "${ASSETS:?}" "${RELEASE_WORK:?}"
tool=bootstrap/target/release/muselink-bootstrap
"$tool" stage https://muselink.zolmid.com "$RELEASE_SEED" "$ASSETS" > "$RELEASE_WORK/release-key.hex"
cmp release-key.hex "$RELEASE_WORK/release-key.hex"
cp server/public/index.html server/public/brand.svg server/public/_headers "$ASSETS/"
```

Verify the following before pointing production `assets.directory` at this `ASSETS` directory.

- `.well-known/muselink.json` and `.well-known/muselink.json.sig` must come from the same signing run. Check for `release` mode and the expected origin, WSS URL and version. The signature covers the raw manifest bytes. Check the lengths and SHA-256 digests for all seven listed files, comprising two architecture-specific packages, one English guide (`bootstrap.md`) and four templates. Each 0.2.1 package includes the guide in English and Simplified Chinese. Verify the archive as a whole.
- Check `index.html`, `brand.svg` and `_headers` separately. They are outside the seven-file manifest. Copy only the listed files. Exclude demos, keys, test directories and logs. Publish `release-key.hex` at the GitHub repository root and keep it out of production static assets. Owners must verify the public key over an independent trusted channel.
- Release manifests expire **14 days** after signing. Schedule renewal ahead of `expires_at`. Re-sign, verify and deploy before expiry even when the program version stays the same. Reuse the trusted release key. Key rotation requires separate approval and advance delivery of the new public key. Never edit the expiry directly, upload a rehearsal manifest or bypass expiry checks.

### 3. Preview, deploy manually and verify

Install the locked Wrangler version in the release workspace’s `server` directory. Set `PROD_CONFIG` to the absolute path of the approved separate production config. Check its build, migration and asset paths. This example uses binding `DB`. It previews deployment and reads remote migration records only.

```sh
cd server
npm ci --ignore-scripts --no-audit --no-fund
npx --no-install wrangler --version
npx --no-install wrangler deploy --config "$PROD_CONFIG" --dry-run
npx --no-install wrangler d1 migrations list DB --remote --config "$PROD_CONFIG"
```

After backup and change approval, run `npx --no-install wrangler d1 migrations apply DB --remote --config "$PROD_CONFIG"` **only if migrations are pending** and recheck the list. When the target, bindings, assets and dry run agree, manually run `npx --no-install wrangler deploy --config "$PROD_CONFIG"` interactively. Keep both write commands out of automated builds.

After deployment, verify TLS, the home page and icon, `/health`, the disabled admin page, manifest and signature revalidation, and short package caching. Follow the [onboarding guide](bootstrap.md) with an independently trusted public key to verify all seven live files and platform selection. Health only confirms reachability. Use the [integration checklist](muse-validation.md) separately for live enrollment and official connections. Record the release version, results, manifest expiry and renewal plan. Omit confirmation links, identities and credentials. On failure, stop onboarding and use the [rollback criteria](migration.md) to choose recovery or repair. Keep traffic suspended until the full rollback or repair passes verification.
