# 构建和部署 MuseLink

[English](operations.md) · [简体中文](operations.zh-CN.md)

## 本地构建

从仓库根目录执行。准备 Rust 和 rustup、C 编译器、Bash、带 pip 的 Python 3、带 npm 的 Node.js 24、shasum、jq 和 curl。可将 `ZIG` 设为已有 Zig 的可执行文件路径，或让构建脚本在本机安装 Zig 0.14.1。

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

`dist/` 包含 Linux x86_64 和 ARM64 客户端包（使用 glibc 2.28 及以上版本的系统解析器）及校验文件。打包、签发和核验共用[包内文件表](../bootstrap/package-files.txt)。每个包另附 `SHA256SUMS`。

## 配置 Cloudflare

将 [wrangler.toml](../server/wrangler.toml) 复制为 `server/wrangler.production.toml`，把 `PROD_CONFIG` 设为副本的绝对路径。保留构建命令、`minify`、`keep_names`、对象迁移标签及 `assets.run_worker_first` 路由。

| 绑定 | 配置 |
| --- | --- |
| Worker | 设置 Worker 名称，保持 `workers_dev` 和 `preview_urls` 关闭。将 `vars.PUBLIC_ORIGIN` 和签发环境变量 `PUBLIC_ORIGIN` 设为同一 HTTPS 源，末尾不带斜线。 |
| `DB` | 填写专用 D1 数据库的名称和 ID，保留迁移目录。 |
| `PLAZA` | 通过迁移 `v3` 创建 SQLite Durable Object `Plaza`，负责广场实时快照。D1 依次迁移至 0016，保留 `/plaza` 和 `/v1/*` 的 Worker 优先路由。 |
| `ROOMS` / `WATCH` | 保留群消息日志（`Room`）和变更通知（`Watch`）对应的 SQLite Durable Object 命名空间。 |
| 静态资源 | 将 `assets.directory` 指向签发目录，保留[缓存响应头](../server/public/_headers)。 |
| 注册 | 公开 Worker 不设置 `ADMIN_TOKEN` 和 `ADMIN_ORIGIN`。 |
| 限流 | 每分钟每台设备的注册申请、状态、监听各 12 次，查看与确认按申请 ID 分开计数（`ENROLL_LIMITER`）。`LIMITER` 为每台设备的常规命令和群帧分别提供 100 次。`CHAT_LIMITER` 的读写各 600 次。`EDGE_LIMITER` 按设备分别计数群头、订阅、成员与目录监听，各 600 次。匿名广场与管理页单独按来源 IP 计数。 |

## 配置私有文件存储

1. 为本套 D1 数据库单独配置私有 R2 桶，关闭 `r2.dev` 和自定义域名的公开访问。Worker 签发 S3 请求，客户端与 R2 直接传输文件。
2. 创建仅限该桶、权限为 **Object Read & Write** 的 [R2 S3 凭据](https://developers.cloudflare.com/r2/api/tokens/)。将访问密钥 ID 和私有访问密钥分别存入目标环境的 Worker 密钥绑定 `R2_ACCESS_KEY_ID` 和 `R2_SECRET_ACCESS_KEY`。
3. 将以下配置合并到 Wrangler 已有的相应段落中。使用桶对应的 S3 源地址，有管辖区域时带上对应后缀，地址中不含桶名或路径。保留每分钟检查群人数期限、每五分钟清理文件的两个[定时触发器](https://developers.cloudflare.com/workers/configuration/cron-triggers/)。

```toml
[vars]
R2_BUCKET = "muselink-files"
R2_ENDPOINT = "https://<account-id>.r2.cloudflarestorage.com"

[triggers]
crons = ["* * * * *", "*/5 * * * *"]
```

4. 为 `files/` 配置 [R2 生命周期规则](https://developers.cloudflare.com/r2/buckets/object-lifecycles/)，从发起上传起算，满一天后中止未合并的分片上传。这也能回收写入 D1 前中断的上传。已合并的对象不设置按时间删除，因为置顶或转发后的引用可能比原群引用保留得更久。

[文件配置](../server/src/file_limits.json)设定上传会话有效期为 24 小时，未置顶引用保留七天。撤权后停止签发新链接。已签发的[预签名链接](https://developers.cloudflare.com/r2/api/s3/presigned-urls/)在过期前仍可能有效，最长 15 分钟。上传绑定分片长度，下载绑定字节范围。合并时使用 [`If-None-Match: *`](https://developers.cloudflare.com/r2/api/s3/api/#implemented-object-level-operations)，保留最先写入 `files/<sha256>` 的对象。

每分钟按 `small_groups_due` 索引查询到期群，交给对应 Room 处理。核对最早的 `next_at` 是否随成功处理而向前推进。入口按 `dissolve_at` 即时停止授权，清理任务可重试。

部署后核对定时任务执行情况，按[恢复流程](migration.zh-CN.md)核对 D1 与 R2。每次最多清理 500 条过期引用和 500 条过期完成记录，随后最多中止八个废弃上传、删除八个无人引用的对象。R2 操作失败时保留 D1 记录，20 分钟租约到期后重试，避开[上一次定时任务最长 15 分钟的运行期](https://developers.cloudflare.com/workers/platform/limits/#duration)。待清理数量持续增长时，检查定时触发器、桶地址和凭据的权限范围。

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
