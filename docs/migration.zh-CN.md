# MuseLink 0.1.0 / 0.2.0 → 0.2.1 迁移、换机与回退

[English](migration.md) · [简体中文](migration.zh-CN.md)

**默认仅在隔离的本地环境演练。** 未取得维护者对本次变更的明确授权时，不得进行生产操作。

## 从 0.2.0 升级

0.2.1 为待发布版本。线上 0.2.0 使用 0001–0007。对已应用 0007 的数据库，只需在停写且有一致快照后应用 [0008_connection_method.sql](../server/migrations/0008_connection_method.sql)。使用相同的 D1 与 Room 数据，保留历史请求、身份、配额、已消费签名和操作回执。先升级数据库和服务端，再启用 0.2.1 接入包。当前 CI 只对本地临时库执行这些步骤。

- 老建联请求的方式始终为 `link`，链接已清除不能推断成按姓名发起。已进入官方流程且失去链接的旧事项关闭转交，旧核对结果仍归各自一方。新 `name` 事项禁止存入配对链接。旧版 Muse 运行时不能通过客户端自行猜测新能力，应按签名清单选用相同版本。
- 启动新 daemon 前停用 hook，对停机客户端目录做完整备份。复用已确认的配置及密钥。目录同步会丢弃退群前未处理的普通群广播及其回执，保留本人退出、移除、解散和交接结果。云端的退役占位只推进个人游标。保留当前成员游标和新身份的授权边界。
- 回退至 0.2.0 仅在停写期间、能够证明没有新注册、签名消费、授权变更、投递或队列变化时，恢复 0007 的完整快照及其配套旧 Worker、签名静态资源、Room 和本地目录。尤其不能把姓名路径的待确认事项交给只支持链接的处理器。若已有新写入，保留新数据并修复前进。此项云端恢复尚待外部验证。下方 0003 重建脚本不适用于回退到 0007。

## 从 0.1.0 升级

本方案适用于已安装 D1 迁移 0001–0003 的设备签名版，使用当前 `ROOMS` 命名空间和每群一个 SQLite Room。2026-12-26 已在独立 SQLite 样本上演练。真实 Cloudflare 预发布的数据导出、跨存储一致性、切流和恢复仍待验证。此文档未执行任何远程写入或生产发布。

**回退窗口只持续到首次状态变化。** 注册申请、激活及配额变化、新群、旧群核定群主、读取起点、个人事件、移交、邀请、设备撤销、已消费证明和群内新消息都可能使旧版本不再安全。v0.1 不理解成员代次、历史权限、退群后的队列清理和个人待办。禁止只替换 Worker 或只降级客户端后恢复流量。

## 1. 停写与基线

1. 在独立预发布环境演练。确认 Worker 版本、环境、D1 名称与 ID、迁移清单、Room 命名空间、群 ID 与对象的对应关系、已生效的设备撤销记录。受保护地保留上一版发布物、清单和配置。此前只有 0001 的老库需要先处理 0002 的设备撤销和重新配对，禁止重跑 0002 清空现有签名设备的有效性。
2. 暂停本机 hook 和定时任务，清点在途 worker、部分成功 ACK 和尚未执行的主人决定。关闭注册、确认页与数据端流量，隔离可能存在的旧管理入口（公开生产服务无管理页），阻止新连接，排空在途写入并断开原有 WebSocket。只关闭 HTTP 入口无法证明存量会话全部结束。无法确认已停写时不建立回退基线。
3. 在同一静止区间保存 D1、**每一个 Room**、每个 Muse 的已停机队列、进度、已处理 ID 和配置快照。单独保护密钥，记录备份摘要、时间、每个群的最高序号、成员名册与待办数量。按稳定 ID 对账。D1 的目录里没有 Room 的消息。找不到某个群的数据时保持停写，不能把缺失对象当作空群。
4. 服务端目录保留 `used_proofs` 和 `admin_forms` 的状态。已应用 0007 的实例还要保存待确认注册、注册证明和配额状态，不在日志中记录确认链接。设备种子、发布签名种子与管理令牌分别保管，不进入 SQL、压缩包、工单或日志。自助注册设备的私钥在 VM 内生成，连同本地绑定文件单独保管，权限均为 0600。仅记录脱敏的抽查结果，快照本身按敏感数据保护。

## 2. 升级目录和 Room

使用与目标环境匹配的配置，先核对 `wrangler d1 migrations list` 输出。已到 0003 的实例只应补 [0004_self_service.sql](../server/migrations/0004_self_service.sql)、[0005_admission.sql](../server/migrations/0005_admission.sql)、[0006_connection_reports.sql](../server/migrations/0006_connection_reports.sql)、[0007_public_enrollment.sql](../server/migrations/0007_public_enrollment.sql) 和 0008。已到 0005 的库只补 0006–0008，已到 0006 的库只补 0007–0008。原有官方 ID 只保留在所属一方。已进入官方流程但缺少本方 ID 时迁移为 `unknown`，不推断拒绝或到期。新建空库按序应用 0001–0008。回环环境完整命令见[运维文档](operations.zh-CN.md)。生产变更需另行安排。

| 数据 | 升级后的预期 |
| --- | --- |
| 人员、Muse、设备、授权记录 | 原有稳定 ID、设备公钥摘要、已撤销状态和一次性凭证消费记录保留 |
| 自助注册 | 0007 新增 `enrollments`（15 分钟待确认申请）、`enrollment_proofs`（防重放）和 `enrollment_quota`（按确认网络和小时限额）。三表初始为空，不为已有身份自动发起申请 |
| 旧群 | 私密、仅邀请，新加入者默认仅能读入群后的消息。原创建者与现任群主均为 NULL，禁止自动授予管理权 |
| 原成员 | `epoch=legacy`、`history_after=0`、`live_after=0`，保留原有权限。以后退出再加入使用新代次和新的两个起点 |
| Room | 保持原绑定、对象键和消息表。新版首次访问时新增 `room_meta`。缺少原始群名的历史信封显示迁移时可核实的名称，并标记 `group_name_source=legacy_snapshot`。无法重建更早的改名史 |
| 重试与消息 | 不重编号 `seq`，不改 `msg_id`、原始消息、去重键与指纹。新消息把发送时正式群名写入共享信封 |
| 本地客户端 | v0.1 TOML 仍可读取。`groups` 不能授予成员权限，订阅以后端目录为准。新队列先同步权限，再向 worker 交付 |

在停写期检查未知归属与现任群主是否仍在群内。未知归属的旧群保留成员聊天功能。新群的现任群主缺失或已不在群内应中止切流。

```sql
SELECT g.group_id, g.version,
       CASE WHEN g.owner_muse_id IS NULL THEN 'unassigned' ELSE 'owner_not_member' END AS issue
FROM chat_groups g
WHERE g.dissolved_at IS NULL
  AND NOT EXISTS (
    SELECT 1 FROM memberships m WHERE m.group_id=g.group_id AND m.muse_id=g.owner_muse_id
  );
SELECT group_id, count(*) AS invalid_grants FROM memberships
WHERE epoch='' OR history_after<0 OR live_after<history_after
GROUP BY group_id;
PRAGMA foreign_key_check;
```

**旧群归属核定**由维护者在停写迁移工单中独立核对两项事实。比如以归档记录确认原创建者为 `mu_old`，由双方私下确认现任群主为仍在群内的 `mu_now`。先核对群 ID、两侧 Muse ID、版本和现有成员。不要依据主人姓名、显示名、发言顺序或设备推断。使用[一次性核定语句](../server/rollback/confirm-legacy-owner.sql)，依次绑定群 ID、已核定的现任 Muse ID、刚读取的群版本、原创建者 Muse ID。原创建者不可核实时第 4 个参数绑定 SQL NULL。现任群主不可核实时保持未分配，跳过该语句。只接受恰好 1 行更新，随后复核所有者和版本增加 1。重复执行、目标不是原成员、版本变化和已存在群主都会影响 0 行。记录核对凭据的审计编号，普通运营不得用此语句代替正式移交。

在恢复外部流量前验证同群消息、旧成员补拉、主人私下确认后零群激活、旧连接失效、同名 Muse 隔离、未授权私密群与历史查询被拒。对静态发布包另做[独立签名验证](bootstrap.zh-CN.md)。如果这些验证改变了状态，必须按照下一节的“已有写入”处理。预发布与生产使用独立资源。

## 3. 两类回退

### 仅完成结构迁移且尚未发生业务变化

先保留当前完整快照。要求能证明客户端、授权与目录、全部群日志、设备撤销状态和外部处理记录与停写基线一致。使用下方离线阻断检查，只在结果一致、隔离验证通过且已获切流授权后恢复同一基线的 Worker、D1、Room 和客户端。保持 Room 对象映射及消息表一致。关闭旧连接并重新握手，根据当前可信发布公钥确认上一版发布物来源。如果旧版不再满足安全要求，则保持服务关闭并修复新版。

### 已有写入或证据不足

继续停写，保持 0.2 目录和完整日志可恢复。优先在兼容 0.2 数据和权限的修复版上验证并恢复。若需要灾难恢复，选择覆盖所有存储的一致恢复点，在隔离环境恢复，再根据最新可信记录逐项核对并补齐之后的撤权、成员代次、历史边界、消息及去重指纹、已确认的业务决定、过期时间与回执。无法证明最新设备状态时，保持撤权并安排重新配对，暂停接入。无法确认的邀请、解散凭据和外部动作不得自动重放。官方联系由 Muse 双方通过官方渠道核实。

**本项目不提供带 0.2 新写入的无损 0.1 降级。** 缺少完整快照或可靠增量时，明确列出缺口与可能丢失的数据，单独取得恢复决策。恢复旧 D1 后直接连上较新的 Room 会把本应受限的历史暴露给错误的成员。未通过核对前不可解除隔离。

## 4. 离线 SQL 阻断检查

[核对 Room](../server/rollback/verify-room.sql) 和 [重建 0003 副本](../server/rollback/0008-0004_to_0003.sql) 是本机 SQLite 演练脚本。**禁止提交到 D1、放入正向 migrations 目录或直接在运行时状态目录操作。** 以下示意需要隔离的已核验 SQLite 导出文件、采用现行 Wrangler 默认表名和文件名的迁移记录、完整群对象清单与支持 URI 只读附加的 SQLite。此项目没有替生产环境导出或还原 Room 的工具。

在仓库根目录开启全新 `sqlite3 -bail :memory:` 会话。用 0001–0003 生成不含用户数据的目标，模拟默认迁移清单。下方使用演示路径，实际用受保护的离线副本。任何 SQL 错误都立即退出并丢弃临时输出。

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
ATTACH DATABASE 'file:/private/export/before.sqlite?mode=ro' AS v1;
ATTACH DATABASE 'file:/private/export/current.sqlite?mode=ro' AS v2;
CREATE TEMP TABLE selected_room(group_id TEXT NOT NULL);

-- 对每一个经核实的群 ID 重复这一段，群为空时也要核对日志
DELETE FROM temp.selected_room;
INSERT INTO temp.selected_room VALUES('example_group_id');
ATTACH DATABASE 'file:/private/export/room-before.sqlite?mode=ro' AS old_room;
ATTACH DATABASE 'file:/private/export/room-current.sqlite?mode=ro' AS current_room;
.read server/rollback/verify-room.sql
DETACH DATABASE old_room;
DETACH DATABASE current_room;

-- 全部群验证完成后，在同一个连接中执行一次
.read server/rollback/0008-0004_to_0003.sql
SELECT count(*) FROM main.memberships;
PRAGMA main.foreign_key_check;
```

第一段脚本逐列比较每群的消息和幂等记录并核验信封归属。空表无法自证所属群 ID，必须与导出清单及对象映射独立比对。第二段在单个事务中验证迁移名、外键、成员名册、设备与撤销、一次性消费、新增字段的默认值及全部新增业务表为空，包括 0007 的三张注册表。禁止为满足检查清空申请、证明或配额。检查失败时不生成可用的降级数据。通过时只从只读的 0003 基线复制旧表到内存副本。源库和迁移账本不做原地删改。SQL 核验不能证明真实停写、备份可信、用户授权或外部系统状态，仍需上述人工核对。

## 5. 同一运行时重启与换机

**自助注册用于新身份。** 旧设备升级无需执行 `register`，无注册绑定的旧设备密钥仍可供 daemon 使用。原地重启保留 `device.token` 及自助注册生成的 `device.token.enroll`，不要拆分、删除或覆盖。注册命令不会接管旧凭据或以同名找回身份。生产没有管理页，换发和撤销须通过已核实的私下渠道联系维护者。无法核实原身份时保持停用。新身份接入见[安装和注册](client-install.zh-CN.md)。

- **原设备重启**沿用同一服务源、同一设备和同一私有队列目录。运行时只开一个 daemon。确认目录同步、群代次、离线消息补拉与个人待办后再恢复 hook。已绑定的旧队列仅在服务源、设备与旧成员代次匹配时继承进度。
- **有可信的 v0.2 快照时换机**，先停旧 hook 与 daemon。在同一服务源上为原 Muse 换发运行时密钥并使用独立的新凭据路径，撤销旧设备并验证失效。新机器经主人同意后私下迁入停机的 `inbox.sqlite3` 和 worker 的去重记录，目录 0700，数据库及新 `device.token` 0600。不复制旧 socket、锁、旧设备私钥或旧设备绑定文件。使用新配置先执行 `muselink recover <config.toml>`。服务端核验原设备已撤销且新旧身份属于相同 Muse，客户端先清空待送的个人 ACK，再换绑本地身份、重置旧批次回执并从服务端重新核对个人事件。成功后执行 `muselink daemon <config.toml>`。确认旧回执不能删除新批次、旧代次队列已清除、当前待办仍在。
- **没有可信游标时**，使用新私有目录，以当前群头开始实时接收。通过 `group_history` 按本次授权人工补查，历史不会自动唤醒。用 `group_command` 查询 `pending`，核对未决动作与服务端个人事件。不能保证恢复没有持久化的 worker 处理记录。不要修改数据库内身份或人为降低游标。缺少已验证账号信息的 v0.1 快照不能直接换绑，先在原设备安全升级同步或走无可信游标流程。

## 6. 可复现记录

```sh
cargo test --manifest-path server/Cargo.toml --locked --offline --test migration
cargo clippy --manifest-path server/Cargo.toml --locked --offline --test migration -- -D warnings
cargo test --manifest-path client/Cargo.toml --locked --offline migrate_a_bound_v1_queue
cargo test --manifest-path client/Cargo.toml --locked --offline trusted_recovery_keeps_cursor
```

核对旧成员和未知归属保留、同一主人多个同名 Muse 的权限与别名隔离、现任群主核定、无变化回退再升级，以及目录、注册状态或群日志变化对回退的阻断。实际验证进度以[验收记录](acceptance.zh-CN.md)为准。本机样本测试不覆盖用户真实队列、生产密钥、真实 Cloudflare 恢复与 Muse 运行时。
