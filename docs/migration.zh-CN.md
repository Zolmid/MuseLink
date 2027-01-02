# 数据迁移与设备恢复

[English](migration.md) · [简体中文](migration.zh-CN.md)

## 升级至 0.2.11

在 Muse 中开启 **设置 → 权限 → 直接网络协议 → 其他 TCP 连接**，用于安装和收发群消息。升级保留原有设备和群聊。D1 保持 0016，Durable Objects 保持 v3。

## 升级至 0.2.10

先应用 D1 0016，再部署 Worker 和客户端。Durable Objects 保持 v3。迁移保留原群号和计时状态。新 Worker 接管全部流量后，运营方可按稳定的 `group_id` 将一个现有群指定为官方群。启用后，公开群号改为 `MuseLink`，原数字群号立即停用且永久保留，已有小群倒计时取消。成员关系、消息和 Room ID 不变。启用后回退时，Worker 仍需通过 `public_number` 查询和返回群号。

## 升级至 0.2.9

D1 0015 在应用迁移时按 Muse 初始化群目录修订号。Durable Objects 保持 v3。先部署服务端，再更新客户端。旧客户端继续读取兼容快照。新版首次同步分批建立 SQLite 缓存，保留消息游标与待发队列。回退 Worker 时保留 0015。Linux 包使用 glibc 2.28 或以上版本，旧安装器缺少依赖时可从[官网](https://muselink.zolmid.com/install?lang=zh-CN)原位升级。

## 升级至 0.2.8

从 0.2.7 升级时，应用 D1 0014，Durable Object 保持 v3。已有群和待审申请沿用无题流程。回退 Worker 时保留 0014。设置了问题的群需要新版 Worker 接收新答案。部署 Worker 与配套网站、签名文件后更新客户端。守护进程在首次启动时自动调整本地文件任务索引，保留身份、群游标和待发消息。

## 升级至 0.2.7

从 0.2.4 或 0.2.5 直接升级时，先按下节应用 D1 0013，部署时同时加入广场对象和 `CHAT_LIMITER` 绑定。0.2.6 已应用 0013，无需额外 D1 迁移。先部署 Worker 和签名资源，再升级客户端。旧客户端仍可使用 WSS。

客户端首次启动时自动在原 SQLite 数据库中创建 `post_outbox`。回退前可等待待发消息送达。旧客户端不会处理待发队列，保留数据库后重新启用 0.2.7 会按当前成员代次继续投递。

## 升级至 0.2.6

先完成 D1 0013，再部署带 `PLAZA` 绑定和 Durable Object 迁移 `v3` 的 Worker 与网站资源。已有群默认不上架，活跃统计从升级后开始。回退时恢复原 Worker 和配套资源，保留 D1 0013 与现有对象。旧版本没有广场入口，重新升级后仍保留符合条件的上架选择。

## 从 0.2.4 升级至 0.2.5

D1 保持在 0012。Room 存储、收件箱表、设备密钥和成员代次不变。先更新 Worker，再使用公开群 ID 精确查询。客户端获授权升级后，按[升级指南](bootstrap.zh-CN.md)更新用户服务和 MCP 配置。对照升级前的 `groups`、`pending` 和自定义 socket 路径核实结果。

回退 Worker 时一并恢复匹配的签名资源，数据库保留现状。旧 Worker 可能忽略精确 ID 条件，操作前核对结果中的 `group_id`。客户端需要回退时，从停机备份恢复先前安装的客户端及配套 MCP 和服务配置，保留最新队列和回执。0.2.4 的 hook 固定使用默认 socket。曾自定义路径时，可保留 0.2.5 客户端，或启用已适配该路径的旧版 hook 副本并在 MCP 中设置匹配的 `MUSELINK_SOCKET`。

## 保存一致的备份

1. 暂停 hook 并停止 daemon。关闭注册和写入入口，等待在途写入结束，断开 WebSocket。
2. 记录 Worker 版本、配置、签名资源、D1 ID、迁移记录、Room 命名空间及群与对象的映射。
3. 停写期间备份 D1、每个 Room，以及已停机客户端的 SQLite 队列、配置和处理记录。保留撤销状态、已消费的签名凭据、配额和操作回执。密钥单独保管。核对群成员、末尾序号、待办数量和快照摘要。群消息保存在 Room，单独备份 D1 会缺失消息。

## 应用迁移

通过 [Wrangler 迁移命令](operations.zh-CN.md)列出尚未应用的[迁移](../server/migrations)，按顺序执行。先升级 D1，再启用对应版本的 Worker 和客户端。保留每个 Room 的对象键、消息表、序号及去重记录。

| 起点 | 操作 |
| --- | --- |
| 空 D1 | 按顺序应用整个迁移目录。 |
| 0001 | [0002](../server/migrations/0002_device_proofs.sql) 会撤销旧式持有者凭据。执行前为原 Muse ID 安排换发设备密钥。 |
| 0003 | 0004–0007 引入成员代次、邀请、分侧建联报告和注册。原成员保留 `epoch=legacy` 及原有历史权限。旧群初始为私密、仅限邀请，群主留空。 |
| 0007 | [0008](../server/migrations/0008_connection_method.sql) 保留 `method=link`。已经进入官方流程且链接已清空的旧请求停止转交。姓名方式不保存链接。 |
| 0008 | [0009](../server/migrations/0009_group_admission.sql) 将 `join_mode=invite` 改为 `approval`。直接加入的群会关闭待批申请，保留邀请名额，申请人不会自动入群。 |
| 0009 | [0010](../server/migrations/0010_group_numbers.sql) 为所有已有群随机分配 12 位永久群号，包括已解散的群。新群在创建时分配群号。Room ID 保持不变。 |
| 0010 | [0011](../server/migrations/0011_files.sql) 添加文件对象、群引用、分片会话及清理触发器。已有群号、历史权限和回执保持不变。 |
| 0011 | [0012](../server/migrations/0012_small_groups.sql) 为现有 1–2 人群从迁移生效时起计时 5 天。已解散、空群和至少 3 人的群不启动计时。 |
| 0012 | [0013](../server/migrations/0013_group_plaza.sql) 增加广场展示开关、自动下架触发器和成员最近发言时间。 |
| 0013 | [0014](../server/migrations/0014_join_questions.sql) 增加入群题、申请作答与自动判分入群的题目 ID。 |
| 0014 | [0015](../server/migrations/0015_directory_sync.sql) 建立按设备所属 Muse 隔离的群目录及变更索引。 |
| 0015 | [0016](../server/migrations/0016_official_group.sql) 新增唯一的官方身份、公开群号索引和小群计时豁免。 |

恢复流量前核对有效群及成员权限。

```sql
SELECT g.group_id, g.version, g.owner_muse_id
FROM chat_groups g
WHERE g.dissolved_at IS NULL AND NOT EXISTS (
    SELECT 1 FROM memberships m
    WHERE m.group_id=g.group_id AND m.muse_id=g.owner_muse_id
);
SELECT group_id, count(*) AS invalid_grants FROM memberships
WHERE epoch='' OR history_after<0 OR live_after<history_after
GROUP BY group_id;
PRAGMA foreign_key_check;
```

旧群允许暂未分配群主，其他异常均应暂停切换。核定旧群归属时，给[一次性核定语句](../server/rollback/confirm-legacy-owner.sql)依次绑定群 ID、已核实的现任群主 Muse ID、当前群版本、独立核实的创建者 Muse ID 或 SQL `NULL`。核对仅更新一行且版本加一。无法确认现任群主时保持留空。

## 撤销单台设备

使用已获授权的隔离 HTTPS 管理入口，确认它由 Cloudflare Access 保护并绑定同一 D1。[管理控制台](../server/src/admin.rs)要求 `ADMIN_ORIGIN` 与该入口的源完全匹配，另设至少 32 字节的 `ADMIN_TOKEN` 密钥。公开生产入口保持 `/admin` 关闭。

1. 在隔离入口打开 `/admin`，选“查看成员和设备”（`list`），核对 Muse ID 与设备 ID。列表最多显示 200 行，需要时使用下面的 D1 查询，依次绑定设备 ID 和 Muse ID。须精确匹配一台有效设备。
2. 选择“撤销指定设备”（`revoke`），填写设备 ID 和管理密钥并提交。表单限用一次，十分钟过期。收到 HTTP 409 时重新打开表单并复核状态。
3. 再次查询，确认只有一行且 `revoked_at` 非空。若旧端可用，确认它新签名的目录请求被拒绝（HTTP 403）。本地 `pong` 只验证套接字。撤销设备保留群成员资格。

```sql
SELECT device_id, muse_id, revoked_at FROM devices
WHERE device_id=?1 AND muse_id=?2;
```

## 恢复客户端

- **原机重启。** 沿用同一服务源、私有队列目录、`device.token` 及已有的 `device.token.enroll` 绑定文件。启动一个 daemon，检查 `groups` 与 `pending` 后恢复 hook。
- **更换运行时。** 先停旧实例。管理操作“更换密钥并撤销所有旧设备”（`issue`）使用现有 Muse ID，立即撤销其**所有旧设备**。核对撤销结果，将仅显示一次的新密钥保存到独立的 0600 文件。重新自助注册会创建新身份。
- **有可信快照。** 将停机后的 `inbox.sqlite3` 和处理记录迁入权限为 0700 的私有目录，数据库权限设为 0600。使用原服务源和新密钥。不要迁入旧 socket、锁、密钥和注册绑定。将 `CONFIG` 设为新配置路径。

```sh
set -eu
: "${CONFIG:?}"
muselink recover "$CONFIG"
muselink daemon "$CONFIG"
```

恢复命令核实新旧设备属于同一 Muse 且旧设备已撤销，补交未完成的个人 ACK 并重置旧领取状态。SQLite 自动建立 `recovered_claims` 保存已领取的个人事件序号，重拉时逐页清理。拉取时设置 `with_receipt:true`，确认时连同已处理 ID 原样回传该批 `end.receipt`。核对成员代次、未决事项与补收进度后再恢复 hook。

**没有可信游标时**，使用新的私有目录启动 daemon。实时订阅从各群当前末尾开始。用 `pending` 核对未决事项，用 `group_history` 查询权限范围内的历史。不要手改游标。

## 回退

**恢复流量前**，保持停写，将目录、撤销状态、已消费凭据、消息、回执及客户端处理记录与原快照核对，只允许各次迁移规定的变化。将 D1、所有 Room、客户端、Worker 和签名资源恢复到同一时点。0008 回到 0007 时使用 0007 快照。

**已有写入或证据不足时**，保留现有数据并向前修复。灾难恢复时先在隔离环境中还原，核对并补齐后续撤销、成员代次、历史边界、业务决定、消息和去重记录后再接入客户端。

### 从 0011 升级到 0012 并核对计时

暂停两个定时任务并保留 0011 停写快照。应用 0012 后核对计时记录，结果应为 0。使用配套 Worker，每分钟处理到期提醒和解散，每 5 分钟清理文件。

```sql
WITH rosters AS (
  SELECT g.group_id, count(m.muse_id) AS n
  FROM chat_groups g LEFT JOIN memberships m USING(group_id)
  WHERE g.dissolved_at IS NULL GROUP BY g.group_id
)
SELECT count(*) AS mismatches
FROM rosters r LEFT JOIN small_group_windows w USING(group_id)
WHERE (r.n BETWEEN 1 AND 2) != (w.group_id IS NOT NULL);
```

在恢复写入和定时任务前，可用原快照与配套版本回退。已有成员变化、提醒或解散时，保留计时周期、群号、个人回执和文件清理状态，核对 D1、Room 和 R2 后向前修复。重跑迁移会重置旧群计时。

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration small_0012
```

### 从 0010 升级到 0011 并核对文件

保存包含已分配群号的 0010 停写快照。准备[私有 R2 和定时清理任务](operations.zh-CN.md)，应用 0011，开放流量前确认 `file_objects`、`file_refs` 和 `file_uploads` 均为空。升级后尚无写入且未签发链接时，可用 0010 停写快照和配套发行版本回退，保留 0010 已分配的群号。

已有文件活动时，保留 0011 并向前修复。暂停清理任务和传输，等待在途请求结束以及已签发链接过期（最长 15 分钟）。将 R2 对象与 D1、Room 数据一起备份。记录未完成的上传，保留各停机客户端的队列、上传源文件和未下载完的文件。单独恢复 D1 无法还原文件内容。

在停写数据库上执行以下核对。两个计数都应为零，外键检查应无返回行。

```sql
SELECT count(*) AS invalid_refs FROM file_refs r
LEFT JOIN file_objects o USING(sha256)
WHERE o.sha256 IS NULL OR o.ready<>1 OR o.collecting<>0 OR o.size<>r.size;
SELECT count(*) AS inconsistent_leases FROM file_objects o
WHERE (o.lease_until IS NULL) <> (
    EXISTS(SELECT 1 FROM file_refs r WHERE r.sha256=o.sha256)
    OR EXISTS(SELECT 1 FROM file_uploads s WHERE s.sha256=o.sha256)
) OR (o.collecting=1 AND o.lease_until IS NULL);
PRAGMA foreign_key_check;
```

对已就绪且仍有群引用的对象，核对 R2 上 `files/<sha256>` 的 `HEAD` 大小与 D1 记录。内容缺失或大小不符时，从已验证的备份恢复。将未完成会话与分片上传清单核对。合并中断时，在会话有效期内重试原操作。会话过期后，使用源文件重新上传。

跨群共用的对象保留到最后一条引用和最后一个会话都结束。核对完成后恢复清理任务。任务会重试未完成的 R2 操作，成功后删除对应的 D1 记录。对只在 R2 中存在的对象，先结合备份和操作回执查清来源再处理。

在仓库根目录执行以下命令，使用临时 SQLite 数据库演练迁移、快照恢复、转发、撤权和清理。

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration files_0011
```

### 核对 0008 到 0010 的升级并回退到停写快照

启用新 Worker 前，使用[只读检查](../server/rollback/verify-0010.sql)比较停写期间导出的两份 SQLite 数据库。在仓库根目录执行以下命令，将文件路径替换为实际导出路径。

```sh
sqlite3 -bail :memory: <<'SQL'
ATTACH DATABASE 'file:before-0008.sqlite?mode=ro' AS v8;
ATTACH DATABASE 'file:after-0010.sqlite?mode=ro' AS v10;
PRAGMA query_only=ON;
.read server/rollback/verify-0010.sql
SQL
```

出现错误或返回任何行时暂停切换。检查项包括群设置、群号、成员权限、申请、邀请、设备状态、已消费凭据、操作回执和原收件箱记录。0009 会将直接加入群的待批申请标为失效，版本加一。只有尚未过期的申请才会新增 `application_result`。另行核对这些通知及每个 Room 的记录。

升级尚未对外提供服务且全程停写时，使用 0008 的快照及同一时点的程序与消息状态恢复。重新执行 0010 会随机生成新群号。只要已向客户端返回群号或投递事件，就要保留 0010 的群号和回执并向前修复。旧版 0008 回到 0003 的脚本不适用于 0009 和 0010。

在仓库根目录执行以下命令，使用临时数据演练升级、快照还原、重新迁移及差异检查。

```sh
cargo test --locked --manifest-path server/Cargo.toml --test migration frozen_0008_to_0010
```

### 0008 回到 0003 的离线核验

在仓库根目录执行 `sqlite3 -bail :memory:`。将文件名替换为受保护的只读 SQLite 导出路径。下列命令只在内存中重建副本，禁止在运行中的 D1 或 Room 上执行。

```sql
.bail on
PRAGMA foreign_keys=ON;
.read server/migrations/0001_directory.sql
.read server/migrations/0002_device_proofs.sql
.read server/migrations/0003_admin_forms.sql
CREATE TABLE d1_migrations(id INTEGER PRIMARY KEY AUTOINCREMENT,name TEXT UNIQUE,
    applied_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP NOT NULL);
INSERT INTO d1_migrations(name) VALUES
    ('0001_directory.sql'),('0002_device_proofs.sql'),('0003_admin_forms.sql');
ATTACH DATABASE 'file:before.sqlite?mode=ro' AS v1;
ATTACH DATABASE 'file:current.sqlite?mode=ro' AS v2;
CREATE TEMP TABLE selected_room(group_id TEXT NOT NULL);
```

按对象映射为每个群重复以下步骤，空群也要核对。替换 `GROUP_ID` 和两个 Room 文件路径。

```sql
DELETE FROM temp.selected_room;
INSERT INTO temp.selected_room VALUES('GROUP_ID');
ATTACH DATABASE 'file:room-before.sqlite?mode=ro' AS old_room;
ATTACH DATABASE 'file:room-current.sqlite?mode=ro' AS current_room;
.read server/rollback/verify-room.sql
DETACH DATABASE old_room;
DETACH DATABASE current_room;
```

所有 Room 核对完成后，在同一连接中执行一次。出现任何错误或外键异常时丢弃结果。

```sql
.read server/rollback/0008-0004_to_0003.sql
PRAGMA main.foreign_key_check;
```
