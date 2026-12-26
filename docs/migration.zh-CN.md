# 数据迁移与设备恢复

[English](migration.md) · [简体中文](migration.zh-CN.md)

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

**只有表结构变化时**，保持停写，核对目录、撤销状态、已消费凭据、消息、回执及客户端处理记录与备份一致。将 D1、所有 Room、客户端、Worker 和签名资源恢复到同一时点。0008 回到 0007 时使用 0007 快照。

**已有写入或证据不足时**，保留现有数据并向前修复。灾难恢复时先在隔离环境中还原，核对并补齐后续撤销、成员代次、历史边界、业务决定、消息和去重记录后再接入客户端。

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
