use sqlx::{FromRow, PgPool, SqlitePool};

use crate::{StorageError, StoragePool};

/// 按 backend 分发到对应方言目录的 migration。
///
/// W11-P3-A：迁出旧的 `&SqlitePool` 签名，统一接 `&StoragePool`，
/// 两侧 migration 文件路径分别相对 `crates/storage/`：
///   - SQLite: `../../migrations/sqlite`
///   - Postgres: `../../migrations/postgres`
///
/// `sqlx::migrate!` 的路径解析基准是 `CARGO_MANIFEST_DIR`（调用宏的 crate 根）。
pub async fn run_migrations(pool: &StoragePool) -> Result<(), StorageError> {
    match pool {
        StoragePool::Sqlite(p) => run_sqlite_migrations(p).await,
        StoragePool::Postgres(p) => run_postgres_migrations(p).await,
    }
}

async fn run_sqlite_migrations(pool: &SqlitePool) -> Result<(), StorageError> {
    sqlx::migrate!("../../migrations/sqlite")
        .run(pool)
        .await
        .map_err(|error| StorageError::Migration(error.to_string()))
}

async fn run_postgres_migrations(pool: &PgPool) -> Result<(), StorageError> {
    sqlx::migrate!("../../migrations/postgres")
        .run(pool)
        .await
        .map_err(|error| StorageError::Migration(error.to_string()))
}

/// codex P4 评审 MEDIUM-2 修复：返回当前 backend 内嵌 migration 集合的所有版本号
/// （从 `sqlx::migrate!` 宏编译期解析的 `migrations/sqlite|postgres` 目录），
/// 让 `cli migrate check` 能与 `_sqlx_migrations` 表对比检测 pending drift。
///
/// `sqlx::migrate!` 必须在 caller 处展开（宏路径相对 CARGO_MANIFEST_DIR），所以
/// 该 helper 必须留在 storage crate；cli 通过本函数获取版本号清单。
///
/// Only up scripts count (DR-S1): every reversible migration is embedded twice
/// (`.up.sql` and `.down.sql`, same version), so listing all of them repeated
/// each pending version. The result has each version once, ascending, and is
/// the same set [`ensure_migration_state_exact`] compares against.
pub fn embedded_migration_versions(pool: &StoragePool) -> Vec<i64> {
    match pool {
        StoragePool::Sqlite(_) => sqlx::migrate!("../../migrations/sqlite")
            .iter()
            .filter(|m| m.migration_type.is_up_migration())
            .map(|m| m.version)
            .collect(),
        StoragePool::Postgres(_) => sqlx::migrate!("../../migrations/postgres")
            .iter()
            .filter(|m| m.migration_type.is_up_migration())
            .map(|m| m.version)
            .collect(),
    }
}

#[derive(Debug, FromRow)]
struct AppliedMigrationMetadata {
    version: i64,
    checksum: Vec<u8>,
    success: bool,
}

const HISTORY_QUERY: &str =
    "SELECT version, checksum, success FROM _sqlx_migrations ORDER BY version";

/// PostgreSQL SQLSTATE `undefined_table`.
const PG_UNDEFINED_TABLE: &str = "42P01";

/// Every row of `_sqlx_migrations`, or `None` when the table does not exist
/// (a fresh database). DR-R8-1: "does not exist" is decided structurally,
/// never from message text, so e.g. a PostgreSQL permission error on the
/// table (whose message names it) is an error, not an empty database.
/// PostgreSQL: SQLSTATE 42P01 on the query itself. SQLite has no error code
/// specific to a missing table (it is the generic `SQLITE_ERROR`), so the
/// catalog `sqlite_master` is asked instead.
async fn read_history(
    pool: &StoragePool,
) -> Result<Option<Vec<AppliedMigrationMetadata>>, StorageError> {
    match pool {
        StoragePool::Sqlite(p) => {
            if !table_exists(pool, "_sqlx_migrations").await? {
                return Ok(None);
            }
            sqlx::query_as::<_, AppliedMigrationMetadata>(HISTORY_QUERY)
                .fetch_all(p)
                .await
                .map(Some)
                .map_err(StorageError::from)
        }
        StoragePool::Postgres(p) => {
            match sqlx::query_as::<_, AppliedMigrationMetadata>(HISTORY_QUERY)
                .fetch_all(p)
                .await
            {
                Ok(rows) => Ok(Some(rows)),
                Err(sqlx::Error::Database(error))
                    if error.code().as_deref() == Some(PG_UNDEFINED_TABLE) =>
                {
                    Ok(None)
                }
                Err(error) => Err(StorageError::from(error)),
            }
        }
    }
}

/// Whether `table` exists, asked of the catalog (DR-R8-1) rather than
/// inferred from a failed query's message: SQLite `sqlite_master`;
/// PostgreSQL `to_regclass`, which resolves the name through the session's
/// `search_path` like an unqualified query does and needs no privilege on the
/// table itself, so a permission problem surfaces on the real query.
pub async fn table_exists(pool: &StoragePool, table: &str) -> Result<bool, StorageError> {
    match pool {
        StoragePool::Sqlite(p) => sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(p)
        .await
        .map(|count| count > 0)
        .map_err(StorageError::from),
        StoragePool::Postgres(p) => {
            sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
                .bind(table)
                .fetch_one(p)
                .await
                .map_err(StorageError::from)
        }
    }
}

/// 只读取得已成功应用的 migration 版本。全新但已存在的空 DB 没有
/// `_sqlx_migrations`，按 0 applied 处理（按表是否存在判断，见 `read_history`）；
/// 其它错误原样返回。
pub async fn applied_migration_versions(pool: &StoragePool) -> Result<Vec<i64>, StorageError> {
    Ok(read_history(pool)
        .await?
        .unwrap_or_default()
        .into_iter()
        .filter(|row| row.success)
        .map(|row| row.version)
        .collect())
}

/// 计算代码内嵌但尚未成功应用的版本；纯内存、保持 embedded 顺序。
pub fn pending_migration_versions(pool: &StoragePool, applied: &[i64]) -> Vec<i64> {
    embedded_migration_versions(pool)
        .into_iter()
        .filter(|version| !applied.contains(version))
        .collect()
}

/// The database's migration history against this build's (DR-R8-1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationHistory {
    /// Exactly the embedded history.
    Current { applied: Vec<i64> },
    /// A valid prefix of the embedded history (possibly empty: a fresh
    /// database); `pending` are the embedded up versions after it, ascending.
    Pending {
        applied: Vec<i64>,
        pending: Vec<i64>,
    },
}

fn embedded_up_with_checksums(pool: &StoragePool) -> Vec<(i64, Vec<u8>)> {
    match pool {
        StoragePool::Sqlite(_) => sqlx::migrate!("../../migrations/sqlite")
            .iter()
            .filter(|migration| migration.migration_type.is_up_migration())
            .map(|migration| (migration.version, migration.checksum.to_vec()))
            .collect(),
        StoragePool::Postgres(_) => sqlx::migrate!("../../migrations/postgres")
            .iter()
            .filter(|migration| migration.migration_type.is_up_migration())
            .map(|migration| (migration.version, migration.checksum.to_vec()))
            .collect(),
    }
}

/// Compare the applied history with the embedded one, read-only.
///
/// The applied rows are validated **first**, every one of them: a row not
/// marked successful (a failed or interrupted migration), a version this
/// build does not know, or a checksum that differs is drift, returned as
/// [`StorageError::Migration`] even when later versions are also missing.
/// Only a history that passes and is a prefix of the embedded versions
/// yields [`MigrationHistory::Pending`] with the versions after it; a gap
/// (a missing version below an applied one) is drift too. No table at all
/// is the empty prefix.
pub async fn migration_history(pool: &StoragePool) -> Result<MigrationHistory, StorageError> {
    let rows = read_history(pool).await?.unwrap_or_default();
    let embedded = embedded_up_with_checksums(pool);

    for row in &rows {
        if !row.success {
            return Err(StorageError::Migration(format!(
                "migration {} is recorded as failed (success = false); \
                 inspect the database before migrating",
                row.version
            )));
        }
        match embedded.iter().find(|(version, _)| *version == row.version) {
            None => {
                return Err(StorageError::Migration(format!(
                    "migration {} is applied but unknown to this build \
                     (a newer build migrated this database?)",
                    row.version
                )));
            }
            Some((_, checksum)) if checksum.as_slice() != row.checksum.as_slice() => {
                return Err(StorageError::Migration(format!(
                    "migration {} checksum mismatch",
                    row.version
                )));
            }
            Some(_) => {}
        }
    }

    let applied: Vec<i64> = rows.iter().map(|row| row.version).collect();
    let prefix: Vec<i64> = embedded
        .iter()
        .take(applied.len())
        .map(|(version, _)| *version)
        .collect();
    if applied != prefix {
        let missing: Vec<i64> = prefix
            .iter()
            .copied()
            .filter(|version| !applied.contains(version))
            .collect();
        return Err(StorageError::Migration(format!(
            "migration history is not a prefix of this build's: {missing:?} missing \
             below applied version {}",
            applied.last().copied().unwrap_or_default()
        )));
    }
    let pending: Vec<i64> = embedded
        .iter()
        .skip(applied.len())
        .map(|(version, _)| *version)
        .collect();
    if pending.is_empty() {
        Ok(MigrationHistory::Current { applied })
    } else {
        Ok(MigrationHistory::Pending { applied, pending })
    }
}

/// Fail closed unless the database migration history is exactly the embedded
/// history for the selected backend ([`migration_history`] is `Current`).
pub async fn ensure_migration_state_exact(pool: &StoragePool) -> Result<(), StorageError> {
    match migration_history(pool).await? {
        MigrationHistory::Current { .. } => Ok(()),
        MigrationHistory::Pending { pending, .. } => Err(StorageError::Migration(format!(
            "{} migration(s) pending: {pending:?}",
            pending.len()
        ))),
    }
}
