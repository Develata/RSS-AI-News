# 05 — 存储

本章详解存储层：schema 设计 / repo trait / claim+lease 机制 / 多方言 / migration / reindex。

存储层是宪法 §3.4 单一真相源的物理体现。所有跨流程的状态、配置、产物都落在这里。

## 1. 边界

本章覆盖：
- 12 张用户表的关系（feed_sources / feed_entries / articles / article_ai_results /
  publish_records / publish_items / raw_artifacts / rule_versions / reindex_jobs / run_events /
  decision_policies / decision_results），另有 sqlx 自管的 `_sqlx_migrations`
- `StoragePool` enum 与双方言抽象
- Repository trait 与 claim+lease SQL 模式
- SQLite ↔ PostgreSQL 翻译规则
- migrate + reindex 子命令

**不覆盖**：
- 业务状态机 → [./08-state-machines.md](./08-state-machines.md)
- 状态转移内的具体 SQL → 各能力章
- Migration 的运维细节 → [../operations/postgres-deployment.md](../operations/postgres-deployment.md)

## 2. 表关系一览

```text
feed_sources    ──┬─→ feed_entries  ──→  articles  ──┬─→ article_ai_results
                  │                                   │
                  │                                   ↓
                  │                              publish_items ←── publish_records
                  │
                  └─→ raw_artifacts (kind='feed_payload')
                         (kind='html_payload', target=feed_entry)
                         (kind='ai_raw_response', target=article_ai_result)

rule_versions ←── reindex_jobs  (status='active'|'pending'|'superseded')

run_events  (stage-scoped, append-only, 跨表事件)

decision_policies ←── decision_results ──→ articles   (typed-decision shadow，ADR 0011)
```

每张表的 schema 与字段语义来自旧 design（详见 [`docs-backup/design/storage-schema.md`](../../docs-backup/design/storage-schema.md)，
迁移后归并到本节子条目）。

## 3. StoragePool（双方言）

`StoragePool` enum 在 [`crates/storage/src/lib.rs`](../../crates/storage/src/lib.rs) 定义：

```rust
pub enum StoragePool {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}
```

唯一构造入口：`StoragePool::build(database_url) -> Result<Self, StorageError>`。
按 URL scheme 路由：
- `sqlite://` / `sqlite:` / 裸文件路径 → SQLite
- `postgres://` / `postgresql://` → PostgreSQL

CLI `--db-path` 与 `app.toml` 的 `[database].url` 都经过 `cli::db_url::resolve_storage_url`
完成 driver / URL 一致性校验，不一致 → exit 78 (`ConfigError`)。

详见 [../adr/0005-storage-pool-dual-dialect.md](../adr/0005-storage-pool-dual-dialect.md)。

## 4. Repository Trait 模式

每个本体对象 1 个 trait，定义在 `crates/storage/src/repo/<object>.rs`。统一形态：

```rust
#[async_trait]
pub trait XxxRepository: Send + Sync {
    async fn insert(&self, ...) -> Result<Xxx, StorageError>;
    async fn get(&self, id: &str) -> Result<Option<Xxx>, StorageError>;
    async fn list(&self, filter: ...) -> Result<Vec<Xxx>, StorageError>;
    async fn update_state(&self, id, expected, target, ...) -> Result<u64, StorageError>;
    // claim / lease（如适用）
    async fn claim_pending(&self, batch_size, lease_secs) -> Result<Vec<Xxx>, StorageError>;
    async fn reclaim_expired(&self) -> Result<u64, StorageError>;
}
```

每个 trait 由单个 `XxxRepo` struct 实现，内部持有 `StoragePool`；每个方法按
`match &self.pool` 派发到 `sqlite_*` / `pg_*` 私有 free fn（见 §4.1）。

### 4.1 文件组织约定（契约 / SQL / 实装 三件套）

较大的 repo 对象按**三件套**拆到同名前缀的 3 个文件，保持单文件 ≤800 行、契约与实装解耦：

| 文件 | 可见性 | 内容 |
|---|---|---|
| `<obj>.rs` | `pub mod` | 契约层：DTO struct/enum + `trait <Obj>Repository` + `<Obj>Repo` struct（`pub(super) pool: StoragePool`）+ 构造器 `new` / `new_with_storage` |
| `<obj>_sql.rs` | `mod`（私有） | SQL 层：`pub(super) const ... SQL`，方言等价的字符串集中于此 |
| `<obj>_impl.rs` | `mod`（私有） | 实装层：`#[async_trait] impl <Obj>Repository`（每方法 `match &self.pool` 派发）+ `sqlite_*` / `pg_*` 私有 free fn + row 解码 helper |

`repo/mod.rs` 对每个三件套对象声明 `pub mod <obj>; mod <obj>_impl; mod <obj>_sql;`，
并保持原 `pub use <obj>::{...}` 逐字不变——对外 API 与是否拆分无关。

### 4.2 feed entry 原子 link dedup

`FeedEntryRepository::insert_deduplicated` 以单条 `INSERT .. ON CONFLICT DO NOTHING` 同时处理
`(source_id, feed_entry_uid)` 与 canonical `link_hash` uniqueness，并返回
`Inserted / UidDuplicate / LinkDuplicate` typed outcome。migration 0004 新增
`link_dedup_shadow`：每组历史重复 `link_hash` 按最小 id 保留一条 canonical，其余行保留原数据并
标 shadow；partial unique index 仅约束 canonical rows。由此跨源并发写入由数据库唯一约束裁决，
不再存在 SELECT→INSERT TOCTOU 窗口。

**何时分裂方言 SQL**：绝大多数 const 跨方言逐字等价，单条 `pub(super) const` 共享即可。
领取锁、时间表示或执行计划需要方言专用表达时，分裂为 `<NAME>_SQLITE_SQL` / `<NAME>_PG_SQL` 两条 const，由对应 `sqlite_*` /
`pg_*` helper 各自引用。

提取回填及 `publish_skipped` 修复在 SQLite 用 `BEGIN IMMEDIATE` 先取得写事务，PostgreSQL 使用事务级 `REPEATABLE READ`。各自的计数与业务写入共用快照。并发写冲突可能要求重试。修复查询仅检查待修文章的来源和结果，每个变更行返回一个布尔值计数。按篇提交的 AI 任务生成另见 [plan/10](./10-replay-and-backfill.md)。

**实装层再分方言（仅当 `<obj>_impl.rs` 超 800 行）**：默认 `sqlite_*` 与 `pg_*` free fn
同住 `<obj>_impl.rs`（与 `match &self.pool` 派发同文件，便于对照）。仅当实装层自身超
800 行软上限时，才把它再拆为 `<obj>_impl.rs`（仅留 trait 派发）+ `<obj>_impl_sqlite.rs`
+ `<obj>_impl_pg.rs`（各持 `pub(super)` 方言 free fn，由派发层显式 `use` 调用）。命名用
`_impl_sqlite` / `_impl_pg` 以与 `_sql.rs`（SQL 常量）区分。当前仅 `reindex_job` 适用。

模板见 `publish_record{,_sql,_impl}.rs`；已套用：`reindex_job` / `article_ai_result` /
`feed_entry` / `feed_source`。小对象（`article` / `publish_item` / `raw_artifact` /
`rule_version` / `run_event`）仍单文件，无需强行三件套。

## 5. claim + lease 模式

所有需要并发 worker 的状态机统一用 claim+lease：

```sql
-- SQLite 版（单条 UPDATE … WHERE id IN (SELECT …) 语句，依赖 SQLite 单写者 + busy_timeout）
UPDATE feed_entries
SET state = 'fetching',
    lease_owner = $1,
    lease_expires_at = $2,
    attempt_count = attempt_count + 1
WHERE id IN (
  SELECT id FROM feed_entries
  WHERE state = 'pending_fetch'
    AND (lease_expires_at IS NULL OR julianday(lease_expires_at) < julianday($now_ms_floor))
    AND attempt_count < $max_attempts
    AND (next_attempt_at IS NULL OR julianday(next_attempt_at) <= julianday($now_ms_floor))
    AND id NOT IN (SELECT value FROM json_each($exclude_ids))
  ORDER BY discovered_at ASC
  LIMIT $batch_size
)
RETURNING *;

-- PG 版（FOR UPDATE SKIP LOCKED）
UPDATE feed_entries
SET state = 'fetching', ...
WHERE id IN (
  SELECT id FROM feed_entries
  WHERE state = 'pending_fetch' AND (...)          -- 同上；冷却直接比较 TIMESTAMPTZ，
    AND id <> ALL($exclude_ids::BIGINT[])          -- 排除列表为数组
  ORDER BY discovered_at ASC
  LIMIT $batch_size
  FOR UPDATE SKIP LOCKED
)
RETURNING *;
```

候选子查询 JOIN 了其它表时（如 AI claim 连接 `articles` / `feed_entries` / `feed_sources` 以按分类过滤），
PG 必须写 `FOR UPDATE OF <被领取表别名> SKIP LOCKED`（AI：`OF aar`）。不带 `OF` 会锁住并跳过所有
JOIN 表的行，另一事务锁住某个 source / article 行时，本可领取的任务会被当作"已锁"跳过，worker 把空批次
当成队列耗尽提前结束（测试 `pg_claim_is_not_hidden_by_locked_source_or_article_rows`）。

reclaim：

```sql
UPDATE feed_entries
SET state = 'pending_fetch',  -- 回滚到前置 pending
    lease_owner = NULL,
    lease_expires_at = NULL
WHERE state IN ('fetching', 'extracting')
  AND lease_expires_at < $now;        -- PG；SQLite 见下段（julianday + 文本回退）
```

不要在 SQLite 上用 `CURRENT_TIMESTAMP` 比较这些列：它是 `YYYY-MM-DD HH:MM:SS`（空格分隔），
与 sqlx 写入的 RFC3339（`T` 分隔）按文本比较时同一天的行会全部判错。

SQLite 以小数位数可变的 RFC3339 TEXT 存时间，同一秒内字典序 ≠ 时刻序（`…00.12Z` <
`…00.1Z`），故 `feed_entries` 与 `publish_records`（claim / 按 id claim / reclaim / `terminalize_exhausted`）在 SQLite 上用
`julianday()` 比较 lease：比较侧 now 转 UTC 并向下取整到毫秒，claim 写入的
`lease_expires_at` 转 UTC 并向上取整到毫秒；严格 `<` 加上 `julianday()` 的单调舍入，保证
lease 绝不提前判过期（最多晚约 2 ms）。`julianday()` 解析不了的文本（例如 `+15:00` 偏移）
回退到原先的文本比较，避免行被永久跳过。PG 直接比较 `TIMESTAMPTZ`。
`article_ai_results`（claim / reclaim / `terminalize_exhausted`）与 `decision_results`（claim /
reclaim / `terminalize_exhausted` / 原始响应 TTL 清理的 `raw_response_expires_at`）2026-11-21 起
采用同一规则（`repo::sqlite_stored_deadline` 写入、`repo::sqlite_instant_cutoff` 比较，
测试 `ai_decision_lease_instant_tests.rs`）。`reindex_jobs` 的 claim / claim_by_id / 续跑领取 / reclaim 与 checkpoint
续租同样改用此规则（R2-S14，测试 `reindex_job_lease_instant_tests.rs`）。doctor 浅查与深查共用相同的过期判断。两套测试均覆盖偏移方向与时间先后相反的存量行。[doctor 租约判断](../../crates/runtime/src/doctor/mod.rs) · [浅查](../../crates/runtime/tests/health_tests.rs) · [深查](../../crates/runtime/tests/doctor_deep_scan_tests.rs)
C9 publish 窗口（AI task_gen 列表与 fresh claim）在 SQLite 上同样按 `julianday()` 毫秒比较来源时间，窗口两端向内取整到整毫秒；
亚毫秒边界（同一毫秒内的未来来源时间可入窗、同毫秒内的先后改由 article id 决定、与 freeze 的 TEXT 比较在亚秒边界不一致）
是已接受的已知行为，见 [03-ai §5.1](./03-ai.md)。

**`attempt_count` 不重置**，作为重试预算的硬约束。publish_records 例外：预算读 `stage_attempt_count`（阶段推进清零），`attempt_count` 只累计审计（[11 §4.1](./11-error-and-recovery.md)）。

涉及 lease 的表：`feed_entries` / `article_ai_results` / `publish_records` / `reindex_jobs` / `decision_results`（0006，见 ADR 0011）。

### 5.1 重试预算耗尽闭环（W15）

retryable release 在 SQL 内按预算折叠，杜绝"耗尽后回到可领取态但永远不被 claim"的卡死：

```sql
UPDATE <表>
SET state = CASE WHEN attempt_count >= $max THEN '<终态>' ELSE '<可领取态>' END,
    lease_owner = NULL, lease_expires_at = NULL, last_error = $..., ...
WHERE id = $... AND lease_owner = $...
RETURNING state;  -- 调用方据此判别 ReleaseFailureOutcome { released, exhausted }
```

辅以 `terminalize_exhausted` 兜底 sweep（可领取态 + `attempt_count >= max` + lease
空/过期 → 终态；`COALESCE` 保留已有 `last_error*`，缺失时填 `retry budget exhausted`），
覆盖"崩溃发生在最后一次尝试"的路径。`feed_entries` 的 retryable release 还在同一条
UPDATE 内写 `next_attempt_at`，`claim_pending_fetch` 跳过截止点晚于 cutoff 的行（0007，
[./02-extract.md](./02-extract.md) §5.3）。reindex 无预算语义（claim 不过滤
attempt_count，失败直转终态），只接 reclaim。接线时机、事件与恢复路径见
[./15-retry-exhaustion-and-reclaim.md](./15-retry-exhaustion-and-reclaim.md) §5–§7。

## 6. 多方言翻译规则

由 [`docs-backup/design/storage-multi-dialect.md`](../../docs-backup/design/storage-multi-dialect.md) §5
定义。关键差异：

| 维度 | SQLite | PostgreSQL |
|---|---|---|
| 占位符 | `$N` 或 `?`（统一用 `$N`） | `$N` |
| EXISTS 子查询 | `SELECT EXISTS(...)` returns 0/1 | 同左，用 `CASE WHEN ... THEN 1 ELSE 0 END` 包装解码 i32 |
| 时间函数 | 应用层 bind `OffsetDateTime::now_utc()` | 同左 |
| 自增主键 | `INTEGER PRIMARY KEY`（rowid 别名，不用 `AUTOINCREMENT`） | `BIGINT GENERATED BY DEFAULT AS IDENTITY` |
| Timestamp | TEXT (ISO 8601) | TIMESTAMPTZ |
| Binary | BLOB | BYTEA |
| Partial unique index | `CREATE UNIQUE INDEX ... WHERE ...` | 同 |
| Concurrency | 不支持 `FOR UPDATE SKIP LOCKED`；claim 为单条条件 `UPDATE … RETURNING`（批量领取通常为 `WHERE id IN (SELECT … LIMIT n)`，reindex 等用标量子查询或按 id 直接更新），写入由 SQLite 单写者锁串行，等待上限为连接的 `busy_timeout`（WAL 模式，见 `pool.rs`）；仓库中无 `BEGIN IMMEDIATE` | `FOR UPDATE SKIP LOCKED` |

详见 [../adr/0006-postgres-go-real-no-shrink.md](../adr/0006-postgres-go-real-no-shrink.md)。

## 7. Migration

入口在 [`crates/storage/src/migrate.rs`](../../crates/storage/src/migrate.rs)（经 `lib.rs` 重导出）：

```rust
pub async fn run_migrations(pool: &StoragePool) -> Result<(), StorageError>;
pub fn embedded_migration_versions(pool: &StoragePool) -> Vec<i64>;
pub async fn applied_migration_versions(pool: &StoragePool) -> Result<Vec<i64>, StorageError>;
pub fn pending_migration_versions(pool: &StoragePool, applied: &[i64]) -> Vec<i64>;
pub async fn ensure_migration_state_exact(pool: &StoragePool) -> Result<(), StorageError>;
```

- `run_migrations` 按 `StoragePool` 派发到 `sqlx::migrate!("../../migrations/sqlite")` 或
  `("../../migrations/postgres")`，迁移集在编译期内嵌。
- `embedded_migration_versions` / `applied_migration_versions` / `pending_migration_versions`：
  内嵌版本、`_sqlx_migrations` 中 `success` 的版本（表不存在按 0 applied）、二者之差。
- `ensure_migration_state_exact`：数据库迁移历史必须与内嵌的 up 迁移在长度、版本、checksum、
  success 上逐行一致，否则 fail closed。

已提交的迁移文件字节不可变（sqlx checksum；pin 测试见 `crates/storage/tests/migration_immutability_tests.rs`），
schema 变更只能新增迁移，且 SQLite / PostgreSQL 两个方言同时提供。

### 7.1 当前 migration 文件

两方言文件名一致：`migrations/sqlite/<name>.{up,down}.sql` 与 `migrations/postgres/<name>.{up,down}.sql`。

| Version | 文件名 | 内容 |
|---|---|---|
| 0001 | `0001_init` | 9 张表（rule_versions / raw_artifacts / feed_sources / articles / feed_entries / article_ai_results / publish_records / publish_items / run_events）+ 索引 + 约束 |
| 0002 | `0002_reindex_jobs_and_rule_status` | reindex_jobs 表 + `rule_versions.status` 与 active partial unique index |
| 0003 | `0003_ai_effective_model_id` | `article_ai_results.effective_model_id`（非键列，记实际生效模型） |
| 0004 | `0004_feed_entry_link_dedup_atomicity` | feed entry canonical / shadow 标记 + link_hash partial unique index（§4.2） |
| 0005 | `0005_artifact_reference_indexes` | raw artifact 引用列索引（artifact 过期时的反查） |
| 0006 | `0006_decision_results` | decision_policies / decision_results（typed-decision shadow，[ADR 0011](../adr/0011-decision-run-shadow-runner.md)） |
| 0007 | `0007_feed_entry_retry_cooldown` | `feed_entries.next_attempt_at`：extract retryable 失败的冷却截止点（[02-extract §5.3](./02-extract.md)） |
| 0008 | `0008_publish_stage_budget_and_item_article_index` | `publish_records.stage_attempt_count`（按阶段计的发布重试预算，存量行为 0）+ `idx_publish_items_article`（快照归属查询）+ `publish_records.next_attempt_at`（限流后的最早重试时刻，claim 遵守，R1-P-S12）；[ADR 0012](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md) |
| 0009 | `0009_ai_share_state_and_article_origin_index` | `ai_fresh_share_state(category_key, stage, last_side)`：C9 batch=1 时 task_gen / claim 上一次实际服务的一侧（fresh / backlog），与推进或领取同事务写入（[03-ai §5.1/§5.2](./03-ai.md)，R2-B1）；`idx_articles_origin_feed_entry`：`persist_for_entry` 先按 entry 查其已拥有的 article（R2-S6，[02-extract](./02-extract.md)） |
| 0010 | `0010_publish_unverified_write_blob` | `publish_records.unverified_write_path` / `unverified_write_blob_sha`（可空）：结果未知的远端写入的最终路径与 git blob id，恢复比对按原值核对（R5-2，[ADR 0012 §3](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md)）；存量行为 NULL；blob 列由 0011 改为候选集合 |
| 0011 | `0011_publish_unverified_write_candidates` | `unverified_write_blob_sha` 改名为 `unverified_write_blob_shas`：候选集合，获准发往 `unverified_write_path`、是否落地未定的全部 git blob id（去重、按授权顺序、逗号分隔、至多 8 个；只有发送授权加入，释放不写回；R6，[ADR 0012 §3](../adr/0012-per-stage-publish-budget-and-snapshot-ownership.md)）。新列 `unverified_write_authorized_at`（SQLite `TEXT` / PG `TIMESTAMPTZ`，可空）：当前候选集合的**首次**授权时刻（R8 D1：集合由空变非空时写入、随之清空），settle 与 `publish-audit` 读该路径提交历史的下界；已有记录写入的行以 `COALESCE(local_stored_at, updated_at)` 回填。新列 `local_pending_rename`（`TEXT`，可空，R8 D2）：本地提交之后尚未改名到 `local_path` 的临时文件，改名后清空，maintenance 完成崩溃留下的改名。数据（R7 L1，未发布时原地修订）：把可能进入过远端阶段、没有回执的远端模式记录全部隔离为 failed-unknown、无记录路径（"旧行"，只能由运维 `publish-audit` 确认）——(a) `stored_local`、带恢复标记、无记录路径 → `failed`、清 lease、保留标记；(b) `failed`、已本地落盘、有 `remote_target`、无 `remote_published_at`，不论最后的 kind → 恢复标记，`last_error` 前缀 `outcome unknown after upgrade`；(c) `stored_local`、有 `remote_target`、无记录路径，不论 kind 与 lease → `failed`、恢复标记、清 lease，`last_error` 前缀 `quarantined at upgrade`。down 删除两个新列、改回列名、只留集合的末项（按首次授权顺序：A、B、A 存为 `A,B`，留 B），数据部分不还原、待改名的文件被遗忘（有损）。两方言只在授权时刻列的类型上不同 |
| 0012 | `0012_publish_render_artifacts` | `publish_render_artifacts` 以发布记录 ID 为主键，新记录与其版本化原始输入一起创建。首次成功渲染在同一事务登记相对路径、Markdown、SHA-256 和阶段时刻。列表与领取查询只读元数据。升级保留旧记录且不生成推测的原始内容。降级删除该表及所有精确续跑证据。[发布契约](./04-publish.md#按原记录精确续跑) |
| 0013 | `0013_feed_discovery_coverage` | `feed_sources.newest_omitted_unix_s` 随 HTTP 验证器原子写回。旧行视为完整覆盖。降级先清除有省略记录的来源验证器，让旧客户端重新抓取。 |
| 0014 | `0014_ai_backfill_inputs` | `article_ai_results` 新增来源、输入 JSON、输入摘要和暂停原因，迁移前行标为 legacy。`ai_backfill_definitions` 按版本保存定义，`ai_backfill_attempts` 按任务、领取次数、模型序号保存尝试。见[输入与执行](./10-replay-and-backfill.md#输入执行和结果)。 |
| 0015 | `0015_screening_outcomes` | 每文章一条首次筛选证据，路由和时间索引用于滚动配额。两方言均保护非空表，存在结论时拒绝降级。 |
| 0016 | `0016_screening_causes` | 分开保存证据原因、审批和配额结果。保留 0015 历史的原有理由，三个新字段均为空。 |

升级前停写并备份，先核对旧队列，分别运行 `migrate run`、`migrate check` 和 `doctor --deep`。回退按 0016、0015、0014 顺序。0016 已有任一条分项记录时拒绝降级。仅有 0015 历史时可以撤回 0016。撤回 0015 时，连观察记录也会阻止降级。停用筛稿不删除证据，不自动恢复此前被拦截的文章。撤回 0014 前停写并备份。pending 或 running 的固定输入任务，以及这两个状态下带暂停原因的行都会阻止降级。PostgreSQL 在检查前独占锁定任务表。允许降级时会删除新增表、索引和字段，保留已有结果和成功模型名。再次升级会把原有行归入 legacy，不能重建已删除的证据。普通任务和未复核的 legacy 行也可能仍在排队，回退前需另行核对它们能否按旧语义执行。

### 7.2 migrate 子命令

- `migrate run` 先确认无 running / pending reindex job。跨越 0014 时，显式和自动迁移都检查旧队列。存在无法证明输入的未完成任务时，只有人工复核并明确确认条数才能继续。驱动必须与配置一致。
- `migrate retire-legacy` 要求完整当前 schema 且无活动 reindex。存储层按分类、任务、提示词版本和阻断条件做单条条件更新。只能永久终结，无释放或批量操作。见[升级与处置](../operations/troubleshooting.md#ai_input_blocked)。
- `migrate check` — 不执行迁移：`applied_migration_versions` 对比内嵌版本，存在 pending 即 `MigrateCheckPending`（exit 1）。
  它不是无副作用的：打开 SQLite 连接时仍会按 `pool.rs` 在路径不存在时创建数据库文件，并把 journal 设为 WAL（WAL 设置持久）

`migrate` **不**经过 Flow 编排，直接调 storage 层。`validate-config` 同样。

## 8. reindex

reindex作用于全局规则与数据，CLI拒绝 `--category`（exit 2）；特别是categories归档判断必须使用完整配置。

版本化规则升级（link_hash / content_hash 算法 / categories）通过 reindex 流程。reindex 不处理
prompt：`prompt_version` 语义见 [./03-ai.md](./03-ai.md) §3.2，历史文章用新 prompt 重跑走
`backfill --target ai`（[./10-replay-and-backfill.md](./10-replay-and-backfill.md) §5.2）。

```text
1. INSERT rule_versions (status='pending')
2. INSERT reindex_jobs (state='pending')
3. claim batch → state='running'，更新数据行 *_rule_version_id 指向 pending
4. checkpoint 每批 commit + last_processed_id
5. 全部完成 → 事务内：rule_versions pending → active，旧 active → superseded
6. reindex_jobs → completed
```

三类 target：
- `link_hash` — 重算所有 feed_entries.link_hash（升级 normalizer 算法时）；每次 move 在事务内
  串行化写路径，对 old/new groups 按最小 id 原子重选 canonical；candidate 非最小 id 时计入
  `conflict_skipped`，collision chain 不留下 shadow-only group
- `content_hash` — 重算所有 articles.content_hash（升级正文规范化算法时）。PG 上预检与 UPDATE 之间另一事务提交同一 hash
  （READ COMMITTED）时，该行的 UPDATE 在 savepoint 内执行，唯一约束冲突只回滚这一行并记 `conflict_skipped`，
  批次与 checkpoint 照常提交（R2-S16）。只吸收 SQLSTATE `23505` 且约束名为 `articles_content_hash_key` 的冲突；其它错误（含
  别的唯一约束，例如触发器报告的 `23505`）使整批失败、外层事务回滚、checkpoint 不前进（R3E-S16）。SQLite 写路径串行，
  UPDATE 的任何错误本来就整批失败
- `categories` — 重算 article→category 关联（升级分类规则时）。每次 owner-guarded 的配置写入（upsert / archive）
  在同一事务内把 job 的 `lease_expires_at` 续到 `now + lease`（R2-S18），与 hash target 的 checkpoint 续租一致；
  此前只刷新 `updated_at`，而 reclaim 只看 `lease_expires_at`，同步总时长超过初始租期即可被另一 worker 接手

active rule resolver 保证 reindex 中途 `active_rule(kind)` 仍返回旧 active 行，不污染读路径。
详见 [../adr/0004-active-rule-resolver-partial-unique.md](../adr/0004-active-rule-resolver-partial-unique.md)。

### 8.1 并发与失败恢复

- partial unique index `UNIQUE (target) WHERE state IN ('pending', 'running')` 保证同 target
  只能有一个 active job
- lease 过期 reclaim → 保留 last_processed_id checkpoint，下轮从 checkpoint resume
- 续跑入口（2026-11-21）：每次 `reindex` 先在单事务内查该 target 的活动 job（`pending`，或 `running`
  但 lease 已过期——reclaim 是 best-effort），规则 `kind` + `payload_sha256` 与本次请求一致即由本 worker
  领取并从 `last_processed_id` 之后继续（`reindex_resumed` 事件）；没有活动 job 才新建
  （`start_reindex_tx`）。`version_tag` 只是 CLI 每次自动生成的标签（`reindex-<target>-<unix-ts>`），
  不参与匹配，否则普通重跑永远无法续跑。`payload_sha256` 由 CLI 生成（`reindex_rule_fingerprint`，R2-S17）：
  对 target、该 target 的算法版本常量（`LINK_HASH_RULE_VERSION` / `CONTENT_HASH_RULE_VERSION` /
  `CATEGORIES_RULE_VERSION`，改算法时递增）与决定改写结果的配置（`categories`：全部 source 的分类、key、显示名、feed URL、kind、enabled、
  priority，排序后）做规范 JSON 的 SHA-256。不影响执行的配置不参与（R3E-S17）：`dedup.link_normalizer_version` 是保留字段、
  不选择任何算法（只有一个内置 normalizer），故 `link_hash` 只由算法版本常量决定，仅改该字段仍可续跑。
  此前只散列 target 名，算法或配置变化后旧 checkpoint 仍会被续跑、同一作业混用两套规则。升级前崩溃留下的
  活动 job 用的是旧身份，续跑会被拒绝，需 `reindex --abort <id>` 后重跑。规则不一致或另一 worker 持有存活 lease → 显式
  `StorageError::Conflict { table: "reindex_jobs" }`，信息含 `reindex --abort <id>`，不改任何行。
- 每批一个事务：先执行 owner-guarded 的 checkpoint UPDATE（`last_processed_id` + 续租
  `lease_expires_at`，同时取得 SQLite 写锁 / PG job 行锁，使 abort / reclaim 与本批串行化），再改写本批
  业务行；owner 校验失败整批回滚，已失去 lease 的 worker 不会改动任何业务行。PG 的单行冲突用事务内预检
  （不靠捕获失败语句，失败语句会中止整个 PG 事务）。
- crash-after-batch：已 commit 批次保留，未 commit 丢失，从 checkpoint 重做

测试覆盖：[`crates/runtime/tests/`](../../crates/runtime/tests/) 中的 reindex_* 测试。

### 8.2 `kind='config'` 行的生命周期（W16）

config 行**不走** reindex 两阶段激活，由 CLI 启动期 seed 直接轮换
（`RuleVersionRepo::rotate_active_config`）：active 行 `payload_sha256` 与当前
`config_sha256` 一致 → 零写入；漂移 → 单事务 demote 旧 active → 按 payload
复用既有行（pending / superseded 复活，清 `retired_at`）或插入新行（tag =
sha 前 12 位）。仅该 kind 开放 superseded → active 复活（回滚 A→B→A）。
完整设计与决策见 [./16-config-versioning.md](./16-config-versioning.md)。

## 9. raw_artifacts

留档原始外部输入，支持回放。三种 kind：
- `feed_payload` — feed XML/JSON 原文
- `html_payload` — 详情页 HTML 原文
- `ai_raw_response` — LLM 原始响应

写入由 `runtime/src/artifact.rs::ArtifactWriter` 完成。retention policy 控制写入时机与生命周期，详见 [./10-replay-and-backfill.md](./10-replay-and-backfill.md)。

`content_encoding`：一律写 `utf-8`，例外是响应声明了可识别 charset 的 `feed_payload`，写 `charset=<规范名>`
（如 `charset=GBK`，DR-S5），供 `replay --kind feed` 按线上同样的字符集解码；读取方只把 `charset=` 前缀的值当作 charset。

## 10. run_events

跨表 append-only 事件流。stage / target 维度聚合关键事件：

```sql
CREATE TABLE run_events (           -- SQLite 方言，0001_init
    id INTEGER PRIMARY KEY,
    run_id TEXT NOT NULL,
    trace_id TEXT NULL,
    stage TEXT NOT NULL,
    severity TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    target_kind TEXT NULL,
    target_id INTEGER NULL,
    message TEXT NOT NULL,
    context_json TEXT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
```

写入由 `runtime::events::RunEventEmitter` 完成。详见 [./07-observability.md](./07-observability.md)。

## 11. 当前实现入口

| 内容 | 路径 |
|---|---|
| StoragePool | [`crates/storage/src/lib.rs`](../../crates/storage/src/lib.rs) |
| Repository（trait + SQL + 实装，较大对象拆三件套见 §4.1） | [`crates/storage/src/repo/`](../../crates/storage/src/repo/) |
| SQLite migrations | [`migrations/sqlite/`](../../migrations/sqlite/) |
| PostgreSQL migrations | [`migrations/postgres/`](../../migrations/postgres/) |
| StorageError | [`crates/storage/src/error.rs`](../../crates/storage/src/error.rs) |
| migrate CLI | [`crates/cli/src/commands/migrate.rs`](../../crates/cli/src/commands/migrate.rs) |
| reindex Flow | [`crates/runtime/src/flows/reindex/`](../../crates/runtime/src/flows/reindex/) |
| db url resolver | [`crates/cli/src/db_url.rs`](../../crates/cli/src/db_url.rs) |

代码路径过时时在 [../map/architecture-diff.md](../map/architecture-diff.md) 登记漂移。

## 边界加固（2026-09-10）

Domain 不依赖 SQLx：状态枚举与 Score0To100 只表达纯业务语义。
Storage 将原始整数显式转换为 Score0To100，坏数据拒绝并保留越界值，不作截断。
SQLite/PG 的 atomic claim、unique dedup、lease、retry 与事务实现保持双方言显式分支。

数据库 URL 的 `://` scheme 只允许 sqlite/postgres/postgresql；未知 scheme 明确拒绝，
不会当作本地文件创建。保留 sqlite:、sqlite://、裸路径，scheme 比较不区分大小写。
错误不回显可能包含密码的 URL。AI taskgen 扫描仅返回 article_id，不读取正文或标题。
本轮不新增 migration/index/batch insert；SQLite 查询计划与 perf 证据见本轮工程报告。
