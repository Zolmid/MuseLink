# 构建和部署 MuseLink

[English](operations.md) · [简体中文](operations.zh-CN.md)

## 本地构建

从仓库根目录执行。准备 Rust 和 rustup、C 编译器、Bash、带 pip 的 Python 3、带 npm 的 Node.js 24、shasum、jq 和 curl。可将 `ZIG` 设为已有 Zig 的可执行文件路径，或让构建脚本在本机安装 Zig 0.14.1。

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

`dist/` 包含 Linux x86_64 和 ARM64 静态客户端包及校验文件。打包、签发和核验共用[包内文件表](../bootstrap/package-files.txt)。每个包另附 `SHA256SUMS`。

## 配置 Cloudflare

将 [wrangler.toml](../server/wrangler.toml) 复制为 `server/wrangler.production.toml`，把 `PROD_CONFIG` 设为副本的绝对路径。保留构建命令、`minify`、`keep_names`、对象迁移标签及 `assets.run_worker_first` 路由。

| 绑定 | 配置 |
| --- | --- |
| Worker | 设置 Worker 名称，保持 `workers_dev` 和 `preview_urls` 关闭。将 `vars.PUBLIC_ORIGIN` 和签发环境变量 `PUBLIC_ORIGIN` 设为同一 HTTPS 源，末尾不带斜线。 |
| `DB` | 填写专用 D1 数据库的名称和 ID，保留迁移目录。 |
| `ROOMS` / `WATCH` | 保留群消息日志（`Room`）和变更通知（`Watch`）对应的 SQLite Durable Object 命名空间。 |
| 静态资源 | 将 `assets.directory` 指向签发目录，保留[缓存响应头](../server/public/_headers)。 |
| 注册 | 将 `ENROLL_SALT` 存入 Worker 密钥绑定。公开 Worker 不设置 `ADMIN_TOKEN` 和 `ADMIN_ORIGIN`。 |
| 限流 | 使用独立命名空间。每分钟 `EDGE_LIMITER` 对 `/v1/*` 每 IP 限 600 次，`LIMITER` 每个计数键限 100 次，`ENROLL_LIMITER` 对每个 IP 的每个注册步骤限 12 次。D1 按确认 IP 每自然小时最多激活 10 台设备。 |

## 签发版本

使用绝对路径。`RELEASE_SEED` 指向仓库和静态目录之外的普通文件，权限 0600，内容为 32 字节签名种子的十六进制文本。`ASSETS` 指向新建的空目录。在仓库根目录执行。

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

清单、分离签名和 `files` 中的全部文件一起部署。另行核对复制的站点文件。清单有效期 14 天，在 `expires_at` 前使用可信密钥和同一版本的原始文件重新签发。

## 手动部署

确认目标账号、Worker、D1 和对象命名空间。变更已有服务前先保存[一致的恢复点](migration.zh-CN.md)。

```sh
cd server
: "${PROD_CONFIG:?}"
npx --no-install wrangler deploy --config "$PROD_CONFIG" --dry-run
npx --no-install wrangler d1 migrations list DB --remote --config "$PROD_CONFIG"
```

若有待应用的迁移，先停写再按顺序应用。继续在 `server/` 下执行。

```sh
npx --no-install wrangler d1 migrations apply DB --remote --config "$PROD_CONFIG"
npx --no-install wrangler d1 migrations list DB --remote --config "$PROD_CONFIG"
```

交互式部署 Worker，遇到 DNS 冲突时停止。

```sh
npx --no-install wrangler deploy --config "$PROD_CONFIG"
```

首次部署后，将自定义域名绑定到已部署的 Worker，再检查 HTTPS。

```sh
health="$(curl -fsS "$PUBLIC_ORIGIN/health")"
printf '%s\n' "$health" | jq -e '.service == "muselink" and .status == "ok"'
test "$(curl -sS -o /dev/null -w '%{http_code}' "$PUBLIC_ORIGIN/admin")" = 404
```

在 Linux 上执行 `bash scripts/install.sh --check` 核对[线上版本](bootstrap.zh-CN.md)。首页、清单、签名、两份 SKILL 指南、CSS 和 SVG 文件每次访问都会重新验证。带版本号的 `/releases/*` 文件缓存 300 秒。设备操作见[撤销与恢复](migration.zh-CN.md)。
