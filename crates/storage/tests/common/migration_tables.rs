//! Shared by the SQLite, PostgreSQL public and isolated-schema migration tests.
//! An exact list catches missing and unexpected tables even if the count matches.

pub fn assert_complete(mut names: Vec<String>) {
    // Compare in Rust so database collation cannot affect the order.
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "_sqlx_migrations",
            "ai_backfill_attempts",
            "ai_backfill_definitions",
            "ai_fresh_share_state",
            "article_ai_results",
            "articles",
            "decision_policies",
            "decision_results",
            "feed_entries",
            "feed_sources",
            "publish_items",
            "publish_records",
            "publish_render_artifacts",
            "raw_artifacts",
            "reindex_jobs",
            "rule_versions",
            "run_events",
            "screening_outcomes",
        ]
    );
}
