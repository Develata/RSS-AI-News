//! R22 (X1): which database a pool opened, for `rss-ai-news
//! database-identity`. Read-only: two `PRAGMA`s on SQLite, one `SELECT` on
//! PostgreSQL; no table of the schema is read, so any schema version works.

use crate::{StorageError, StoragePool};

/// The SQL `database-identity` runs on PostgreSQL. The runbooks run the same
/// text through `psql -X -At` and compare the two outputs, so it is kept
/// verbatim. The database name is hex-encoded, so the value is ASCII whatever
/// the client encoding.
pub const POSTGRES_IDENTITY_SQL: &str = "SELECT 'postgres|' || encode(convert_to(current_database(), 'UTF8'), 'hex') || '|' || d.oid::text || '|' || extract(epoch FROM pg_postmaster_start_time())::text FROM pg_database d WHERE d.datname = current_database()";

/// What a pool opened, as the database itself reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenedDatabase {
    /// The `file` of the `main` row of `PRAGMA database_list` (empty for an
    /// in-memory database) and `PRAGMA encoding`, both on one connection.
    Sqlite { file: String, encoding: String },
    /// The single value of [`POSTGRES_IDENTITY_SQL`].
    Postgres { token: String },
}

pub async fn opened_database(pool: &StoragePool) -> Result<OpenedDatabase, StorageError> {
    match pool {
        StoragePool::Sqlite(pool) => {
            let mut connection = pool.acquire().await?;
            let databases: Vec<(i64, String, String)> = sqlx::query_as("PRAGMA database_list")
                .fetch_all(&mut *connection)
                .await?;
            let file = databases
                .into_iter()
                .find(|(_, name, _)| name == "main")
                .map(|(_, _, file)| file)
                .unwrap_or_default();
            let encoding: String = sqlx::query_scalar("PRAGMA encoding")
                .fetch_one(&mut *connection)
                .await?;
            Ok(OpenedDatabase::Sqlite { file, encoding })
        }
        StoragePool::Postgres(pool) => {
            let token: String = sqlx::query_scalar(POSTGRES_IDENTITY_SQL)
                .fetch_one(pool)
                .await?;
            Ok(OpenedDatabase::Postgres { token })
        }
    }
}
