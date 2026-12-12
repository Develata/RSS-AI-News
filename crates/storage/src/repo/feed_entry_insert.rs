use async_trait::async_trait;
use sqlx::{Postgres, Sqlite, pool::PoolConnection};

use super::feed_entry::{FeedEntryInsertOutcome, FeedEntryWriter, NewFeedEntry};
use super::feed_entry_sql::INSERT_FEED_ENTRY_SQL;
use crate::{StorageError, StoragePool, classify_db_error};

/// Bound pool occupancy when several sources are ingesting. Each statement
/// still autocommits, so readers can see rows while a source is being written.
const INSERTS_PER_CHECKOUT: usize = 64;

enum InsertConnection {
    Sqlite(PoolConnection<Sqlite>),
    Postgres(PoolConnection<Postgres>),
}

pub(super) struct PooledFeedEntryWriter<'a> {
    pool: &'a StoragePool,
    connection: Option<InsertConnection>,
    remaining: usize,
}

impl<'a> PooledFeedEntryWriter<'a> {
    pub(super) fn new(pool: &'a StoragePool) -> Self {
        Self {
            pool,
            connection: None,
            remaining: 0,
        }
    }
}

#[async_trait]
impl FeedEntryWriter for PooledFeedEntryWriter<'_> {
    async fn insert(
        &mut self,
        entry: &NewFeedEntry,
    ) -> Result<FeedEntryInsertOutcome, StorageError> {
        let connection = match &mut self.connection {
            Some(connection) => connection,
            None => {
                let acquired = match self.pool {
                    StoragePool::Sqlite(pool) => pool.acquire().await.map(InsertConnection::Sqlite),
                    StoragePool::Postgres(pool) => {
                        pool.acquire().await.map(InsertConnection::Postgres)
                    }
                }
                .map_err(|error| entry_error(error, entry))?;
                self.remaining = INSERTS_PER_CHECKOUT;
                self.connection.insert(acquired)
            }
        };
        // sqlx type-checks the same bindings against both concrete executors.
        macro_rules! insert_on {
            ($conn:expr) => {
                sqlx::query_scalar::<_, i64>(INSERT_FEED_ENTRY_SQL)
                    .bind(entry.source_id)
                    .bind(&entry.feed_entry_uid)
                    .bind(&entry.normalized_link)
                    .bind(&entry.link_hash)
                    .bind(&entry.title_raw)
                    .bind(&entry.summary_raw)
                    .bind(entry.published_at)
                    .bind(entry.discovered_at)
                    .fetch_optional(&mut **$conn)
                    .await
            };
        }
        let inserted = match connection {
            InsertConnection::Sqlite(conn) => insert_on!(conn),
            InsertConnection::Postgres(conn) => insert_on!(conn),
        };
        let outcome = match inserted {
            Ok(Some(id)) => Ok(FeedEntryInsertOutcome::Inserted(id)),
            Ok(None) => Ok(FeedEntryInsertOutcome::UidDuplicate),
            Err(sqlx::Error::Database(ref error)) if canonical_link_conflict(error.as_ref()) => {
                Ok(FeedEntryInsertOutcome::LinkDuplicate)
            }
            Err(error) => Err(entry_error(error, entry)),
        };
        self.remaining -= 1;
        if self.remaining == 0 || outcome.is_err() {
            self.connection = None;
        }
        outcome
    }
}

fn entry_error(error: sqlx::Error, entry: &NewFeedEntry) -> StorageError {
    classify_db_error(
        error,
        "feed_entries",
        format!("{}/{}", entry.source_id, entry.feed_entry_uid),
    )
}

fn canonical_link_conflict(error: &dyn sqlx::error::DatabaseError) -> bool {
    match error.code().as_deref() {
        // SQLite reports the indexed columns instead of the partial index name.
        Some("2067") => error.message() == "UNIQUE constraint failed: feed_entries.link_hash",
        Some("23505") => {
            error.table() == Some("feed_entries")
                && error.constraint() == Some("uq_feed_entries_link_hash_canonical")
        }
        _ => false,
    }
}
