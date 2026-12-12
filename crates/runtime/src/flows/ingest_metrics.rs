//! Process-local counters for feed discovery and extraction.
use rss_ai_news_observability::MetricsRecorder;

use super::{ExtractEntryStatus, IngestSourceOutcome, IngestSourceStatus};

fn feed_result(
    metrics: &dyn MetricsRecorder,
    category: &str,
    status: &IngestSourceStatus,
    count: u64,
) {
    let status = match status {
        IngestSourceStatus::Succeeded => "succeeded",
        IngestSourceStatus::NotModified => "not_modified",
        IngestSourceStatus::Failed => "failed",
    };
    metrics.counter_inc(
        "rss_feed_fetch_total",
        &[("category", category), ("status", status)],
        count,
    );
}

fn feed_entries(
    metrics: &dyn MetricsRecorder,
    category: &str,
    discovered: u32,
    inserted: u32,
    out_of_window: u32,
    uid_dup: u32,
    link_dup: u32,
) {
    let labels = &[("category", category)];
    metrics.counter_inc("rss_entry_discovered_total", labels, discovered.into());
    metrics.counter_inc("rss_entry_inserted_total", labels, inserted.into());
    metrics.counter_inc(
        "rss_entry_out_of_window_total",
        labels,
        out_of_window.into(),
    );
    for (layer, count) in [("uid", uid_dup), ("link", link_dup)] {
        metrics.counter_inc(
            "rss_entry_dedup_total",
            &[("category", category), ("layer", layer)],
            count.into(),
        );
    }
}

pub(super) fn start_category(metrics: &dyn MetricsRecorder, category: &str) {
    for status in [
        IngestSourceStatus::Succeeded,
        IngestSourceStatus::NotModified,
        IngestSourceStatus::Failed,
    ] {
        feed_result(metrics, category, &status, 0);
    }
    feed_entries(metrics, category, 0, 0, 0, 0, 0);
}

pub(super) fn source_completed(metrics: &dyn MetricsRecorder, outcome: &IngestSourceOutcome) {
    let category = &outcome.category_key;
    feed_result(metrics, category, &outcome.status, 1);
    feed_entries(
        metrics,
        category,
        outcome.entries_discovered,
        outcome.entries_inserted,
        outcome.entries_out_of_window,
        outcome.entries_uid_dup,
        outcome.entries_link_dup,
    );
}

pub(super) fn extract_claimed(metrics: &dyn MetricsRecorder, count: u64) {
    metrics.counter_inc("rss_extract_claimed_total", &[], count);
}

// A failed worker join has no entry outcome. Its lease may later be reclaimed.
pub(super) fn extract_result(
    metrics: &dyn MetricsRecorder,
    status: Option<&ExtractEntryStatus>,
    count: u64,
) {
    use ExtractEntryStatus::*;
    let label = match status {
        Some(Persisted) => "persisted",
        Some(FallbackPersisted) => "fallback_persisted",
        Some(DedupSkipped) => "dedup_skipped",
        Some(RetryableFailed) => "retryable_failed",
        Some(PermanentFailed) => "permanent_failed",
        Some(LeaseLost) => "lease_lost",
        Some(ReleaseFailed) => "release_failed",
        None => "panicked",
    };
    metrics.counter_inc("rss_extract_entries_total", &[("outcome", label)], count);
}

pub(super) fn start_extract(metrics: &dyn MetricsRecorder) {
    use ExtractEntryStatus::*;
    extract_claimed(metrics, 0);
    for status in [
        Persisted,
        FallbackPersisted,
        DedupSkipped,
        RetryableFailed,
        PermanentFailed,
        LeaseLost,
        ReleaseFailed,
    ] {
        extract_result(metrics, Some(&status), 0);
    }
    extract_result(metrics, None, 0);
}
