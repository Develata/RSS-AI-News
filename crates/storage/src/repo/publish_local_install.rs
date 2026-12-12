//! Serialize the final installation of a staged local report with every DB
//! commit to the same destination. Both normal and recovered installs use
//! the commit order that the pending-rename inventory reports.
use sqlx::{Postgres, Sqlite, Transaction};

use super::publish_record_sql::{
    CLEAR_PENDING_RENAME_SQL, LOCAL_INSTALL_PG_SQL, LOCAL_INSTALL_SQLITE_SQL,
    LOCK_LOCAL_PATH_PG_SQL, SET_READ_COMMITTED_PG_SQL,
};
use crate::{StorageError, StoragePool};

pub enum LocalInstallDecision {
    /// The record no longer carries this exact pending path and temp file.
    Missing,
    /// A later commit has superseded the report. Its pending mark was cleared.
    Superseded,
    Current(LocalInstallGuard),
}

enum InstallTransaction {
    Sqlite(Transaction<'static, Sqlite>),
    Postgres(Transaction<'static, Postgres>),
}

/// Holds SQLite's write lock or PostgreSQL's path advisory and record locks
/// while the caller installs the already staged file. Dropping the guard
/// rolls back and keeps the pending rename for a later attempt.
#[must_use = "keep the guard through final file installation"]
pub struct LocalInstallGuard {
    tx: InstallTransaction,
    id: i64,
    temp: String,
}

impl LocalInstallGuard {
    /// The staged file is in place. Clear its marker and release the locks.
    pub async fn complete(self) -> Result<(), StorageError> {
        let Self { tx, id, temp } = self;
        macro_rules! clear_and_commit {
            ($tx:ident) => {{
                let cleared = sqlx::query(CLEAR_PENDING_RENAME_SQL)
                    .bind(id)
                    .bind(&temp)
                    .execute(&mut *$tx)
                    .await?;
                if cleared.rows_affected() != 1 {
                    return Err(StorageError::Conflict {
                        table: "publish_records".into(),
                        key: id.to_string(),
                    });
                }
                $tx.commit().await?;
            }};
        }
        match tx {
            InstallTransaction::Sqlite(mut tx) => clear_and_commit!(tx),
            InstallTransaction::Postgres(mut tx) => clear_and_commit!(tx),
        }
        Ok(())
    }
}

pub(super) async fn lock(
    storage: &StoragePool,
    id: i64,
    temp: &str,
    path: &str,
) -> Result<LocalInstallDecision, StorageError> {
    let (tx, pending): (_, Option<(bool, bool)>) = match storage {
        StoragePool::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            let pending = sqlx::query_as(LOCAL_INSTALL_SQLITE_SQL)
                .bind(id)
                .bind(temp)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await?;
            (InstallTransaction::Sqlite(tx), pending)
        }
        StoragePool::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            sqlx::query(SET_READ_COMMITTED_PG_SQL)
                .execute(&mut *tx)
                .await?;
            sqlx::query(LOCK_LOCAL_PATH_PG_SQL)
                .bind(path)
                .execute(&mut *tx)
                .await?;
            let pending = sqlx::query_as(LOCAL_INSTALL_PG_SQL)
                .bind(id)
                .bind(temp)
                .bind(path)
                .fetch_optional(&mut *tx)
                .await?;
            (InstallTransaction::Postgres(tx), pending)
        }
    };
    let Some((valid_time, superseded)) = pending else {
        return Ok(LocalInstallDecision::Missing);
    };
    if !valid_time {
        return Err(StorageError::Corruption(format!(
            "publish record {id}: pending rename has no valid commit time"
        )));
    }
    let guard = LocalInstallGuard {
        tx,
        id,
        temp: temp.to_owned(),
    };
    if superseded {
        guard.complete().await?;
        Ok(LocalInstallDecision::Superseded)
    } else {
        Ok(LocalInstallDecision::Current(guard))
    }
}
