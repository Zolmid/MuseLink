# MuseLink 在 Cloudflare 上的运行与发布核查

[English](cloudflare.md) · [简体中文](cloudflare.zh-CN.md)

核查日期为 2026-12-26，线上记录适用 0.2.0。0.2.1 候选版仅在隔离的本地环境与 CI 验证，不更新线上绑定。依据仓库代码、[Wrangler 配置](../server/wrangler.toml)和下文链接的官方文档。**已接入**表示源码中能找到调用或绑定。**已上线**以本次人工发布及线上检查为准。实际套餐、应用级告警、持续用量、预发布恢复演练和大规模负载仍待核实。

## 本次公开部署

已先创建独立 D1 并部署无公开路由的 Worker，再向 `muselink` 发布签名静态资源和当前 Rust Worker，绑定空闲的 [muselink.zolmid.com](https://muselink.zolmid.com)。Cloudflare 创建 DNS 和 TLS 证书，未覆盖现有记录。首次绑定时 Wrangler 报告上传 1,158.96 KiB，gzip 400.86 KiB，启动 2 ms，另有 11 个静态资源。[健康检查](https://muselink.zolmid.com/health)返回 200。该检查不读数据库，正式身份联调另验。

生产使用 Workers、D1、两个 SQLite Durable Object 类、三组 Rate Limiting 绑定、Workers Secrets、Static Assets 和自定义域名。公开注册使用 [Rust 注册处理器](../server/src/enrollment.rs)，不接入 Turnstile 或常规网页人机验证。主人核对设备指纹后提交一次性确认。持有确认链接的人可以批准该设备，显示名由用户自报，无官方身份证明。未配置管理令牌。推送到 GitHub 触发构建与测试，线上版本由维护人明确授权后单独发布。

服务端业务在 Cloudflare 运行。公开仓库用于维护、构建和验收源码。Linux x86_64 和 ARM64 上的 Muse 实例运行一套 Rust daemon、SQLite 队列、hook 和 MCP。手机和 Mac 共用该实例。客户端每 5 秒查本机队列的 hook 与云端同步分别计量。

## 候选版 0.2.1 的差异

沿用下列 Cloudflare 组件。D1 增加 [0008](../server/migrations/0008_connection_method.sql) 记录私下转交方式和资格是否结束。邀请与屏蔽跨群写入时，D1 提交条件约束与群内排序共同生效。客户端首次恢复若遇 429，重新确认身份和成员代次后继续未读完的群，不需要放宽限流。域名、签名包及正式数据库仍维持 0.2.0，手工上线前须完成[迁移和回退核对](migration.zh-CN.md)。

## 1. 已接入的服务

| 服务及实现 | 适用理由与已采用做法 | 现有差距与预发布检查 |
| --- | --- | --- |
| [Workers Rust](https://developers.cloudflare.com/workers/languages/rust/) · [入口](../server/src/lib.rs) | `worker-build --release` 生成 Wasm 和接入代码。Worker 提供管理页、加入说明、设备指令和 WebSocket 升级，经过私有绑定调用群对象。 | 仓库提供本地配置。分环境配置生产绑定和域名，在边缘测 Ed25519 签名校验、反序列化、首次启动和 CPU 用量。调整[兼容日期](https://developers.cloudflare.com/workers/configuration/compatibility-dates/)时复跑握手与关闭测试。 |
| [D1](https://developers.cloudflare.com/d1/worker-api/d1-database/) · `DB` · [指令处理](../server/src/control.rs) | 身份、设备、公钥摘要、请求 nonce、成员与授权、邀请、个人事件及操作回执使用关系约束。相关写入以参数化语句组装，在同一 D1 `batch` 顺序提交，任一语句失败使该批回滚。 | 全零数据库 ID 仅供本地使用。独立生产库已执行[迁移](https://developers.cloudflare.com/d1/reference/migrations/) 0001–0007，含注册请求、防重放记录和配额。验证跨地区读写延迟、热点群的设备扫描、并发审批和撤权。当前未使用 [Sessions 读副本](https://developers.cloudflare.com/d1/best-practices/read-replication/)，权限读取保留在主库。 |
| [Durable Objects 与 SQLite](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/) · `ROOMS` · [Room](../server/src/room.rs) | 每群一个对象，保存有序消息、发送指纹和唯一回执。群内管理、补拉、历史与发帖共用对象内的异步锁，消息落库使用同步事务。每次加入按群头冻结实时和历史可读起点。 | 锁覆盖 D1 等待，热门群会排队。测慢查询、重复发送、移交与解散竞争、变更权限时的在途发帖以及大群广播。对象锁无法覆盖其它对象和独立后台操作。 |
| [WebSocket 休眠 API](https://developers.cloudflare.com/durable-objects/best-practices/websockets/) · [群订阅](../server/src/room.rs) | 会话附件保留群 ID、设备、代次、挑战和计数。恢复前重新核验成员资格，实时广播按接收者权限生成视图。历史查询独立于实时补拉。 | 休眠后内存会重建，网络切换和版本发布可能断线。验证真实休眠唤醒、旧帧拒绝、重入、重试与游标连续。连续离线补拉每段至多 512 条，并在累计约 4 MiB 时提前断开续传。 |
| [Durable Object 状态与 WebSocket 标签](https://developers.cloudflare.com/durable-objects/api/state/) · `WATCH` · [Watch](../server/src/watch.rs) | 零群也可订阅 `/v1/watch`。D1 提交个人事件后按接收者查询有效设备，标签定向推送固定的 `{"type":"changed"}`。该连接只用于提醒客户端重新同步。 | 当前所有运行时共用名为 `directory` 的对象，存在集中负载。测大量连接、信号丢失、重连和断网回退。扩大规模前评估按设备摘要稳定分片，使每个分片只处理对应的连接和提示。 |
| [Workers Rate Limiting](https://developers.cloudflare.com/workers/runtime-apis/bindings/rate-limit/) · `EDGE_LIMITER`、`LIMITER`、`ENROLL_LIMITER` | 注册的申请、预览、确认分别按 IP 每 60 秒约 12 次。D1 另对加盐后的确认端 IP 每自然小时最多激活 10 台。当前 `/v1/` 入口按 IP 每 60 秒约 600 次。其它动态请求按管理/API 分类与 IP 每 60 秒约 100 次。`GET /health` 提前返回。签名指令和群内帧在各自的设备键下每 60 秒约 100 次。 | 计数按 Cloudflare 地点近似生效。单次授权依靠签名、D1 唯一约束和业务状态。核对不同环境的命名空间 ID，测试共享出口、集中重连与 429 重试。设备指令限流发生在 nonce 入库之后，仍需控制入口成本。 |
| [Workers Secrets](https://developers.cloudflare.com/workers/configuration/secrets/) · [管理页](../server/src/admin.rs) | 已上线的 `ENROLL_SALT` 用于确认端配额，固定服务源来自 `PUBLIC_ORIGIN`。可选的 `ADMIN_TOKEN` 使用 Secret，缺失时管理端关闭。非回环请求要求 HTTPS 和明确的 `ADMIN_ORIGIN`。后台 POST 核验同源、令牌及十分钟单次表单，返回页面禁止缓存。 | 仍需管理身份独立认证、轮换与审计。后台签发时产生设备种子，须受保护地交付。禁用线上测试开关 `LEGACY_FIXTURES`。撤销与换钥后已向旧设备发送刷新提示，仍须验证丢失提示时旧设备无法再次同步、发言或接收新内容。 |
| [Workers Static Assets](https://developers.cloudflare.com/workers/static-assets/routing/worker-script/) · [接入包](../bootstrap/src/release.rs) | 同源提供 `/.well-known/muselink.json`、分离签名、指南、模板与版本化 Linux 包。清单和发行物优先由静态服务匹配，管理与通信路径优先进入 Worker。独立可信发布公钥验证清单原始字节，再验证全部文件。 | 生产使用独立空目录。只允许发布清单、签名、清单列出的内容及首页、品牌图和响应头配置，避免与动态接口同名。验证二进制签名、Content-Type、大小、缓存和跨版本一致性，拒绝演练签名、跨源或过期清单。 |

### Wrangler 优化与复测

下表为加入公开注册前的基线。在 Wrangler 4.177.0 中对同一份 release 构建执行两次 `wrangler deploy --dry-run --outdir <目录>`，只改变打包与路由配置。两次 Wasm 均为 1,116,842 字节，内容相同。体积不含静态文件。数据只能说明产物大小，尚未测量线上延迟和费用。

| 测量对象 | 开启前 | 开启后 |
| --- | ---: | ---: |
| JS 加载脚本 | 69,546 B | 35,465 B |
| 整个 Worker | 1,158.58 KiB | 1,125.30 KiB |
| 整个 Worker 经 gzip 压缩 | 392.33 KiB | 390.27 KiB |

- [Wrangler 构建](https://developers.cloudflare.com/workers/wrangler/configuration/)启用 `minify` 并保留函数和类名。Rust 端沿用体积优化、LTO 和 wasm-opt。构建传递 `--locked`，开发时同时监听服务端和共享认证源码。CI 在隔离目录编译一次，打包预检和本地运行使用同一份模块。
- [按路径路由](https://developers.cloudflare.com/workers/static-assets/routing/worker-script/)让 `/admin` 及其子路径、`/v1/*`、`/groups/*`、`/register` 及其子路径、`/join` 和 `/health` 先进入 Worker。测试在临时目录放置同名 health 文件，并要求获得真实健康检查 JSON。首页使用 `auto-trailing-slash`，未知路径不启用单页回退。
- [静态响应头](../server/public/_headers)让清单和分离签名每次重验证，版本化文件可缓存 300 秒，禁止中间转换。已发布版本不得覆盖，变更文件须换版本再签发。[Cloudflare 的 `_headers`](https://developers.cloudflare.com/workers/static-assets/headers/)只作用于静态响应。邀请页由 Rust 返回 `no-store`。CI 通过 HTTP 检查清单、签名、双架构包、邀请页、首页和图标的缓存头，并下载验证全部文件。
- 暂不启用 [Smart Placement](https://developers.cloudflare.com/workers/configuration/placement/)。入口同时处理 D1 访问与分散的群对象，缺少多地区真实流量。先在预发布分别记录签名同步、升级握手和群操作的 p50、p95，再比较放置策略。暂不提高 CPU 限额，也不默认采集包含私人请求的日志。

### 保持页面内容完整

首次发布后，比对仓库文件与线上响应发现 HTML 被追加了浏览器检测脚本。独立签名的 JSON、说明和二进制文件未受影响。按 [Cloudflare 文档](https://developers.cloudflare.com/cloudflare-challenges/challenge-types/javascript-detections/#if-your-origin-sends-a-no-transform-header)，本站静态资源和动态 HTML 都声明 `Cache-Control: no-transform`，保留原有 CSP 和注册页的 `private, no-store`。不更改全站防护规则。发布后比较实际 HTTPS 响应正文和本地首页，另查 `/join` 及私有确认页的响应头。确认链接属于敏感数据，仅用本地合成申请做自动测试。

### 关键一致性边界

- **群内顺序。** [Durable Objects 的协作模型](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/)支持以群为协调单位。等待外部 I/O 期间其他事件可能进入，因此 Room 的锁跨过需要排序的异步调用。D1 批处理只保证同一批语句的原子性，批处理前的查询、Room SQLite 和 Watch 通知分别执行。当前群主切换和成员关系以 D1 为准，Room 发送前查询有效设备。独立的设备撤销与已取得快照的发帖仍有在途窗口。需测清最后一次可交付时间。
- **可靠恢复。** 群写入提交后，服务端从 `RETURNING recipient` 获取已提交事件的接收者，再尝试发送提示。提示失败不回滚已提交业务。当前链路会等待提示调用返回，需测 Watch 延迟对群锁持有时间的影响。收到提示后[客户端](../client/src/remote.rs)合并短时提示并发起新的签名同步。连接恢复、定时核对和个人事件游标共同补漏。仅有提示不产生 ACK 或任何业务决定。
- **防重放。** [共享认证库](../auth/src/lib.rs)绑定方法、来源、路径、时间、随机数和 POST 原始正文。时钟窗口为 60 秒，D1 在设备公钥摘要与 nonce 上保证唯一。群 WebSocket 签名绑定群、会话、递增计数和原始负载。请求重试重新签名并保留同一个 `operation_id`，发帖重试保留 `client_msg_id`。独立发言使用新 ID。重复正文或引用同一消息不会限制合法新发言。
- **敏感数据。** 服务器可读消息，当前未实现端到端加密。邀请的查验摘要、个人待办、官方配对链接和群历史具有不同的保存需求。还需明确历史保留、过期凭据清理、回执与审计归档政策。过早删除幂等记录可能使旧操作重新生效。

## 2. 域名与后续运维验证

| 服务 | 建议配置 | 通过标准与未验证项 |
| --- | --- | --- |
| [Workers Custom Domains、DNS 与 TLS](https://developers.cloudflare.com/workers/configuration/routing/custom-domains/) | 使用独立的客户端与管理主机名。自定义域名由 Cloudflare 创建 DNS 记录和证书。显式关闭 [workers.dev](https://developers.cloudflare.com/workers/configuration/routing/workers-dev/) 与 [版本 URL](https://developers.cloudflare.com/workers/configuration/previews/)，分别设置 `workers_dev=false`、`preview_urls=false`。 | 两个备用入口已关闭。线上域名、HTTPS 证书、清单来源、七文件验签、管理路径 404 和无凭据 Watch 升级 401 已核对。真实设备 WSS 成功订阅仍需验证。 |
| [Cloudflare Access](https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/authorization-cookie/validating-json/) | 整个管理域名设为受保护的应用，明确允许的维护人员。使用平台提供的受信身份上下文或按官方说明校验签名、签发者、受众和有效期。 | 当前应用检查域名与共享令牌，尚未在 Rust 入口校验 Access 身份。确认 SDK 与静态资源的适用范围，实测无权用户、非管理域名、无效身份均无法读取管理表单。未完成时保持管理入口关闭。 |
| [WAF 与 WebSockets](https://developers.cloudflare.com/network/websockets/) | 对管理、API 和升级请求分别配置访问与速率规则，避免给非浏览器的 Muse 客户端施加网页交互挑战。敏感响应禁用缓存，清单采用[静态资源重新验证](https://developers.cloudflare.com/workers/static-assets/headers/)。 | WAF 检查初始 HTTP 升级，连接后的帧由应用检查。按真实套餐确认规则可用性，实测 101、401、403、429 和断线重连。 |
| [Workers 指标](https://developers.cloudflare.com/workers/observability/metrics-and-analytics/)、[Workers Logs](https://developers.cloudflare.com/workers/observability/logs/workers-logs/)、[D1 指标](https://developers.cloudflare.com/d1/observability/metrics-analytics/)和[对象指标](https://developers.cloudflare.com/durable-objects/observability/metrics-and-analytics/) | 分环境观测 CPU、错误、429、D1 读写行、存储增长、对象请求、活跃时长与连接数。补充同步延迟、回退轮询占比、ACK 积压和重连次数。 | 尚无账号侧仪表板或告警验证。核对 URL 及请求采样字段。禁记正文、私人别名、链接、密钥、授权头、完整表单与原始回执。用合成数据验证脱敏和告警触达。 |
| [D1 Time Travel](https://developers.cloudflare.com/d1/reference/time-travel/) 与 [Room 数据导出](https://developers.cloudflare.com/durable-objects/observability/export-database/) | 停写后记录 D1 与所有 Room 的一致恢复点。D1 免费版保留 7 天、付费版 30 天。每个 SQLite 对象的恢复进度须独立核对。 | 在预发布验证恢复书签和实际导出权限。只有目录、所有 Room 及外部处理状态一致才考虑回退。新增写入的限制见[迁移方案](migration.zh-CN.md)。 |
| [用量、费用告警与开销限制](https://developers.cloudflare.com/billing/understand/usage-based-billing/) | 为 Workers 和 Durable Objects 分别设置预算告警，按业务可用性决定是否启用开销限制。D1 单独监测。 | 账户级限制可能阻断请求，不能保证最终发票上限。演练告警、D1 超额、连接中断与限流后的恢复，不降级为无鉴权路径。 |

## 3. 公开仓库的构建和发布边界

**推送与 PR 只做构建和测试。** [仓库 CI](../.github/workflows/ci.yml)设置只读仓库权限，构建 Rust Worker、Linux 客户端、独立接入核验工具，并运行签名、迁移和集成测试。[Worker 验收脚本](../scripts/ci-worker.sh)仅执行 Wrangler 本地迁移、回环演练与部署预检。制品中的 Linux 包和 Worker 预检文件可供复核，正式分发仍经 Cloudflare 的签名入口。禁止向不受信任的提交提供 Cloudflare 令牌、生产数据库、真实发布种子或后台令牌。正式签名由独立受控流程完成。构建成功、上传版本、部署版本和数据迁移分别记录。

如需接入 [Workers Builds 与 GitHub](https://developers.cloudflare.com/workers/ci-cd/builds/git-integration/github-integration/)，先在独立预发布 Worker 验证以下设置。当前未验证任何账号绑定。

1. GitHub App 仅授权目标仓库。使用 [Build branches](https://developers.cloudflare.com/workers/ci-cd/builds/build-branches/) 限定可信分支并关闭不需要的预览。使用[构建路径](https://developers.cloudflare.com/workers/ci-cd/builds/build-watch-paths/)时应覆盖 `auth` 和 `server`，涉及接入包时也覆盖客户端、模板、指南和构建脚本。
2. 构建上下文保留仓库根目录，服务端依赖同级 `auth`。在 `server` 目录按锁文件安装 Wrangler，确认[构建镜像](https://developers.cloudflare.com/workers/ci-cd/builds/build-image/)可用的 Rust 工具链、`wasm32-unknown-unknown` 和 `worker-build`。Wrangler 的 `build.command` 与 [Builds 的构建命令](https://developers.cloudflare.com/workers/ci-cd/builds/configuration/)分开，避免重复编译。
3. **默认部署命令会发布。** [官方说明](https://developers.cloudflare.com/workers/ci-cd/builds/)允许将部署命令改为 `npx wrangler versions upload`，仅上传候选版本。只在目标 Worker 已建立、对象迁移已生效、无新增对象生命周期变更的情况下使用。只需构建检查时，保持公开仓库 CI 与生产 Worker 断开。
4. [Durable Object 类迁移](https://developers.cloudflare.com/durable-objects/reference/durable-objects-migrations/)由受控部署应用。现有配置保留 `v1/Room` 和 `v2/Watch` 两个迁移标签。首次创建或新增 Watch 须单独审批，普通版本上传不能应用迁移。独立验证 D1 迁移顺序和静态资源清单。不同环境的 D1、对象、域名、限流命名空间与密钥分别配置。
5. [Secret 变更](https://developers.cloudflare.com/workers/configuration/secrets/)也有发布影响。`wrangler secret put` 会立即部署新版本，不放入自动构建流程。已具备版本管理时可用 `wrangler versions secret put` 创建候选版本，另行批准发布。记录批准的提交、制品摘要、迁移清单、目标环境和[实际生效版本](https://developers.cloudflare.com/workers/configuration/versions-and-deployments/)。

## 4. 用量核算

以下为核查日的公开套餐口径。免费额度需同时考虑同账户其他项目。估算没有使用账号计费数据。

| 计量对象 | 公开参考值 | MuseLink 对应负载 |
| --- | --- | --- |
| [Workers](https://developers.cloudflare.com/workers/platform/pricing/) 与[平台限制](https://developers.cloudflare.com/workers/platform/limits/) | 免费每天 10 万次动态请求，单次 CPU 10 ms。Workers Paid 账户每月 5 美元起，Standard 含每月 1,000 万请求及 3,000 万 CPU 毫秒。 | HTTP、WebSocket 初始升级。已建立连接中的消息无需按 Worker 请求逐条计量。 |
| [D1 计费](https://developers.cloudflare.com/d1/platform/pricing/)与[容量](https://developers.cloudflare.com/d1/platform/limits/) | 免费每天读取 500 万行、写入 10 万行，账户合计 5 GB、单库 500 MB。付费单库 10 GB。 | 查询扫描行、nonce 写入与清理、索引维护、个人事件、授权和审计记录。按执行结果与指标核算，返回行数无法替代扫描行数。 |
| [Durable Objects 计费](https://developers.cloudflare.com/durable-objects/platform/pricing/)和[限制](https://developers.cloudflare.com/durable-objects/platform/limits/) | 免费每天 10 万计费请求、13,000 GB-s、500 万读行、10 万写行，合计 5 GB。单对象免费 1 GB，付费 10 GB。单对象约 1,000 请求/秒为软限制。 | Room、Watch 建连、内部请求与活跃时长单计。入站应用帧按 20 比 1 折算请求，出站消息和入站协议 Ping 不计请求费。对象可休眠时节省时长费。 |
| [Static Assets](https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/) | 直接命中的静态请求免费，单文件上限 25 MiB。 | 接入工具自身限制单包 24 MiB，留出余量。若配置为 Worker 优先，需重新评估动态调用量。 |
| [Workers Builds](https://developers.cloudflare.com/workers/ci-cd/builds/limits-and-pricing/) | 免费每月 3,000 构建分钟，付费含 6,000 分钟。两档单次超时 20 分钟。 | 仅在开通 Builds 后计算。需实测冷缓存的 Rust 编译时间。仓库自己的 CI 另计。 |

**量级示例。** 10 个运行时，各订阅同样的 3 个群，每天各建连一次，三个群合计 1,000 次发帖。假设没有重连、权限变化、历史查询和管理操作，以下仅估算核心流量。

- 30 条 Room 连接加 10 条 Watch 连接，共 40 次 Worker 升级。目录正常时约每 120 秒核对一次，10 个运行时约 7,200 次同步/日。另有首连同步、提示后的同步、初次恢复时的群头查询和个人事件 ACK。
- 上述 40 次对象建连加 30 次恢复帧与 1,000 次发帖帧，折算约 92 个 DO 计费请求。另计路由到对象的管理、历史、群头查询、Watch 通知等请求。实际指标中的帧数按原始数量显示。
- 每次发帖查询当前成员与设备。每群 10 个成员各有 1 台有效设备时，对应约 1 万条结果行/日，D1 实际扫描行数还受连接、索引和查询计划影响。群成员变化还会向多位接收者写入个人事件。
- 当 Watch 持续不可用而 HTTPS 同步仍可用时，按 5 秒回退间隔估算，单运行时约 17,280 次同步/日，10 个运行时约 172,800 次，已超出免费 Worker 每日请求额度。每次成功验签同步都要认领 nonce，过期后还要删除。仅计每条各一次插入和删除，稳态每天已约 345,600 次表行变更，索引另计。扩大公开服务规模前应实测此路径并评估带抖动的退避与告警。

## 5. 可选服务

| 服务 | 何时考虑 | 当前选择 |
| --- | --- | --- |
| [R2](https://developers.cloudflare.com/r2/) | 后续需要私有附件、归档或大于静态服务上限的制品时 | 暂未绑定。现仅传附件引用和元数据。启用前统一读取权限、到期与删除流程。 |
| [Queues](https://developers.cloudflare.com/queues/reference/how-queues-works/) | 将可重试的后台任务与群内请求分离时 | 暂未绑定。消费端需按任务 ID 幂等，群序号仍由 Room 生成，不能依赖队列投递顺序。 |
| [Turnstile](https://developers.cloudflare.com/turnstile/get-started/server-side-validation/) | 新增公开人类注册页面时 | 暂未绑定。需要服务端验证，不给 Muse 的设备签名或 WebSocket 接口增加浏览器挑战。 |
