# AC-C-06: migrate 子命令

## 功能描述

执行 schema 迁移。两个子动作：
- `migrate run`：应用 embedded migrations 到当前 DB（SQLite 或 PostgreSQL）
- `migrate check`：仅校验 DB 迁移历史与 embedded 完全一致（版本、checksum、无额外版本），不写入

migrate 是基础设施命令，**不**走完整 `validate-config`（不要求 OPENAI / RSSHUB 等业务 env）；
只跑结构性 schema 检查（`run_structural_checks`）。

面向场景：首次部署、版本升级前的 schema 一致性确认。

## 验收标准

### 命中条件（success path）

- `migrate run` 在空 DB 上执行 → 应用全部 embedded migrations
- 在已迁移 DB 上 `migrate run` → idempotent，无新动作
- `migrate check` 在版本一致时 → exit 0
- SQLite ↔ PostgreSQL 同编号 + basename 的 migration 文件一一对应
- PG 迁移全套在 PG16 上可重复 apply 且每条反向迁移可干净 undo
- migration 0002 backfill 把存量多 active 行降为 superseded
- 即使缺 `OPENAI_API_KEY` 等业务 env，migrate 仍可运行
- summary 输出 current_version

### 失败条件（failure path）

- `migrate check` 先校验已应用的历史（DR-R8-1）：任一行未成功（`success = false`，此前被 `WHERE success` 隐去）/ checksum 不同 /
  有本版本不认识的额外版本 / 缺一个低于已应用版本的版本（缺口）→ exit 1，`migrate_check_drift`；**同时**缺后续版本时也报 drift，
  不报 pending（R7：0007 checksum 错又缺 0008–0011 的库曾报 pending，手册据此继续 `migrate run`）。
  （DR-S1：此前只比版本号，这类库返回 0，而写命令随后被 sqlx 拒绝）
- 历史合法且是内嵌历史的前缀、后面还有版本 → exit 1，`migrate_check_pending`，pending 只按 up 脚本列出、每个版本一次
- 没有 `_sqlx_migrations` 表 = 空库（全部 pending）；只按 catalog / 错误码判断（SQLite `sqlite_master`、PostgreSQL SQLSTATE `42P01`），
  不按错误文字——读历史表的权限错误（PG `42501`，消息里含表名）是 `StorageError`，不当作空库
- DB 不可达 / 权限不足 → `StorageError`，exit 1
- migration 文件本身 SQL 错 → 失败回滚
- partial unique index 在 0002 之后必须仍然成立（任何重复 active 必被 0002 修复或失败）

## 测试覆盖

| 测试名 | 路径 | 覆盖标准 |
|---|---|---|
| `args_parsing_parses_migrate_run_subcommand` | `crates/cli/tests/args_parsing_tests.rs` | `run` 解析 |
| `args_parsing_parses_migrate_check_subcommand` | 同上 | `check` 解析 |
| `migrate_summary_pretty_renders` | `crates/cli/tests/w9c_cli_tests.rs` | summary pretty |
| `migrate_summary_serializes_current_version` | 同上 | summary JSON |
| `migrations_sqlite_and_postgres_have_matching_numbers_and_basenames` | `crates/storage/tests/migration_pair_parity_tests.rs` | 双方言对齐 |
| `postgres_migrations_apply_idempotent_and_undo_clean_on_pg16` | `crates/storage/tests/migrations_postgres_apply_tests.rs` | PG 迁移 |
| `backfill_keeps_single_kind_single_row_as_active` | `crates/storage/tests/migration_0002_backfill_tests.rs` | 0002 backfill |
| `backfill_demotes_extra_rows_to_superseded_keeping_max_id_active` | 同上 | 0002 多 active 降级 |
| `backfill_demotes_retired_rows_regardless_of_max_id` | 同上 | retired 降级 |
| `backfill_independently_handles_multiple_kinds` | 同上 | 多 kind 独立 |
| `partial_unique_index_holds_after_backfill` | 同上 | partial unique |
| `fresh_db_with_no_existing_rows_applies_0002_cleanly` | 同上 | 空 DB 应用 |
| `pg_fixture_creates_isolated_schema_with_full_migrations` | `crates/storage/tests/pg_fixture_smoke_tests.rs` | PG 全量 fixture |
| `check_passes_on_the_exact_embedded_history` | `crates/cli/src/commands/migrate.rs` | check 一致 → Ok |
| `check_lists_each_pending_version_once` | 同上 | 待应用版本只列一次 |
| `check_rejects_a_checksum_mismatch` | 同上 | checksum 漂移 → `migrate_check_drift` |
| `check_rejects_an_unknown_extra_version` | 同上 | 额外版本 → `migrate_check_drift` |
| `check_reports_drift_before_pending` | 同上 | DR-R8-1：缺最新版本 + checksum 错 / 失败行 → `migrate_check_drift` |
| `a_database_without_reindex_jobs_passes_gate` / `a_failing_reindex_jobs_query_does_not_pass_gate` | 同上 | DR-R8-1：`migrate run` 的 reindex 闸门按 catalog 判断表是否存在，查询失败不放行 |
| `sqlite_embedded_versions_are_up_scripts_each_once` / `pg_…` | `crates/storage/tests/migration_state_tests.rs` | 两方言：embedded 只含 up |
| `sqlite_pending_lists_the_unapplied_version_once` / `pg_…` | 同上 | 两方言：pending 去重 |
| `sqlite_exact_check_rejects_a_checksum_mismatch` / `pg_…` | 同上 | 两方言：checksum 漂移 |
| `sqlite_exact_check_rejects_an_unknown_extra_version` / `pg_…` | 同上 | 两方言：额外版本 |
| `sqlite_history_is_validated_before_pending_is_reported` / `pg_…` | 同上 | DR-R8-1 两方言：落后一个版本的库上，合法 → pending；checksum / 失败行 / 缺口 / 额外版本 → drift |
| `sqlite_missing_history_table_is_an_empty_database` / `pg_missing_history_table_is_an_empty_database_but_a_permission_error_is_not` | 同上 | DR-R8-1：无历史表 = 全部 pending；PG 权限错误不当作空库 |
| `sqlite_table_exists_asks_the_catalog` / `pg_table_exists_asks_the_catalog_through_search_path` | 同上 | DR-R8-1：catalog 判断表是否存在 |

## 当前状态

`passing`

CI `migrate` job 用 PG service container 端到端跑 migrate run。

## 相关文档

- 设计：[../../plan/05-storage.md](../../plan/05-storage.md) §7 migration
- 多方言：[../pipelines/05-multi-dialect-storage.md](../pipelines/05-multi-dialect-storage.md)
- 部署：[../../plan/12-deployment.md](../../plan/12-deployment.md) §首次 migrate
- 决策：`../../adr/0005-storage-pool-dual-dialect.md`
