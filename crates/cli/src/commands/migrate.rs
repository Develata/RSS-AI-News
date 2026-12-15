use std::io::{self, Write};

use rss_ai_news_config as config;
use rss_ai_news_storage::{
    MigrationHistory, ReindexJobRepo, ReindexJobRepository, StorageError, StoragePool,
    applied_migration_versions, migration_history, pending_migration_versions, repo::legacy_ai,
    run_migrations, table_exists,
};
use serde::Serialize;

use crate::{args::Cli, db_url::resolve_storage_url, error::CliError, output::CommandSummary};

#[derive(Debug, Clone, Serialize)]
pub struct MigrateCommandSummary {
    pub action: String,
    pub applied_versions: Vec<i64>,
    pub current_version: Option<i64>,
}

impl CommandSummary for MigrateCommandSummary {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        writeln!(writer, "Migrate {} completed:", self.action)?;
        writeln!(
            writer,
            "  Current version: {}",
            self.current_version
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string())
        )?;
        writeln!(
            writer,
            "  Applied migrations: {}",
            self.applied_versions.len()
        )
    }
}

// migrate is an infrastructure command: it only opens the configured backend
// (SQLite or PG) and runs the embedded schema migrations. It must not be gated
// by OPENAI_* / RSSHUB_BASE_URL env presence — those are business-credential
// concerns enforced for AI / fetch commands by `validate::run_general_checks`.
// See loader::load_skip_env_checks.
//
// W11-P3-A-fix1.H1：`cli migrate` 是 driver=postgres 的唯一放行入口，
// 必须走 StoragePool::build 真实路由（不再硬走 SQLite）。其它命令在
// build_run_context 入口对 driver=postgres fail-fast。
pub async fn run(
    cli: &Cli,
    accept_legacy_holds: Option<i64>,
) -> Result<MigrateCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let pool = open_pool(&loaded).await?;
    // F15-11 W9-F4：cli-semantics §4.8 line 312 —— `migrate run` 与
    // `running`/`pending` reindex_job 互斥。在执行任何 schema 升级前必须
    // 先确认无 active reindex（schema 与 rule-version 升级职责边界明确：
    // schema 走 migrate / rule version 走 reindex，二者不应交叉）。
    //
    // 注：本检查依赖 reindex_jobs 表已存在。若库尚未跑过 migration 0002
    // （即 reindex_jobs 表未创建），list_running 会因 missing table 返
    // StorageError；该路径仅在"全新 DB 首次 migrate run"时触发，此时
    // 也不可能有 active reindex_job，故捕获并视为 0 active job。
    assert_no_running_reindex(&pool).await?;
    let applied = applied_migration_versions(&pool).await?;
    check_legacy_queue(&pool, &applied, accept_legacy_holds).await?;
    run_migrations(&pool).await?;
    summary("run", &pool).await
}

// This is a deployment check on a quiesced database. A count is not a lock:
// never run old writers concurrently with schema changes.
async fn check_legacy_queue(
    pool: &StoragePool,
    applied: &[i64],
    accepted: Option<i64>,
) -> Result<(), CliError> {
    if applied.contains(&1) && !applied.contains(&14) {
        let count = legacy_ai::unproven_count(pool).await?;
        if count != accepted.unwrap_or(0) {
            return Err(CliError::LegacyReviewRequired { count });
        }
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Retirement {
    action: &'static str,
    category: String,
    task_id: i64,
    prompt_version: i64,
}

impl CommandSummary for Retirement {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        writeln!(
            writer,
            "Retired held legacy task {} in {} (prompt {}). No request sent.",
            self.task_id, self.category, self.prompt_version
        )
    }
}

pub async fn retire_legacy(
    cli: &Cli,
    task_id: i64,
    prompt_version: i64,
    confirm: bool,
) -> Result<Retirement, CliError> {
    let category = cli
        .category
        .as_ref()
        .filter(|c| confirm && !c.trim().is_empty())
        .ok_or(CliError::LegacyConfirmationRequired)?;
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let pool = open_pool(&loaded).await?;
    check_pool(&pool).await?;
    assert_no_running_reindex(&pool).await?;
    if !legacy_ai::retire_held(&pool, category, task_id, prompt_version).await? {
        return Err(CliError::LegacyRetirementRefused);
    }
    Ok(Retirement {
        action: "retire-legacy",
        category: category.clone(),
        task_id,
        prompt_version,
    })
}

pub async fn check(cli: &Cli) -> Result<MigrateCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let pool = open_pool(&loaded).await?;
    // `migrate check` 仅查询版本号，**不阻塞**：cli-semantics §4.8 line 312
    // 只要求 `migrate run` 互斥；check 是只读探测，allowed during reindex
    // —— 否则 oncall 无法在排查时确认 schema 状态。
    //
    // codex P4 评审 MEDIUM-2 修复：原 check 仅查 `_sqlx_migrations` 版本号，
    // 不与代码内嵌 migration 列表对比 → 空库 / 漏 migration 也"check 成功"。
    // 改：对比 embedded vs applied，任一 embedded 版本未 applied 即视为
    // pending drift，返 `CliError::MigrateCheckPending`（exit code 1，CI
    // 可据此分类）。
    check_pool(&pool).await
}

/// `migrate check` on an open pool (DR-S1). Exit 0 only when the database
/// history is exactly the embedded one, the same rule writers (sqlx) and
/// `doctor` apply, through [`migration_history`] (DR-R8-1):
/// 1. the applied history is validated first — a failed row, a version this
///    build does not know, a checksum mismatch or a gap →
///    [`CliError::MigrateCheckDrift`], even when versions are also missing;
/// 2. only a valid prefix reports the embedded **up** versions after it →
///    [`CliError::MigrateCheckPending`] (each once, ascending);
/// 3. otherwise the history is exact: exit 0.
///
/// Read-only: nothing is written.
pub(crate) async fn check_pool(pool: &StoragePool) -> Result<MigrateCommandSummary, CliError> {
    match migration_history(pool).await {
        Ok(MigrationHistory::Current { applied }) => Ok(MigrateCommandSummary {
            action: "check".to_string(),
            current_version: applied.iter().copied().max(),
            applied_versions: applied,
        }),
        Ok(MigrationHistory::Pending { applied, pending }) => Err(CliError::MigrateCheckPending {
            pending,
            applied_count: applied.len(),
        }),
        Err(StorageError::Migration(detail)) => Err(CliError::MigrateCheckDrift { detail }),
        Err(other) => Err(CliError::Storage(other)),
    }
}

/// The migration step every write command takes when it opens the database
/// (`open_write_storage`, DR-S3).
///
/// When embedded migrations are pending it applies the same reindex
/// exclusion as an explicit `migrate run` (F15-11): with a `pending` /
/// `running` reindex job the schema is left as it is and the command fails
/// with [`CliError::PendingMigrationsBlockedByRunningReindex`]; otherwise a
/// cron-triggered `run` would change the schema the explicit command just
/// refused to. With nothing pending there is no schema change and no gate.
///
/// `run_migrations` is called in every other case, also when nothing is
/// pending, so sqlx's rejection of a drifted history (checksum mismatch,
/// unknown version) still stops every writer.
pub(crate) async fn migrate_for_write(pool: &StoragePool) -> Result<(), CliError> {
    let applied = applied_migration_versions(pool).await?;
    let pending = pending_migration_versions(pool, &applied);
    if !pending.is_empty() {
        match assert_no_running_reindex(pool).await {
            Ok(()) => {}
            Err(CliError::MigrateBlockedByRunningReindex { job_ids, .. }) => {
                return Err(CliError::PendingMigrationsBlockedByRunningReindex {
                    pending,
                    job_ids,
                });
            }
            Err(other) => return Err(other),
        }
        check_legacy_queue(pool, &applied, None).await?;
    }
    run_migrations(pool).await?;
    Ok(())
}

/// Whether the embedded migrations are all applied (read-only, no gate).
/// `reindex --abort` uses it to stay usable while the write gate above
/// blocks: aborting the job is the remedy that gate names.
pub(crate) async fn has_pending_migrations(pool: &StoragePool) -> Result<bool, CliError> {
    let applied = applied_migration_versions(pool).await?;
    Ok(!pending_migration_versions(pool, &applied).is_empty())
}

/// `migrate run` 阻塞门（F15-11）。若有 `pending`/`running` 状态的
/// reindex_jobs，返回 [`CliError::MigrateBlockedByRunningReindex`]。
///
/// **新库容错**：reindex_jobs 表由 migration 0002 创建；0002 之前的 schema
/// 上没有这张表，视为 0 active job 放行（新库 + 首次 migrate run 不存在
/// active reindex_job 的物理可能性）。DR-R8-1：表是否存在问 catalog
/// （[`table_exists`]），不再按错误文本猜；表存在时 list_running 的任何错误
/// （含权限错误）都透传，闸门不因此放行。
pub(crate) async fn assert_no_running_reindex(pool: &StoragePool) -> Result<(), CliError> {
    // codex P4 评审 HIGH-2 修复：P3-C-2 已让 ReindexJobRepo PG 分支实装，
    // P4-C 让 `cli reindex` 端到端走 PG，PG 库当然可能存在 pending/running
    // reindex_jobs；原 PG special-case 直接 Ok(()) 让 `migrate run` 在
    // reindex 进行中也照样跑 schema migration，违反 F15-11 阻塞门契约。
    //
    // 改：跨方言 list_running()；新库容错保留（reindex_jobs 表不存在 →
    // 0 active job 放行），按 catalog 判断（DR-R8-1）。
    if !table_exists(pool, "reindex_jobs").await? {
        return Ok(());
    }
    let repo = ReindexJobRepo::new_with_storage(pool.clone());
    let rows = repo.list_running().await.map_err(CliError::Storage)?;
    if rows.is_empty() {
        return Ok(());
    }
    let job_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
    Err(CliError::MigrateBlockedByRunningReindex {
        count: job_ids.len(),
        job_ids,
    })
}

/// W11-P3-A-fix1.H1：按 `loaded.app.database.driver` + `loaded.env.database_url`
/// 路由到 [`StoragePool::build`]，让 `cli migrate` 真实成为 PG 入口。
async fn open_pool(loaded: &config::LoadedConfig) -> Result<StoragePool, CliError> {
    let url = resolve_storage_url(loaded)?;
    let app = &loaded.app;
    let busy_timeout_ms = u32::try_from(app.database.busy_timeout_ms).unwrap_or(u32::MAX);
    StoragePool::build(&url, app.database.max_connections, busy_timeout_ms)
        .await
        .map_err(CliError::Storage)
}

async fn summary(action: &str, pool: &StoragePool) -> Result<MigrateCommandSummary, CliError> {
    let applied_versions = applied_migration_versions(pool).await?;
    let current_version = applied_versions.iter().copied().max();
    Ok(MigrateCommandSummary {
        action: action.to_string(),
        applied_versions,
        current_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rss_ai_news_storage::{StoragePool, build_sqlite_pool, run_migrations};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_DB_COUNTER: AtomicUsize = AtomicUsize::new(0);

    async fn make_test_pool() -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().expect("temp dir");
        let counter = TEST_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let db_path = dir.path().join(format!("migrate-{counter}-{nanos}.sqlite"));
        let pool = build_sqlite_pool(&db_path, 1, 5_000).await.expect("pool");
        run_migrations(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect("migrations");
        (dir, pool)
    }

    /// 插入一个 rule_versions 行作为 reindex_jobs.rule_version_id FK target。
    /// 用 status='superseded' 绕开 partial unique（与 storage tests::common
    /// 同 idiom）。
    async fn insert_reindex_rule(pool: &sqlx::SqlitePool, tag: &str) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "INSERT INTO rule_versions (kind, version_tag, description, payload_sha256, status) \
             VALUES ('reindex', ?, 'fixture', ?, 'superseded') RETURNING id",
        )
        .bind(tag)
        .bind(format!("sha-{tag}"))
        .fetch_one(pool)
        .await
        .expect("rule row")
    }

    /// 直接 INSERT 一行指定 state 的 reindex_jobs，绕过 storage 状态机，
    /// 用于构造各分支输入（partial unique 不允许两行同 target 都 active —
    /// 测试用不同 target key 隔离）。terminal 状态需带 finished_at（schema
    /// CHECK 约束 `state != 'completed' OR finished_at IS NOT NULL` 等）。
    async fn insert_reindex_job(
        pool: &sqlx::SqlitePool,
        target: &str,
        state: &str,
        rule_id: i64,
    ) -> i64 {
        let (finished_clause, error_clause, aborted_clause) = match state {
            "completed" => ("datetime('now')", "NULL", "NULL"),
            "failed" => ("datetime('now')", "'test error'", "NULL"),
            "aborted" => ("datetime('now')", "NULL", "'test reason'"),
            _ => ("NULL", "NULL", "NULL"),
        };
        let sql = format!(
            r#"
            INSERT INTO reindex_jobs (
                target, rule_version_id, state, attempt_count,
                lease_owner, lease_expires_at, finished_at, error, aborted_reason
            )
            VALUES (?, ?, ?, 0, NULL, NULL, {finished_clause}, {error_clause}, {aborted_clause})
            RETURNING id
            "#
        );
        // AssertSqlSafe：三个 clause 只取自上面 match 的固定字面量。
        sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql))
            .bind(target)
            .bind(rule_id)
            .bind(state)
            .fetch_one(pool)
            .await
            .expect("reindex_job row")
    }

    #[tokio::test]
    async fn empty_reindex_jobs_table_passes_gate() {
        let (_dir, pool) = make_test_pool().await;
        assert_no_running_reindex(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect("no active job → Ok");
    }

    /// Before migration 0002 there is no `reindex_jobs` table: no job can be
    /// active, the gate passes (decided by the catalog, DR-R8-1).
    #[tokio::test]
    async fn a_database_without_reindex_jobs_passes_gate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pool = build_sqlite_pool(&dir.path().join("fresh.sqlite"), 1, 5_000)
            .await
            .expect("pool");
        assert_no_running_reindex(&StoragePool::Sqlite(pool))
            .await
            .expect("no reindex_jobs table → Ok");
    }

    /// DR-R8-1: when the table exists, a failing query is an error, never
    /// "no active job". (The old text match folded any PostgreSQL message
    /// containing "does not exist", e.g. a missing column, into a pass.)
    #[tokio::test]
    async fn a_failing_reindex_jobs_query_does_not_pass_gate() {
        let (_dir, pool) = make_test_pool().await;
        sqlx::raw_sql(
            "ALTER TABLE reindex_jobs RENAME TO reindex_jobs_moved; \
             CREATE TABLE reindex_jobs (id INTEGER PRIMARY KEY);",
        )
        .execute(&pool)
        .await
        .expect("replace reindex_jobs");
        let error = assert_no_running_reindex(&StoragePool::Sqlite(pool))
            .await
            .expect_err("a broken table must not pass the gate");
        assert!(matches!(error, CliError::Storage(_)), "{error:?}");
    }

    #[tokio::test]
    async fn pending_reindex_job_blocks_migrate_run() {
        let (_dir, pool) = make_test_pool().await;
        let rule_id = insert_reindex_rule(&pool, "v-pending").await;
        let job_id = insert_reindex_job(&pool, "link_hash", "pending", rule_id).await;

        let err = assert_no_running_reindex(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect_err("pending must block");
        match err {
            CliError::MigrateBlockedByRunningReindex { count, job_ids } => {
                assert_eq!(count, 1);
                assert_eq!(job_ids, vec![job_id]);
            }
            other => panic!("expected MigrateBlockedByRunningReindex, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn running_reindex_job_blocks_migrate_run() {
        let (_dir, pool) = make_test_pool().await;
        let rule_id = insert_reindex_rule(&pool, "v-running").await;
        // running 需要 lease_owner 非空（schema 约束），用直接 SQL 写完整
        let job_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO reindex_jobs (
                target, rule_version_id, state, attempt_count,
                lease_owner, lease_expires_at, started_at
            )
            VALUES ('content_hash', ?, 'running', 1, 'worker-a', datetime('now', '+10 minute'), datetime('now'))
            RETURNING id
            "#,
        )
        .bind(rule_id)
        .fetch_one(&pool)
        .await
        .expect("running job");

        let err = assert_no_running_reindex(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect_err("running must block");
        match err {
            CliError::MigrateBlockedByRunningReindex { count, job_ids } => {
                assert_eq!(count, 1);
                assert_eq!(job_ids, vec![job_id]);
            }
            other => panic!("expected MigrateBlockedByRunningReindex, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn terminal_only_reindex_jobs_do_not_block() {
        // 三种终态 completed/aborted/failed 都不应触发阻塞门。
        let (_dir, pool) = make_test_pool().await;
        let rule_id = insert_reindex_rule(&pool, "v-terminal").await;
        for (target, state) in [
            ("link_hash", "completed"),
            ("content_hash", "aborted"),
            ("categories", "failed"),
        ] {
            insert_reindex_job(&pool, target, state, rule_id).await;
        }
        assert_no_running_reindex(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect("terminal-only → Ok");
    }

    #[tokio::test]
    async fn blocked_error_maps_to_runtime_exit_code() {
        // cli-semantics §6: 操作前提不满足 → RuntimeError → exit 1。
        let err = CliError::MigrateBlockedByRunningReindex {
            count: 2,
            job_ids: vec![17, 18],
        };
        assert_eq!(err.error_kind(), "migrate_blocked_by_running_reindex");
        assert_eq!(err.command_name(), "migrate");
        assert!(matches!(
            err.exit_code(),
            crate::exit_code::ExitCode::RuntimeError
        ));
        assert!(err.display_user().contains("17"));
        assert!(err.display_user().contains("18"));
    }

    #[tokio::test]
    async fn lists_all_blocking_job_ids_in_order() {
        // 多 target 同时挂着 pending+running 时，job_ids 必须包含全部。
        let (_dir, pool) = make_test_pool().await;
        let rule_id = insert_reindex_rule(&pool, "v-multi").await;
        let pending_id = insert_reindex_job(&pool, "link_hash", "pending", rule_id).await;
        let running_id = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO reindex_jobs (
                target, rule_version_id, state, attempt_count,
                lease_owner, lease_expires_at, started_at
            )
            VALUES ('content_hash', ?, 'running', 1, 'w', datetime('now', '+10 minute'), datetime('now'))
            RETURNING id
            "#,
        )
        .bind(rule_id)
        .fetch_one(&pool)
        .await
        .expect("running");

        let err = assert_no_running_reindex(&StoragePool::Sqlite(pool.clone()))
            .await
            .expect_err("blocked");
        match err {
            CliError::MigrateBlockedByRunningReindex { count, job_ids } => {
                assert_eq!(count, 2);
                let mut sorted = job_ids;
                sorted.sort();
                let mut expected = vec![pending_id, running_id];
                expected.sort();
                assert_eq!(sorted, expected);
            }
            other => panic!("expected block, got {other:?}"),
        }
    }

    // ── DR-S1: `migrate check` exactness ──────────────────────────────
    // Versions are derived from the embedded up scripts, never hard-coded,
    // so a later migration does not invalidate these tests.

    fn embedded_up_versions() -> Vec<i64> {
        sqlx::migrate!("../../migrations/sqlite")
            .iter()
            .filter(|migration| migration.migration_type.is_up_migration())
            .map(|migration| migration.version)
            .collect()
    }

    /// A database migrated up to `target` (inclusive) only.
    async fn make_pool_up_to(target: i64) -> (tempfile::TempDir, sqlx::SqlitePool) {
        let dir = tempfile::tempdir().expect("temp dir");
        let pool = build_sqlite_pool(&dir.path().join("partial.sqlite"), 1, 5_000)
            .await
            .expect("pool");
        sqlx::migrate!("../../migrations/sqlite")
            .run_to(target, &pool)
            .await
            .expect("partial migrations");
        (dir, pool)
    }

    #[tokio::test]
    async fn check_passes_on_the_exact_embedded_history() {
        let (_dir, pool) = make_test_pool().await;
        let summary = check_pool(&StoragePool::Sqlite(pool))
            .await
            .expect("exact history → Ok");
        assert_eq!(summary.applied_versions, embedded_up_versions());
        assert_eq!(
            summary.current_version,
            embedded_up_versions().last().copied()
        );
    }

    #[tokio::test]
    async fn check_lists_each_pending_version_once() {
        let versions = embedded_up_versions();
        let latest = *versions.last().expect("embedded migrations");
        let previous = versions[versions.len() - 2];
        let (_dir, pool) = make_pool_up_to(previous).await;

        let error = check_pool(&StoragePool::Sqlite(pool))
            .await
            .expect_err("one migration pending");
        match error {
            CliError::MigrateCheckPending {
                pending,
                applied_count,
            } => {
                // Up and down scripts share a version; it is listed once.
                assert_eq!(pending, vec![latest]);
                assert_eq!(applied_count, versions.len() - 1);
            }
            other => panic!("expected MigrateCheckPending, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn check_rejects_a_checksum_mismatch() {
        let (_dir, pool) = make_test_pool().await;
        let first = embedded_up_versions()[0];
        sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = ?")
            .bind(first)
            .execute(&pool)
            .await
            .expect("tamper checksum");

        let error = check_pool(&StoragePool::Sqlite(pool))
            .await
            .expect_err("checksum drift must not exit 0");
        assert_eq!(error.error_kind(), "migrate_check_drift");
        assert!(matches!(
            error.exit_code(),
            crate::exit_code::ExitCode::RuntimeError
        ));
        assert!(
            error.display_user().contains("checksum mismatch"),
            "{}",
            error.display_user()
        );
    }

    #[tokio::test]
    async fn check_rejects_an_unknown_extra_version() {
        let (_dir, pool) = make_test_pool().await;
        let extra = embedded_up_versions().last().copied().expect("embedded") + 1;
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (?, 'from a newer build', TRUE, X'00', 0)",
        )
        .bind(extra)
        .execute(&pool)
        .await
        .expect("extra version row");

        let error = check_pool(&StoragePool::Sqlite(pool))
            .await
            .expect_err("a version this build does not know must not exit 0");
        assert_eq!(error.error_kind(), "migrate_check_drift");
        assert_eq!(error.command_name(), "migrate");
    }

    /// DR-R8-1: drift and pending together report drift. Before, a database
    /// one migration behind with a tampered or failed earlier row reported
    /// `migrate_check_pending` and the operator ran `migrate run`.
    #[tokio::test]
    async fn check_reports_drift_before_pending() {
        let versions = embedded_up_versions();
        let previous = versions[versions.len() - 2];
        for (tamper, needle) in [
            (
                "UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = ?",
                "checksum mismatch",
            ),
            (
                "UPDATE _sqlx_migrations SET success = FALSE WHERE version = ?",
                "recorded as failed",
            ),
        ] {
            let (_dir, pool) = make_pool_up_to(previous).await;
            sqlx::query(tamper)
                .bind(versions[0])
                .execute(&pool)
                .await
                .expect("tamper");
            let error = check_pool(&StoragePool::Sqlite(pool))
                .await
                .expect_err("drift + pending must not pass");
            assert_eq!(error.error_kind(), "migrate_check_drift", "{tamper}");
            assert!(
                error.display_user().contains(needle),
                "{tamper}: {}",
                error.display_user()
            );
        }
    }
}
