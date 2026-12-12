pub mod deep_scan;
pub mod health;

use rss_ai_news_storage::{StoragePool, repo::sqlite_instant_cutoff};
use time::OffsetDateTime;

/// WHERE suffixes for doctor checks that share storage's lease cutoff.
/// The expired check binds the cutoff at $1. Budget checks bind their
/// budget at $1 and use the unleased-or-expired condition with $2.
struct LeaseFilters {
    cutoff: OffsetDateTime,
    expired: &'static str,
    unleased_or_expired: &'static str,
}

impl LeaseFilters {
    fn new(pool: &StoragePool, now: OffsetDateTime) -> Self {
        match pool {
            StoragePool::Sqlite(_) => Self {
                cutoff: sqlite_instant_cutoff(now),
                expired: " AND COALESCE(julianday(lease_expires_at) < julianday($1), lease_expires_at < $1)",
                unleased_or_expired: " AND (lease_expires_at IS NULL OR COALESCE(julianday(lease_expires_at) < julianday($2), lease_expires_at < $2))",
            },
            StoragePool::Postgres(_) => Self {
                cutoff: now,
                expired: " AND lease_expires_at < $1",
                unleased_or_expired: " AND (lease_expires_at IS NULL OR lease_expires_at < $2)",
            },
        }
    }
}
