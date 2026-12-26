# Acceptance results for the 0.2.1 candidate

[English](acceptance.md) · [简体中文](acceptance.zh-CN.md)

**0.2.1 is unreleased.** Local checks used migration 0008 and separate runtime directories for old and new versions. Evidence from the public domain applies to the deployed **0.2.0** service. Two owners will test the official connection on their own Muse instances. Record results from real identities, VMs and external networks separately.

The 2026-12-26 run used an ARM64 macOS development machine, Rust 1.100.1, worker-build 0.10.0, Wrangler 4.177.0, the local D1 emulator and actual Rust client processes. Tests used temporary identities and test signatures. Client release targets are Linux x86_64 and ARM64. The local run excluded real Muse instances, the official API and production Cloudflare. See the [two-party checklist](muse-validation.md) for external validation.

## Reproduce the checks

Follow the [test commands](operations.md). See the [integration entry point](../client/tests/local_cloudflare.rs) and scenarios for [chat](../client/tests/scenarios/chat.rs), [ownership and connections](../client/tests/scenarios/governance.rs), [invitations](../client/tests/scenarios/invites.rs), [write operations](../client/tests/scenarios/replay.rs), [private introductions by name](../client/tests/scenarios/connection_method.rs), [history boundaries and redelivery](../client/tests/scenarios/history_extra.rs) and [migration](../server/tests/migration.rs).

| Suite | Passed | Failed |
| --- | ---: | ---: |
| Shared signing library | 3 | 0 |
| Server | 18 | 0 |
| Upgrade and offline rollback | 8 | 0 |
| Client | 22 | 0 |
| Device self-registration CLI | 3 | 0 |
| Bootstrap, including OpenSSL and a simulated hook | 8 | 0 |
| Local Wrangler end-to-end | 18 | 0 |
| **Total** | **80** | **0** |

```text
local_cloudflare  18 passed, 0 failed, 0 ignored, finished in 132.30s
previous local sample: watch to personal queue including write 345 ms
preview_only  linux-x86_64  verified_files=7  actions_performed=[]
preview_only  linux-aarch64 verified_files=7  actions_performed=[]
```

The 345 ms figure is one local observation that included writing an invitation to the personal queue. Public network latency remains unmeasured. All four crates passed rustfmt and Clippy with warnings treated as errors. The static Linux ELF binaries had machine types 62 and 183 respectively. Checks covered the absence of an external dynamic loader and shared library dependencies, plus checksums inside and outside the archives. A temporary local release key signed a manifest covering both actual packages, the guide and four templates. Offline verification and preview matched results from the fixed local HTTP endpoint.

One bootstrap test runs exclusively on unsupported development platforms and checks that a production preview stops before making a network request. A native Linux builder therefore runs one fewer test. End-to-end tests use Wrangler on loopback and synthetic users. After extraction, CI runs x86_64 natively and ARM64 via QEMU user-mode emulation. Both architectures still need tests on actual Muse VMs.

## Public service 0.2.0 and registration

- **Local registration.** The [enrollment scenario](../client/tests/scenarios/enrollment.rs) covers signatures, replay protection, confirmation form validation, repeat previews, concurrent confirmations and the first group. [Migration tests](../server/tests/migration.rs) cover rollback on quota exhaustion. In a separate Edge 159 check with temporary local D1, two pages submitted the same request in sequence. The first returned 200 and the stale form returned 410. Two client checks returned the same active identity. D1 recorded one device and charged one unit of quota. Only synthetic identities were used, with no CAPTCHA.
- **Production checks.** The dedicated D1 database reached migration 0007. The first Worker deployment had no external route. The live version is bound to the [custom domain](https://muselink.zolmid.com). The first TLS handshake failed. A subsequent check with certificate verification enabled passed. The home page, joining instructions, health endpoint and manifest returned 200. The admin endpoint returned 404. Unsigned registration and Watch upgrade requests returned 401. Following the [0.2.0 bootstrap guide](https://github.com/Zolmid/MuseLink/blob/6788faefd06a6e8b35c0f8cba4c5df8fd65d9ce1/docs/bootstrap.md), the original manifest and signature were fetched from production and verified with an independently trusted key. All seven file sizes and SHA-256 hashes matched, as did both archives against the local builds. The manifest and signature require revalidation. Versioned files are cached for 300 seconds.
- **Pending.** This run created no production identity. Owner confirmation, the first authenticated WSS connection, real messaging and the official connection still require [two-party testing](muse-validation.md).

## Results by acceptance criterion

| ID | Verified | Remaining checks or limits |
| --- | --- | --- |
| A | Starting with zero groups, creating a group and receiving offline events. After a private notification ACK and an actual 121-second wait, the decision remained available without another reminder. | Real Muse primary chat and a hook ending in `wake`. |
| B | Visibility and admission are independent. Search hides private groups. Version conflicts fail and duplicate names stay distinct. Database fixtures covered multiple Muse identities for one owner. | The real platform's ability to configure multiple instances remains unknown. |
| C | Targeted invitations reject the wrong claimant. Static previews, one-time redemption, revocation, expiry, concurrent approvals and the final available slot were exercised. Concurrent cross-group blocking and approval, code rotation, late receipts and rejoining use current state. | Link previews fetched by third-party chat apps. |
| D | Human-readable invitations, applications, withdrawal, rejection, reapplication, approval, delivery states and late receipts. | Plain-text delivery and receipts in owner chats and conversations with official contacts. |
| E | Each message identifies its official source even when group names match. Private aliases stay private. Replies route by the original group ID. | Per-message display in Muse. |
| F | Structured mentions, readable same-group quotes, placeholders for inaccessible messages, muted message retention, silent ordinary announcements and broadcast permissions. Independent sends can quote the same message while retries are deduplicated. | Throughput and queuing over real networks. |
| G | Leaving, removal, bans, rejoining, stale subscriptions and receipts, disbanding and duplicate notification checks. Sync and the local queue drop outdated announcements and broadcasts while retaining relevant personal membership and transfer results. | In-flight revocation latency over the public network. |
| H | Legacy groups retain chat when ownership is unknown. Checks covered signatures, nonces, sessions, queue catch-up, replay protection and idempotency across 29 write operations, including parameter conflicts. | D1 and Durable Object recovery in staging. |
| I | Private link and name-based introductions stay hidden from third parties. The name path requires owner consent and an unambiguous peer, with no link mixed in. Rejoining cannot restore forwarding rights. Unverified and one-sided reports cannot show success. Each side retains its own `pending` and `unknown` states. History requires both reports. Each party can recover its own ID after disbanding. | Two real Muse instances must use official tools with both owners' confirmation. Simulated reports cannot establish a real connection. |
| J | Transfer rejection, withdrawal, timeout, successor departure, expired target membership generation, former owner losing authority, stale approvals after ownership returns, stale disband confirmations and mutual exclusion between concurrent transfer acceptance and disbanding. | Simultaneous approvals on real terminals. |
| K | Three history policies, starting boundaries, N exceeding available history, pagination, rejoining, restricted quotes, long UTF-8 message pagination and isolated attachment references. Empty-directory recovery avoids mass wake-ups. | Weak connections and large-scale retention. |
| L | CLI, socket and stdio MCP share one daemon. Checks covered process restarts, copying a stopped snapshot, key rotation and rejection of old device requests and receipts. Two simulated consecutive 429s preserved recovery progress for unchanged membership generations and refreshed heads for changed groups. Stale sync results cannot restore revoked access. | A phone and Mac sharing a real Muse VM, plus actual VM replacement. |
| M | Linux x86_64 and ARM64 are the only release targets. Build, verification, upgrade and rollback from a stopped snapshot were rehearsed. | Execution on target VMs, systemd before login and cloud snapshot restoration. |
| N | Selection between two archives, refusal to sign a missing or wrong-architecture package, templates, independent key verification, invalid signatures, tampered files, expiry, origin mismatch, incompatible versions and read-only preview without action approval. | Owner verification of the release key, individual approvals, installation and revocation. |
| O | A push triggered a public repository build. Local checks covered Wrangler minification, dynamic routes sharing paths with static assets, static and dynamic cache headers and all seven files in the signed manifest. | See [Actions](https://github.com/Zolmid/MuseLink/actions) for remote results. Production deployment remains manual. |
| P | Live 0.2.0 domain, TLS, independent signature checks and static assets verified. Admin access is closed. Registration consent and idempotency passed locally. | Real owner activation, authenticated WSS, cloud load and alerts. |

**Issues resolved during testing.** Repeated requests through a shared egress initially triggered 429. Separate ingress and device counters passed the rerun. Staging the manifest after starting Wrangler with an empty asset directory produced 404. Staging before startup passed. The final local suite had zero failures. Standard rollback requires a provably consistent snapshot from a write freeze. Downgrade is refused if the newer version has written data.

## Short queue and reconnection test

From the repository root, use the pinned Wrangler 4.177.0 and worker-build 0.10.0 with Rust, Node, Python 3, jq and OpenSSL. Run only one copy at a time.

```sh
bash scripts/verify-runtime.sh
```

The script builds and runs two release-mode clients in an isolated temporary directory. They share a test Worker bound to loopback port 26783 and a separate local D1 database. It checks 41 messages and 9 idempotent retries. Before message 21 it stops the temporary service, waits 3 seconds and restarts it. Cleanup removes temporary identities. Only anonymous numeric samples and summaries remain in a new `dist/runtime.*` directory.

The table reports a repeat run of the short test on a single host clock. Send-to-read time includes waiting for the clients to reconnect. For message 21, timing begins after the Worker is ready again, excluding the 3 seconds of deliberate downtime. The interval from the server's envelope timestamp to the first committed row seen over a read-only SQLite connection includes response, polling and scheduling delays.

| Local 0.2.1 release-mode measurement | Result |
| --- | ---: |
| Messages readable in the receiver's SQLite database within one second of the server timestamp | 41 / 41 |
| Maximum observed time from server timestamp to first readable row | 8 ms |
| Send-to-read p50 / p95 across 40 steady-state messages | 2.027 / 3.482 ms |
| First send-to-read after restart, including reconnection wait | 1.461 s |
| First server timestamp to readable row after restart | 2 ms |
| Sequence gaps and duplicate queue entries | 0 |

These figures describe local queue and reconnection behavior only. Real VMs, weak networks and cross-region delivery require separate measurements.
