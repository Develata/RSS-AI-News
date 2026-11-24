//! Publish 阶段态崩溃恢复 + 耗尽收口不变量。
//!
//! Publish 是阶段驱动状态机：每阶段各自 claim 自己的输入态（pending /
//! snapshot_frozen / rendered / stored_local），advance 成功即清 lease。故进程
//! 在阶段之间崩溃，会把 record 留在某个中间态、lease 已清。本文件锁两条恢复
//! 不变量，防止"claim 只认 pending、一趟 advance 到底"这类改动悄悄引回死状态：
//!
//!   1. 中间态 + 清 lease + 预算未耗尽 → 只能被**对应阶段**的 claim 续跑（不串台），
//!      claim 后 attempt_count 自增。保证崩溃后没有"无人认领"的非终态。
//!   2. 中间态 + 过期 lease + 预算耗尽 → reclaim 清 lease 后，terminalize sweep
//!      把四个阶段态全部收口到 failed（既不无限重试，也不卡死）。

mod common;

use rss_ai_news_storage::{
    ClaimRequest, NewPublishRecord, PublishRecordRepo, PublishRecordRepository, build_owner_id,
    lease_expires_at,
};
use sqlx::SqlitePool;
use time::{Duration, OffsetDateTime};

use common::{insert_rule, make_test_pool};

const MAX_ATTEMPTS: u32 = 5;

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_700_000_000).expect("valid timestamp")
}

/// 建一条 publish_record 并强制其 state / attempt_count / lease 字段，
/// 模拟崩溃后留存的中间态行。`lease_until = None` 表示 lease 已清。
async fn seed_record(
    pool: &SqlitePool,
    key: &str,
    state: &str,
    attempt_count: i64,
    lease_until: Option<OffsetDateTime>,
) -> i64 {
    let render_id = insert_rule(
        pool,
        "render",
        &format!("render-{key}"),
        &format!("rsha-{key}"),
    )
    .await;
    let policy_id = insert_rule(
        pool,
        "selection_policy",
        &format!("policy-{key}"),
        &format!("psha-{key}"),
    )
    .await;
    let repo = PublishRecordRepo::new(pool.clone());
    let id = repo
        .create_if_new(&NewPublishRecord {
            idempotency_key: key.to_string(),
            category_key: "ai".to_string(),
            report_date: "2026-06-10".to_string(),
            target_timezone: "Asia/Shanghai".to_string(),
            render_version: render_id,
            selection_policy_version: policy_id,
            remote_target: None,
        })
        .await
        .expect("create should succeed")
        .expect("record should be new");
    let lease_owner = lease_until.map(|_| "dead-worker".to_string());
    sqlx::query(
        "UPDATE publish_records SET state = ?, attempt_count = ?, stage_attempt_count = ?, lease_owner = ?, lease_expires_at = ? WHERE id = ?",
    )
    .bind(state)
    .bind(attempt_count)
    // Crash-recovery rows spent their attempts in the current stage (ADR 0012).
    .bind(attempt_count)
    .bind(lease_owner)
    .bind(lease_until)
    .bind(id)
    .execute(pool)
    .await
    .expect("seed update should succeed");
    id
}

async fn attempt_count(pool: &SqlitePool, id: i64) -> i64 {
    sqlx::query_scalar("SELECT attempt_count FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("record should be readable")
}

async fn record_state(pool: &SqlitePool, id: i64) -> String {
    sqlx::query_scalar("SELECT state FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("record should be readable")
}

fn claim_req(owner: &str) -> ClaimRequest {
    ClaimRequest {
        owner: owner.to_string(),
        now: now(),
        lease_expires_at: lease_expires_at(now(), Duration::seconds(30)),
        batch_size: 16,
        max_attempts: MAX_ATTEMPTS,
    }
}

#[tokio::test]
async fn each_cleared_lease_stage_state_is_claimable_only_by_its_stage() {
    let (_dir, pool) = make_test_pool().await;
    // 四个非终态行，attempt < max，lease 已清（崩溃在 advance 之后、下阶段 claim 之前）。
    let pending = seed_record(&pool, "p", "pending", 1, None).await;
    let frozen = seed_record(&pool, "f", "snapshot_frozen", 1, None).await;
    let rendered = seed_record(&pool, "r", "rendered", 1, None).await;
    let stored = seed_record(&pool, "s", "stored_local", 1, None).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let owner = build_owner_id();

    // 每个阶段 claim 只认自己的输入态——崩溃留存行被对应阶段精确续跑，互不串台。
    let ids = |rows: Vec<rss_ai_news_storage::ClaimedPublishRecord>| {
        rows.iter().map(|r| r.id).collect::<Vec<_>>()
    };
    let freeze = repo
        .claim_pending_for_freeze(&claim_req(&owner))
        .await
        .unwrap();
    assert_eq!(ids(freeze), vec![pending]);
    let render = repo
        .claim_frozen_for_render(&claim_req(&owner))
        .await
        .unwrap();
    assert_eq!(ids(render), vec![frozen]);
    let store = repo
        .claim_rendered_for_local_store(&claim_req(&owner))
        .await
        .unwrap();
    assert_eq!(ids(store), vec![rendered]);
    let remote = repo
        .claim_local_for_remote_publish(&claim_req(&owner))
        .await
        .unwrap();
    assert_eq!(ids(remote), vec![stored]);

    // claim 自增 attempt_count——崩溃恢复消耗共享预算，不会无限白嫖重试。
    assert_eq!(attempt_count(&pool, pending).await, 2);
    assert_eq!(attempt_count(&pool, stored).await, 2);
}

#[tokio::test]
async fn exhausted_stage_states_with_expired_lease_terminalize_after_reclaim() {
    let (_dir, pool) = make_test_pool().await;
    // 四个阶段态：预算耗尽 + 过期 lease（崩溃在持租阶段，预算已用完）。
    let expired = now() - Duration::seconds(1);
    let max = i64::from(MAX_ATTEMPTS);
    let pending = seed_record(&pool, "p", "pending", max, Some(expired)).await;
    let frozen = seed_record(&pool, "f", "snapshot_frozen", max, Some(expired)).await;
    let rendered = seed_record(&pool, "r", "rendered", max, Some(expired)).await;
    let stored = seed_record(&pool, "s", "stored_local", max, Some(expired)).await;
    let repo = PublishRecordRepo::new(pool.clone());

    // reclaim 清过期 lease（仅清 lease，不改 state）。
    let reclaimed = repo.reclaim_expired_leases(now()).await.unwrap();
    assert_eq!(reclaimed, 4);

    // sweep：预算耗尽 + lease 已清 → 四个阶段态全部收口 failed，无一卡死。
    let swept = repo
        .terminalize_exhausted(MAX_ATTEMPTS, now())
        .await
        .unwrap();
    assert_eq!(swept, 4);
    for id in [pending, frozen, rendered, stored] {
        assert_eq!(record_state(&pool, id).await, "failed");
    }
}

/// B13: SQLite stores leases as RFC3339 TEXT with a variable-length fraction,
/// so `'…20.5Z' < '…20Z'` holds lexicographically although 20.5 s is later.
/// Every lease predicate (claim, claim-by-ids, reclaim, terminalize sweep)
/// must compare instants: a lease ending half a second after `now` is live.
#[tokio::test]
async fn sqlite_lease_predicates_compare_instants_not_rfc3339_text() {
    let (_dir, pool) = make_test_pool().await;
    let live = seed_record(&pool, "subsec-live", "stored_local", 1, Some(now())).await;
    let exhausted = seed_record(
        &pool,
        "subsec-exhausted",
        "stored_local",
        i64::from(MAX_ATTEMPTS),
        Some(now()),
    )
    .await;
    // `now()` is a whole second; the leases end 0.5 s later, written as text
    // the way a fractional instant is stored.
    let half_second_later = "2023-11-14T22:13:20.5Z";
    assert_eq!(
        now() + Duration::milliseconds(500),
        OffsetDateTime::parse(
            half_second_later,
            &time::format_description::well_known::Rfc3339
        )
        .unwrap()
    );
    sqlx::query("UPDATE publish_records SET lease_expires_at = ? WHERE id IN (?, ?)")
        .bind(half_second_later)
        .bind(live)
        .bind(exhausted)
        .execute(&pool)
        .await
        .unwrap();
    let repo = PublishRecordRepo::new(pool.clone());

    assert_eq!(repo.reclaim_expired_leases(now()).await.unwrap(), 0);
    assert!(
        repo.claim_local_for_remote_publish(&claim_req("thief"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        repo.claim_publish_by_ids(
            &claim_req("thief"),
            rss_ai_news_storage::PublishState::StoredLocal,
            &[live],
        )
        .await
        .unwrap()
        .is_empty()
    );
    assert_eq!(
        repo.terminalize_exhausted(MAX_ATTEMPTS, now())
            .await
            .unwrap(),
        0
    );
    assert_eq!(record_state(&pool, exhausted).await, "stored_local");
    assert_eq!(attempt_count(&pool, live).await, 1);

    // Once the instant has passed, the same rows are expired.
    let later = now() + Duration::seconds(1);
    assert_eq!(
        repo.terminalize_exhausted(MAX_ATTEMPTS, later)
            .await
            .unwrap(),
        1
    );
    assert_eq!(record_state(&pool, exhausted).await, "failed");
    assert_eq!(repo.reclaim_expired_leases(later).await.unwrap(), 1);
}

/// A claim stores its lease deadline rounded up to a whole millisecond (UTC),
/// so `julianday()` (millisecond resolution) never treats it as expired
/// before its instant.
#[tokio::test]
async fn sqlite_claim_lease_is_not_expired_before_its_instant() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_record(&pool, "subms", "stored_local", 0, None).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let claim_at = now() + Duration::nanoseconds(123_456_789);
    let lease_until = claim_at + Duration::seconds(30);
    let claimed = repo
        .claim_publish_by_ids(
            &ClaimRequest {
                owner: "holder".to_string(),
                now: claim_at,
                lease_expires_at: lease_until,
                batch_size: 1,
                max_attempts: MAX_ATTEMPTS,
            },
            rss_ai_news_storage::PublishState::StoredLocal,
            &[id],
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);

    assert_eq!(repo.reclaim_expired_leases(lease_until).await.unwrap(), 0);
    assert_eq!(
        repo.reclaim_expired_leases(lease_until + Duration::milliseconds(2))
            .await
            .unwrap(),
        1
    );
}

fn claim_at(at: OffsetDateTime, owner: &str) -> ClaimRequest {
    ClaimRequest {
        owner: owner.to_string(),
        now: at,
        lease_expires_at: lease_expires_at(at, Duration::seconds(30)),
        batch_size: 1,
        max_attempts: MAX_ATTEMPTS,
    }
}

/// R1-P-S12: a rate-limited release persists `next_attempt_at`; neither the
/// state-scan nor the by-id claim takes the record before that instant
/// (sub-second precise), both take it from then on, and the next advance
/// clears the wait. A plain retryable release clears it too.
#[tokio::test]
async fn sqlite_rate_limit_wait_is_honoured_by_every_claim_and_cleared_on_advance() {
    use rss_ai_news_storage::{PublishAdvanceExtras, PublishState, PublishTimestampField};
    let (_dir, pool) = make_test_pool().await;
    let id = seed_record(&pool, "wait", "stored_local", 0, None).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let first = now() + Duration::nanoseconds(100_000_000);
    assert_eq!(
        repo.claim_local_for_remote_publish(&claim_at(first, "w1"))
            .await
            .unwrap()
            .len(),
        1
    );
    let not_before = first + Duration::seconds(60) + Duration::nanoseconds(500_000_000);
    let outcome = repo
        .release_retryable_failure_until(
            id,
            "w1",
            "rate limited",
            "github_rate_limit",
            MAX_ATTEMPTS,
            Some(not_before),
            first,
        )
        .await
        .unwrap();
    assert!(outcome.released && !outcome.exhausted);

    let early = not_before - Duration::milliseconds(1);
    assert!(
        repo.claim_local_for_remote_publish(&claim_at(early, "w2"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        repo.claim_publish_by_ids(&claim_at(early, "w2"), PublishState::StoredLocal, &[id])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        attempt_count(&pool, id).await,
        1,
        "a skipped claim costs nothing"
    );

    let claimed = repo
        .claim_publish_by_ids(
            &claim_at(not_before, "w3"),
            PublishState::StoredLocal,
            &[id],
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "claimable from the instant on");
    assert!(
        repo.release_advance(
            id,
            "w3",
            PublishState::StoredLocal,
            PublishState::PublishedRemote,
            PublishTimestampField::RemotePublishedAt,
            not_before,
            PublishAdvanceExtras::default(),
        )
        .await
        .unwrap()
    );
    let wait: Option<String> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wait, None, "advance clears the wait");

    // A retryable release without a wait clears an earlier one.
    let other = seed_record(&pool, "wait-clear", "rendered", 0, None).await;
    sqlx::query("UPDATE publish_records SET next_attempt_at = ? WHERE id = ?")
        .bind(first - Duration::seconds(1))
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    repo.claim_publish_by_ids(&claim_at(first, "w4"), PublishState::Rendered, &[other])
        .await
        .unwrap();
    repo.release_retryable_failure(other, "w4", "io", "local_io_error", MAX_ATTEMPTS, first)
        .await
        .unwrap();
    let wait: Option<String> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(other)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wait, None);
}

/// R3F-S15: the by-id freeze claim filters the category in SQL — a record of
/// another category is neither claimed nor touched; its own category claims.
#[tokio::test]
async fn sqlite_by_id_freeze_claim_requires_the_category() {
    let (_dir, pool) = make_test_pool().await;
    let id = seed_record(&pool, "by-id-category", "pending", 0, None).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let before = state_counters_lease(&pool, id).await;

    let other = repo
        .claim_pending_for_freeze_by_id_in_category(&claim_at(now(), "c1"), id, "ml")
        .await
        .unwrap();
    assert!(other.is_empty());
    assert_eq!(state_counters_lease(&pool, id).await, before);

    let own = repo
        .claim_pending_for_freeze_by_id_in_category(&claim_at(now(), "c2"), id, "ai")
        .await
        .unwrap();
    assert_eq!(own.len(), 1);
    assert_eq!(own[0].category_key, "ai");
}

async fn state_counters_lease(pool: &SqlitePool, id: i64) -> (String, i64, i64, Option<String>) {
    sqlx::query_as(
        "SELECT state, attempt_count, stage_attempt_count, lease_owner FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

// === R6: the candidate set of unverified writes ===

const MARK: &str = "remote_write_unverified";

/// `(state, last_error_kind, last_error, unverified_write_path,
/// unverified_write_blob_shas)` of `id`.
type CandidateRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn candidate_row(pool: &SqlitePool, id: i64) -> CandidateRow {
    sqlx::query_as(
        "SELECT state, last_error_kind, last_error, unverified_write_path, \
         unverified_write_blob_shas FROM publish_records WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// R7 N2: `unverified_write_authorized_at` of `id`, as an instant.
async fn authorized_at(pool: &SqlitePool, id: i64) -> Option<OffsetDateTime> {
    sqlx::query_scalar("SELECT unverified_write_authorized_at FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// `(last_error_kind, unverified_write_path, unverified_write_blob_shas)`.
async fn kind_path_candidates(
    pool: &SqlitePool,
    id: i64,
) -> (Option<String>, Option<String>, Option<String>) {
    let (_, kind, _, path, candidates) = candidate_row(pool, id).await;
    (kind, path, candidates)
}

fn some(value: &str) -> Option<String> {
    Some(value.to_string())
}

/// The receipt the scripted GitHub destination `o/r:main` gives `path`.
fn receipt(path: &str) -> String {
    format!("github://o/r/main/{path}")
}

/// A git-blob-shaped id for test tag `tag` (R7: an authorisation takes 40
/// lowercase hex digits only): the tag's ASCII codes in hex, zero-padded.
fn bid(tag: &str) -> &'static str {
    let mut hex: String = tag.bytes().map(|byte| format!("{byte:02x}")).collect();
    while hex.len() < 40 {
        hex.push('0');
    }
    Box::leak(hex.into_boxed_str())
}

/// The stored candidate set of `tags`, in order.
fn bids(tags: &[&str]) -> String {
    tags.iter()
        .map(|tag| bid(tag))
        .collect::<Vec<_>>()
        .join(",")
}

/// A member sending the blob of test tag `tag` ([`bid`]).
fn member<'a>(
    id: i64,
    category_key: &'a str,
    receipt_target: &'a str,
    path: &'a str,
    tag: &str,
) -> rss_ai_news_storage::WriteAuthorization<'a> {
    raw_member(id, category_key, receipt_target, path, bid(tag))
}

/// A member sending `blob_sha` as given.
fn raw_member<'a>(
    id: i64,
    category_key: &'a str,
    receipt_target: &'a str,
    path: &'a str,
    blob_sha: &'a str,
) -> rss_ai_news_storage::WriteAuthorization<'a> {
    rss_ai_news_storage::WriteAuthorization {
        id,
        category_key,
        target_identity: "o/r:main",
        receipt_target,
        path,
        blob_sha,
    }
}

/// Claims `id` in `stored_local` for `owner` (a generous budget: the budget
/// is not what these tests are about).
async fn claim_stored(repo: &PublishRecordRepo, id: i64, owner: &str) {
    let claim = ClaimRequest {
        max_attempts: 50,
        ..claim_at(now(), owner)
    };
    let claimed = repo
        .claim_publish_by_ids(
            &claim,
            rss_ai_news_storage::PublishState::StoredLocal,
            &[id],
        )
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1, "{owner}");
}

/// A `stored_local` record of `category` initialised for `o/r:main`,
/// released.
async fn destination_record(pool: &SqlitePool, key: &str, category: &str) -> i64 {
    let id = seed_record(pool, key, "stored_local", 0, None).await;
    sqlx::query(
        "UPDATE publish_records SET category_key = ?, remote_target = 'o/r:main' WHERE id = ?",
    )
    .bind(category)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// R6: the authorisation checks ownership of every member in one statement
/// (owner and `stored_local`, all or nothing), then records the mark, the
/// pending note and the path and appends the blob to the candidate set —
/// deduplicated, at most `MAX_UNVERIFIED_CANDIDATES` — keeping the lease
/// and both counters. Malformed requests write nothing.
#[tokio::test]
async fn sqlite_authorize_checks_ownership_then_appends_deduplicated_capped_candidates() {
    use rss_ai_news_storage::{
        AuthorizeOutcome, MAX_UNVERIFIED_CANDIDATES, PENDING_WRITE_NOTE, PublishState,
    };
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let id = destination_record(&pool, "authorize", "ai").await;
    let rendered = destination_record(&pool, "authorize-rendered", "ai").await;
    sqlx::query("UPDATE publish_records SET state = 'rendered' WHERE id = ?")
        .bind(rendered)
        .execute(&pool)
        .await
        .unwrap();
    claim_stored(&repo, id, "w1").await;
    repo.claim_publish_by_ids(&claim_at(now(), "w1"), PublishState::Rendered, &[rendered])
        .await
        .unwrap();
    const PATH: &str = "reports/ai.md";
    const RECEIPT: &str = "github://o/r/main/reports/ai.md";
    let (path, receipt) = (PATH, RECEIPT);
    let authorize = |members: Vec<rss_ai_news_storage::WriteAuthorization<'static>>,
                     owner: &'static str| {
        let repo = repo.clone();
        async move { repo.authorize_remote_write(owner, &members, now()).await }
    };
    let one = |blob: &'static str| vec![member(id, "ai", RECEIPT, PATH, blob)];
    let untouched = candidate_row(&pool, id).await;

    assert_eq!(
        authorize(one("a1"), "other").await.unwrap(),
        AuthorizeOutcome::LeaseLost,
        "another owner"
    );
    assert_eq!(
        authorize(
            vec![
                member(id, "ai", receipt, path, "a1"),
                member(rendered, "ai", receipt, "reports/r.md", "a1"),
            ],
            "w1"
        )
        .await
        .unwrap(),
        AuthorizeOutcome::LeaseLost,
        "one member owned but not stored_local: nothing for anyone"
    );
    // Ownership comes first: a member that is not `stored_local` is a lost
    // lease even where another category holds its destination.
    const HELD_RECEIPT: &str = "github://o/r/main/reports/r.md";
    let holder = destination_record(&pool, "authorize-holder", "theirs").await;
    sqlx::query(
        "UPDATE publish_records SET state = 'published_remote', remote_target = ? WHERE id = ?",
    )
    .bind(HELD_RECEIPT)
    .bind(holder)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        authorize(
            vec![member(rendered, "ai", HELD_RECEIPT, "reports/r.md", "a1")],
            "w1"
        )
        .await
        .unwrap(),
        AuthorizeOutcome::LeaseLost,
        "the ownership statement checks the state"
    );
    assert_eq!(candidate_row(&pool, id).await, untouched);

    assert_eq!(
        authorize(one("a1"), "w1").await.unwrap(),
        AuthorizeOutcome::Authorized
    );
    assert_eq!(
        candidate_row(&pool, id).await,
        (
            "stored_local".to_string(),
            some(MARK),
            some(PENDING_WRITE_NOTE),
            some(path),
            some(bid("a1"))
        )
    );
    assert_eq!(
        state_counters_lease(&pool, id).await,
        ("stored_local".to_string(), 1, 1, some("w1")),
        "lease and counters kept"
    );
    assert_eq!(
        authorized_at(&pool, id).await,
        Some(now()),
        "R7 N2: the authorisation time"
    );
    authorize(one("a2"), "w1").await.unwrap();
    assert_eq!(
        kind_path_candidates(&pool, id).await.2,
        some(&bids(&["a1", "a2"]))
    );
    authorize(one("a1"), "w1").await.unwrap();
    assert_eq!(
        kind_path_candidates(&pool, id).await.2,
        some(&bids(&["a1", "a2"])),
        "an authorised blob is not added twice"
    );

    let fill = ["a3", "a4", "a5", "a6", "a7", "a8"];
    for blob in fill {
        assert_eq!(
            authorize(one(blob), "w1").await.unwrap(),
            AuthorizeOutcome::Authorized
        );
    }
    let full = some(&bids(&["a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8"]));
    assert_eq!(MAX_UNVERIFIED_CANDIDATES, 8);
    assert_eq!(kind_path_candidates(&pool, id).await.2, full);
    assert_eq!(
        authorize(one("a9"), "w1").await.unwrap(),
        AuthorizeOutcome::CandidatesFull { record_id: id }
    );
    assert_eq!(
        kind_path_candidates(&pool, id).await.2,
        full,
        "nothing added"
    );
    assert_eq!(
        authorize(one("a8"), "w1").await.unwrap(),
        AuthorizeOutcome::Authorized,
        "a full set still authorises a blob it holds"
    );

    // Requests the repository refuses: nothing written.
    let before = candidate_row(&pool, id).await;
    for (members, why) in [
        (
            vec![member(id, "ai", receipt, "reports/elsewhere.md", "b1")],
            "another path while candidates are held",
        ),
        (
            vec![
                member(id, "ai", receipt, path, "a1"),
                member(id, "ai", receipt, path, "a2"),
            ],
            "a repeated id",
        ),
        (
            vec![raw_member(id, "ai", receipt, path, "")],
            "an empty blob id",
        ),
        (
            vec![raw_member(
                id,
                "ai",
                receipt,
                path,
                "61310000000000000000000000000000000000,1",
            )],
            "a blob id with a comma",
        ),
        (
            vec![raw_member(id, "ai", receipt, path, "a1")],
            "a short blob id (R7: 40 hex digits only)",
        ),
        (
            vec![raw_member(
                id,
                "ai",
                receipt,
                path,
                "6131000000000000000000000000000000000000a",
            )],
            "41 digits",
        ),
        (
            vec![raw_member(
                id,
                "ai",
                receipt,
                path,
                "6131000000000000000000000000000000000ABC",
            )],
            "upper-case hex",
        ),
        (
            vec![raw_member(
                id,
                "ai",
                receipt,
                path,
                "613100000000000000000000000000000000000g",
            )],
            "a non-hex digit",
        ),
    ] {
        assert!(authorize(members, "w1").await.is_err(), "{why}");
    }
    let too_many = (0..501)
        .map(|n| member(n, "ai", receipt, path, "a1"))
        .collect::<Vec<_>>();
    assert!(authorize(too_many, "w1").await.is_err(), "more than 500");
    assert_eq!(candidate_row(&pool, id).await, before);
    assert_eq!(
        authorize(Vec::new(), "w1").await.unwrap(),
        AuthorizeOutcome::Authorized,
        "no members: nothing to check"
    );
}

/// `(state, category, remote_target, last_error_kind, path)` of `id`,
/// released.
async fn set_destination(
    pool: &SqlitePool,
    id: i64,
    state: &str,
    category: &str,
    remote_target: &str,
    kind: Option<&str>,
    path: Option<&str>,
) {
    sqlx::query(
        "UPDATE publish_records SET state = ?, category_key = ?, remote_target = ?, \
         last_error_kind = ?, unverified_write_path = ?, \
         unverified_write_blob_shas = CASE WHEN ? IS NULL THEN NULL ELSE 'theirs' END, \
         lease_owner = NULL, lease_expires_at = NULL WHERE id = ?",
    )
    .bind(state)
    .bind(category)
    .bind(remote_target)
    .bind(kind)
    .bind(path)
    .bind(path)
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// R5-5 / R5-8 / R6: the holder of a remote destination is another
/// category's record published there, or another category's record whose
/// write there is unsettled for the same target — `stored_local` or
/// failed-unknown, with that recorded path (a marked row without a path
/// holds nothing since migration 0011). Owner, repository, branch and path
/// compare with ASCII letters folded, non-ASCII text exactly. A held member
/// records nothing; the read-only finder gives the same answers; a later
/// member of one authorisation sees an earlier member's record.
#[tokio::test]
async fn sqlite_authorize_is_held_by_another_categorys_destination() {
    use rss_ai_news_storage::AuthorizeOutcome;
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let me = destination_record(&pool, "me", "mine").await;
    let other = destination_record(&pool, "other", "theirs").await;
    let path = "报告/AI/É.md";
    let receipt = receipt(path);
    let mut round = 0;
    let cases: [HolderCase; 10] = [
        (
            "published_remote",
            "mine",
            "github://o/r/main/报告/AI/É.md",
            None,
            None,
            false,
            "same category",
        ),
        (
            "stored_local",
            "theirs",
            "o/x:main",
            Some(MARK),
            Some(path),
            false,
            "another target's write",
        ),
        (
            "stored_local",
            "theirs",
            "O/R:main",
            Some(MARK),
            None,
            false,
            "a marked row without a path holds nothing",
        ),
        (
            "failed",
            "theirs",
            "O/R:main",
            Some(MARK),
            None,
            false,
            "failed-unknown without a path holds nothing",
        ),
        (
            "failed",
            "theirs",
            "O/R:main",
            Some("remote_write_absent"),
            Some(path),
            false,
            "a settled row holds nothing",
        ),
        (
            "stored_local",
            "theirs",
            "O/R:main",
            Some(MARK),
            Some("报告/ai/É.md"),
            true,
            "unsettled write, other case",
        ),
        (
            "failed",
            "theirs",
            "o/r:MAIN",
            Some(MARK),
            Some("报告/ai/É.md"),
            true,
            "failed-unknown write, other case",
        ),
        (
            "published_remote",
            "theirs",
            "github://O/R/main/报告/ai/É.md",
            None,
            None,
            true,
            "published there, other case",
        ),
        (
            "published_remote",
            "theirs",
            "github://o/r/main/报告/AI/é.md",
            None,
            None,
            false,
            "non-ASCII letters are not folded",
        ),
        (
            "stored_local",
            "theirs",
            "o/r:main",
            Some("github_api_error"),
            Some(path),
            false,
            "an unmarked row holds nothing",
        ),
    ];
    for (state, category, remote_target, kind, other_path, held, why) in cases {
        set_destination(
            &pool,
            other,
            state,
            category,
            remote_target,
            kind,
            other_path,
        )
        .await;
        round += 1;
        let owner = format!("w{round}");
        claim_stored(&repo, me, &owner).await;
        let before = kind_path_candidates(&pool, me).await;
        let request = member(me, "mine", &receipt, path, "abc");
        let expected = if held {
            AuthorizeOutcome::HeldBy {
                record_id: me,
                holder_id: other,
            }
        } else {
            AuthorizeOutcome::Authorized
        };
        assert_eq!(
            repo.find_remote_destination_holder(&request).await.unwrap(),
            held.then_some(other),
            "finder: {why}"
        );
        assert_eq!(
            repo.authorize_remote_write(&owner, &[request], now())
                .await
                .unwrap(),
            expected,
            "{why}"
        );
        if held {
            assert_eq!(kind_path_candidates(&pool, me).await, before, "held: {why}");
        } else {
            assert_eq!(
                kind_path_candidates(&pool, me).await,
                (some(MARK), some(path), some(bid("abc"))),
                "{why}"
            );
        }
        repo.reclaim_expired_leases(now() + Duration::hours(1))
            .await
            .unwrap();
    }

    // Two categories aimed at one free path in one authorisation: the second
    // is held by the first, and the whole authorisation rolls back.
    let first = destination_record(&pool, "batch-a", "acat").await;
    let second = destination_record(&pool, "batch-b", "bcat").await;
    for id in [first, second] {
        claim_stored(&repo, id, "wb").await;
    }
    let free = receipt_free();
    assert_eq!(
        repo.authorize_remote_write(
            "wb",
            &[
                member(first, "acat", &free.0, &free.1, "abc"),
                member(second, "bcat", &free.0, &free.1, "abc"),
            ],
            now()
        )
        .await
        .unwrap(),
        AuthorizeOutcome::HeldBy {
            record_id: second,
            holder_id: first
        }
    );
    for id in [first, second] {
        assert_eq!(
            kind_path_candidates(&pool, id).await,
            (None, None, None),
            "rolled back"
        );
    }
}

/// The other record's `(state, category, remote_target, last_error_kind,
/// path)`, whether it holds the destination, and why.
type HolderCase = (
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
    Option<&'static str>,
    bool,
    &'static str,
);

/// `(receipt, path)` of a destination no test record uses.
fn receipt_free() -> (String, String) {
    let path = "free/p.md".to_string();
    (receipt(&path), path)
}

/// R5-7 / R6: two records of different categories race for one free path.
/// Both are parked behind a write lock a third connection holds; once it is
/// released, exactly one is authorised and the other is held by it, its
/// kind and candidate set unchanged.
#[tokio::test]
async fn sqlite_concurrent_authorizations_clear_one_writer_per_destination() {
    use rss_ai_news_storage::AuthorizeOutcome;
    let (_dir, pool) = common::make_test_pool_with_connections(4).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let first = destination_record(&pool, "race-a", "acat").await;
    let second = destination_record(&pool, "race-b", "bcat").await;
    sqlx::query("UPDATE publish_records SET last_error_kind = 'github_api_error'")
        .execute(&pool)
        .await
        .unwrap();
    for (id, owner) in [(first, "wa"), (second, "wb")] {
        claim_stored(&repo, id, owner).await;
    }
    let mut locker = pool.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *locker)
        .await
        .unwrap();
    let contend = |id: i64, owner: &'static str, category: &'static str| {
        let repo = repo.clone();
        tokio::spawn(async move {
            let receipt = receipt("p.md");
            repo.authorize_remote_write(
                owner,
                &[member(id, category, &receipt, "p.md", "abc")],
                now(),
            )
            .await
            .unwrap()
        })
    };
    let a = contend(first, "wa", "acat");
    let b = contend(second, "wb", "bcat");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!a.is_finished() && !b.is_finished(), "both parked");
    sqlx::query("COMMIT").execute(&mut *locker).await.unwrap();
    drop(locker);
    let outcomes = [(first, a.await.unwrap()), (second, b.await.unwrap())];
    let winners = outcomes
        .iter()
        .filter(|(_, outcome)| *outcome == AuthorizeOutcome::Authorized)
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    assert_eq!(winners.len(), 1, "{outcomes:?}");
    let winner = winners[0];
    let loser = if winner == first { second } else { first };
    assert!(
        outcomes.contains(&(
            loser,
            AuthorizeOutcome::HeldBy {
                record_id: loser,
                holder_id: winner
            }
        )),
        "{outcomes:?}"
    );
    assert_eq!(
        kind_path_candidates(&pool, winner).await,
        (some(MARK), some("p.md"), some(bid("abc")))
    );
    assert_eq!(
        kind_path_candidates(&pool, loser).await,
        (some("github_api_error"), None, None),
        "the loser's kind and candidates are unchanged"
    );
}

/// R6: every release applies its candidate-set update — `Keep`,
/// `Remove(blob)`, `Clear` — and the final-kind rule: while the set is not
/// empty afterwards the mark is persisted instead of the caller's kind
/// (deferred, charged, permanent, ownership conflict and the exhaustion
/// sweep alike; a permanent failure becomes failed-unknown), and once it is
/// empty the path is cleared and the caller's kind persisted. The plain
/// charged release clears the set; both claims project path and candidates;
/// a stage advance clears them.
#[tokio::test]
async fn sqlite_releases_apply_the_candidate_update_and_the_final_kind_rule() {
    use rss_ai_news_storage::{
        PublishAdvanceExtras, PublishState, PublishTimestampField, TerminalAdvanceStatus,
        UnverifiedWriteUpdate,
    };
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let id = destination_record(&pool, "releases", "ai").await;
    let path = "reports/ai.md";
    let receipt = receipt(path);
    let mut round = 0;
    let mut next_owner = || {
        round += 1;
        format!("r{round}")
    };
    // Claims the record and authorises `blobs` (a fresh candidate set
    // grows from whatever is left).
    async fn arm(repo: &PublishRecordRepo, id: i64, owner: &str, receipt: &str, blobs: &[&str]) {
        claim_stored(repo, id, owner).await;
        for blob in blobs {
            repo.authorize_remote_write(
                owner,
                &[member(id, "ai", receipt, "reports/ai.md", blob)],
                now(),
            )
            .await
            .unwrap();
        }
    }
    let defer = |owner: String, update: UnverifiedWriteUpdate<'static>| {
        let repo = repo.clone();
        async move {
            assert!(
                repo.release_deferred_retry(
                    id,
                    &owner,
                    PublishState::StoredLocal,
                    "deferred",
                    "github_rate_limit",
                    None,
                    update,
                    now(),
                )
                .await
                .unwrap()
            );
        }
    };

    // Deferred.
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["b1", "b2"]).await;
    let scanned = repo
        .claim_local_for_remote_publish(&ClaimRequest {
            max_attempts: 50,
            ..claim_at(now(), "scan")
        })
        .await
        .unwrap();
    assert!(scanned.is_empty(), "leased");
    defer(owner, UnverifiedWriteUpdate::Keep).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some(MARK), some(path), some(&bids(&["b1", "b2"]))),
        "Keep: the mark stays although the caller's kind differs"
    );
    assert_eq!(
        authorized_at(&pool, id).await,
        Some(now()),
        "kept with the set"
    );
    let scanned = repo
        .claim_local_for_remote_publish(&ClaimRequest {
            max_attempts: 50,
            ..claim_at(now(), "scan")
        })
        .await
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(
        scanned[0].unverified_candidates(),
        vec![bid("b1"), bid("b2")]
    );
    assert_eq!(scanned[0].unverified_write_path.as_deref(), Some(path));
    defer("scan".to_string(), UnverifiedWriteUpdate::Remove(bid("b1"))).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some(MARK), some(path), some(bid("b2"))),
        "Remove: one id"
    );
    assert_eq!(
        authorized_at(&pool, id).await,
        Some(now()),
        "the set remains"
    );
    let owner = next_owner();
    claim_stored(&repo, id, &owner).await;
    defer(owner, UnverifiedWriteUpdate::Remove(bid("b2"))).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some("github_rate_limit"), None, None),
        "Remove of the last id: the caller's kind, no path"
    );
    assert_eq!(authorized_at(&pool, id).await, None, "reset with the set");
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["c1", "c2"]).await;
    defer(owner, UnverifiedWriteUpdate::Clear).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some("github_rate_limit"), None, None),
        "Clear"
    );
    assert_eq!(authorized_at(&pool, id).await, None, "Clear resets it");

    // Charged, keeping the mark.
    let charged = |owner: String, update: UnverifiedWriteUpdate<'static>| {
        let repo = repo.clone();
        async move {
            let outcome = repo
                .release_retryable_failure_keeping_mark(
                    id,
                    &owner,
                    "charged",
                    "github_api_error",
                    50,
                    None,
                    update,
                    now(),
                )
                .await
                .unwrap();
            assert!(outcome.released && !outcome.exhausted);
        }
    };
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["d1", "d2"]).await;
    charged(owner, UnverifiedWriteUpdate::Keep).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some(MARK), some(path), some(&bids(&["d1", "d2"])))
    );
    let owner = next_owner();
    claim_stored(&repo, id, &owner).await;
    charged(owner, UnverifiedWriteUpdate::Remove(bid("d2"))).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some(MARK), some(path), some(bid("d1")))
    );
    let owner = next_owner();
    claim_stored(&repo, id, &owner).await;
    charged(owner, UnverifiedWriteUpdate::Clear).await;
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some("github_api_error"), None, None)
    );

    // The plain charged release clears.
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["e1"]).await;
    repo.release_retryable_failure(id, &owner, "plain", "github_api_error", 50, now())
        .await
        .unwrap();
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some("github_api_error"), None, None)
    );

    // Ownership conflict keeps the set and with it the mark.
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["f1"]).await;
    assert!(
        repo.release_ownership_conflict(
            id,
            &owner,
            PublishState::StoredLocal,
            "conflict",
            "snapshot_ownership_conflict",
            now()
        )
        .await
        .unwrap()
    );
    assert_eq!(
        kind_path_candidates(&pool, id).await,
        (some(MARK), some(path), some(bid("f1")))
    );

    // A stage advance clears.
    let owner = next_owner();
    arm(&repo, id, &owner, &receipt, &["f2"]).await;
    assert!(authorized_at(&pool, id).await.is_some());
    let advanced = repo
        .release_terminal_advance_with_articles(
            id,
            &owner,
            PublishState::StoredLocal,
            PublishState::PublishedRemote,
            PublishTimestampField::RemotePublishedAt,
            Vec::new(),
            PublishAdvanceExtras::default(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(advanced.status, TerminalAdvanceStatus::Advanced);
    assert_eq!(kind_path_candidates(&pool, id).await, (None, None, None));
    assert_eq!(authorized_at(&pool, id).await, None, "an advance resets it");

    // Permanent: Keep with candidates → failed-unknown; Remove of the last
    // or Clear → failed with the caller's kind.
    for (key, blobs, update, expected) in [
        (
            "permanent-keep",
            &["g1"][..],
            UnverifiedWriteUpdate::Keep,
            (some(MARK), some(path), some(bid("g1"))),
        ),
        (
            "permanent-remove",
            &["g1"][..],
            UnverifiedWriteUpdate::Remove(bid("g1")),
            (some("github_auth_failed"), None, None),
        ),
        (
            "permanent-clear",
            &["g1", "g2"][..],
            UnverifiedWriteUpdate::Clear,
            (some("github_auth_failed"), None, None),
        ),
    ] {
        let record = destination_record(&pool, key, "ai").await;
        arm(&repo, record, "p1", &receipt, blobs).await;
        assert!(
            repo.release_permanent_failure(
                record,
                "p1",
                "refused",
                "github_auth_failed",
                update,
                now()
            )
            .await
            .unwrap(),
            "{key}"
        );
        let (state, kind, _, row_path, candidates) = candidate_row(&pool, record).await;
        assert_eq!(state, "failed", "{key}");
        assert_eq!((kind, row_path, candidates), expected, "{key}");
    }

    // The exhaustion sweep keeps the set and with it the mark.
    let swept = destination_record(&pool, "swept", "ai").await;
    arm(&repo, swept, "s1", &receipt, &["h1"]).await;
    sqlx::query(
        "UPDATE publish_records SET last_error_kind = NULL, stage_attempt_count = 9, \
         lease_expires_at = ? WHERE id = ?",
    )
    .bind(now() - Duration::seconds(1))
    .bind(swept)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(repo.terminalize_exhausted(5, now()).await.unwrap(), 1);
    let (state, kind, _, row_path, candidates) = candidate_row(&pool, swept).await;
    assert_eq!(
        (state.as_str(), kind, row_path, candidates),
        ("failed", some(MARK), some(path), some(bid("h1")))
    );
}

/// R3F-B2 / S12: a deferred retry keeps the stage state, clears the lease,
/// refunds the claim on both counters and persists the wait (a sub-millisecond
/// deadline is rounded up, never claimable early); a release for another
/// state or another owner changes nothing; `None` clears an earlier wait.
#[tokio::test]
async fn sqlite_deferred_retry_keeps_state_refunds_the_claim_and_persists_the_wait() {
    use rss_ai_news_storage::PublishState;
    let (_dir, pool) = make_test_pool().await;
    let id = seed_record(&pool, "deferred", "stored_local", 2, None).await;
    let repo = PublishRecordRepo::new(pool.clone());
    let first = now();
    let claimed = repo
        .claim_publish_by_ids(&claim_at(first, "d1"), PublishState::StoredLocal, &[id])
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(
        state_counters_lease(&pool, id).await,
        ("stored_local".to_string(), 3, 3, Some("d1".to_string()))
    );

    // Another state or another owner: nothing happens.
    assert!(
        !repo
            .release_deferred_retry(
                id,
                "d1",
                PublishState::Rendered,
                "x",
                "x",
                None,
                rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                first
            )
            .await
            .unwrap()
    );
    assert!(
        !repo
            .release_deferred_retry(
                id,
                "other",
                PublishState::StoredLocal,
                "x",
                "x",
                None,
                rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
                first
            )
            .await
            .unwrap()
    );

    let not_before = first + Duration::seconds(30) + Duration::nanoseconds(400_000);
    assert!(
        repo.release_deferred_retry(
            id,
            "d1",
            PublishState::StoredLocal,
            "verification incomplete",
            "remote_write_unverified",
            Some(not_before),
            rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
            first,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        state_counters_lease(&pool, id).await,
        ("stored_local".to_string(), 2, 2, None),
        "state kept, lease cleared, claim refunded"
    );
    let early = not_before - Duration::nanoseconds(400_000);
    assert!(
        repo.claim_local_for_remote_publish(&claim_at(early, "d2"))
            .await
            .unwrap()
            .is_empty(),
        "the rounded-up wait is never claimable early"
    );
    let later = early + Duration::milliseconds(1);
    let again = repo
        .claim_publish_by_ids(&claim_at(later, "d3"), PublishState::StoredLocal, &[id])
        .await
        .unwrap();
    assert_eq!(again.len(), 1);
    // R4-1: the claim projection carries the kind of the last release.
    assert_eq!(
        again[0].last_error_kind.as_deref(),
        Some("remote_write_unverified")
    );
    assert!(
        repo.release_deferred_retry(
            id,
            "d3",
            PublishState::StoredLocal,
            "x",
            "y",
            None,
            rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
            later
        )
        .await
        .unwrap()
    );
    let scanned = repo
        .claim_local_for_remote_publish(&claim_at(later, "d4"))
        .await
        .unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scanned[0].last_error_kind.as_deref(), Some("y"));
    assert!(
        repo.release_deferred_retry(
            id,
            "d4",
            PublishState::StoredLocal,
            "x",
            "y",
            None,
            rss_ai_news_storage::UnverifiedWriteUpdate::Keep,
            later
        )
        .await
        .unwrap()
    );
    let wait: Option<String> =
        sqlx::query_scalar("SELECT next_attempt_at FROM publish_records WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(wait, None, "None clears the wait");
}

/// `local_path` of `id`.
async fn local_path_of(pool: &SqlitePool, id: i64) -> Option<String> {
    sqlx::query_scalar("SELECT local_path FROM publish_records WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// B2 / R7 N3: reserving a local path checks the holders — the lowest-id
/// record of another category whose `local_path` (stored or reserved) is
/// that exact spelling, in any state — and, with none, records the path on
/// the asking record, guarded by its owner and `rendered`. A held or lost
/// reservation writes nothing; a reserved path holds it for the others.
#[tokio::test]
async fn sqlite_reserve_local_path_checks_other_categories_then_reserves() {
    use rss_ai_news_storage::{LocalPathHolder, LocalPathReservation, PublishState};
    let (_dir, pool) = make_test_pool().await;
    let repo = PublishRecordRepo::new(pool.clone());
    let path = "/out/01/02.md";
    let mut ids = Vec::new();
    for (key, category, state, local_path) in [
        ("lp-1", "ai", "published_local", Some(path)),
        ("lp-2", "math", "failed", Some(path)),
        ("lp-3", "news", "stored_local", None),
    ] {
        let id = seed_record(&pool, key, state, 0, None).await;
        sqlx::query("UPDATE publish_records SET category_key = ?, local_path = ? WHERE id = ?")
            .bind(category)
            .bind(local_path)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        ids.push(id);
    }
    // A `rendered` record of `category`, claimed by `owner`.
    let rendered = |key: String, category: &'static str, owner: String| {
        let (pool, repo) = (pool.clone(), repo.clone());
        async move {
            let id = seed_record(&pool, &key, "rendered", 0, None).await;
            sqlx::query("UPDATE publish_records SET category_key = ? WHERE id = ?")
                .bind(category)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            let claimed = repo
                .claim_publish_by_ids(&claim_at(now(), &owner), PublishState::Rendered, &[id])
                .await
                .unwrap();
            assert_eq!(claimed.len(), 1);
            id
        }
    };
    let held = |id: i64, category: &str| {
        LocalPathReservation::HeldBy(LocalPathHolder {
            id,
            category_key: category.to_string(),
        })
    };
    let mut reserved = Vec::new();
    for (round, (category, local_path, expected, why)) in [
        ("news", path, held(ids[0], "ai"), "lowest id of the others"),
        ("ai", path, held(ids[1], "math"), "own category skipped"),
        ("math", path, held(ids[0], "ai"), "any state holds"),
        (
            "news",
            "/out/./01/02.md",
            LocalPathReservation::Reserved,
            "compared as stored",
        ),
        (
            "news",
            "/out/01/03.md",
            LocalPathReservation::Reserved,
            "other path",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let owner = format!("lp-w{round}");
        let me = rendered(format!("lp-me-{round}"), category, owner.clone()).await;
        let is_reserved = expected == LocalPathReservation::Reserved;
        assert_eq!(
            repo.reserve_local_path(me, &owner, category, local_path, now())
                .await
                .unwrap(),
            expected,
            "{why}"
        );
        assert_eq!(
            local_path_of(&pool, me).await.as_deref(),
            is_reserved.then_some(local_path),
            "{why}: the path is written only when reserved"
        );
        if is_reserved {
            reserved.push((me, owner));
        }
    }
    let (news_record, news_owner) = reserved.pop().unwrap();

    // The reservation holds the path for another category (R7 N3).
    let ai = rendered("lp-ai".to_string(), "ai", "lp-wai".to_string()).await;
    assert_eq!(
        repo.reserve_local_path(ai, "lp-wai", "ai", "/out/01/03.md", now())
            .await
            .unwrap(),
        held(news_record, "news")
    );
    // The same record may reserve its path again (a retry).
    assert_eq!(
        repo.reserve_local_path(news_record, &news_owner, "news", "/out/01/03.md", now())
            .await
            .unwrap(),
        LocalPathReservation::Reserved
    );
    // Another owner, or a record no longer `rendered`: lost, nothing written.
    let other = rendered("lp-other".to_string(), "ai", "lp-wo".to_string()).await;
    assert_eq!(
        repo.reserve_local_path(other, "someone-else", "ai", "/out/09.md", now())
            .await
            .unwrap(),
        LocalPathReservation::LeaseLost
    );
    sqlx::query("UPDATE publish_records SET state = 'stored_local' WHERE id = ?")
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        repo.reserve_local_path(other, "lp-wo", "ai", "/out/09.md", now())
            .await
            .unwrap(),
        LocalPathReservation::LeaseLost
    );
    assert_eq!(local_path_of(&pool, other).await, None);
}
