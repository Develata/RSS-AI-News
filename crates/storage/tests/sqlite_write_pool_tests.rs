//! R8 P7: the SQLite write pool commits durably.

mod common;

use common::make_test_pool_with_connections;

/// Every connection of the write pool runs WAL with `synchronous = FULL`
/// (2): a commit that returned survives a power loss or OS crash, so the
/// send authorisation is durable before the GitHub write it clears.
#[tokio::test]
async fn every_write_pool_connection_is_wal_with_synchronous_full() {
    let (_dir, pool) = make_test_pool_with_connections(2).await;
    let mut first = pool.acquire().await.unwrap();
    let mut second = pool.acquire().await.unwrap();
    for connection in [&mut first, &mut second] {
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut **connection)
            .await
            .unwrap();
        assert_eq!(synchronous, 2, "FULL");
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut **connection)
            .await
            .unwrap();
        assert_eq!(journal, "wal");
    }
}
