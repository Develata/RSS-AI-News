use std::{collections::HashSet, sync::Arc};

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_observability::MetricsRecorder;
use rss_ai_news_storage::{ClaimRequest, build_owner_id, lease_expires_at};
use time::Duration;
use tokio::task::JoinSet;

use crate::flows::ingest_metrics;

use super::{
    ExtractDeps, ExtractEntryOutcome, ExtractFlow, ExtractOptions, ExtractSummary,
    fit_extract_batch_to_lease,
};

/// Keep only live jobs and failures in the exclusion set. Even if another
/// worker reclaims a lease or backfill resets a failure, this run won't
/// attempt the same entry twice.
#[derive(Default)]
struct Workers<'a> {
    metrics: Option<&'a dyn MetricsRecorder>,
    active: JoinSet<ExtractEntryOutcome>,
    excluded: HashSet<i64>,
}

impl Workers<'_> {
    async fn wait_until_at_most(&mut self, remaining: usize, summary: &mut ExtractSummary) {
        while self.active.len() > remaining {
            let result = self.active.join_next().await.expect("nonempty worker set");
            if let Some(metrics) = self.metrics {
                let status = result.as_ref().ok().map(|outcome| &outcome.status);
                ingest_metrics::extract_result(metrics, status, 1);
            }
            match result {
                Ok(outcome) => {
                    if outcome.status.is_terminal_success() {
                        self.excluded.remove(&outcome.feed_entry_id);
                    }
                    summary.record(outcome);
                }
                Err(error) => {
                    tracing::error!("extract entry task panicked or was cancelled: {error}");
                    summary.tasks_panicked += 1;
                }
            }
        }
    }
}

pub(super) async fn run(
    ctx: &Arc<ExtractDeps>,
    opts: &ExtractOptions,
    max_attempts: u32,
    metrics: Option<&dyn MetricsRecorder>,
) -> ExtractSummary {
    let owner = build_owner_id();
    let mut summary = ExtractSummary::default();
    let mut workers = Workers {
        metrics,
        ..Workers::default()
    };
    let concurrency = ctx.http.concurrent_fetches.max(1);
    let batch_size = opts.batch_size.max(1);
    // Keep a free slot and enough waves in the next lease for a full new
    // batch behind any work still in flight. Never enlarge or split a batch.
    let lease_capacity = fit_extract_batch_to_lease(
        u32::MAX,
        concurrency,
        ctx.http.timeout_seconds,
        ctx.lease.fetch_duration_seconds,
    )
    .unwrap_or(0);
    let overlap = lease_capacity
        .saturating_sub(batch_size)
        .min(concurrency - 1) as usize;

    loop {
        if opts.max_batches != 0 && summary.batches_executed >= opts.max_batches {
            summary.max_batches_reached = true;
            tracing::info!(
                stage = "extract",
                batch_size,
                max_batches = opts.max_batches,
                batches_executed = summary.batches_executed,
                "extract batch limit reached; stopped before the next claim"
            );
            break;
        }
        let now = (ctx.clock)();
        let request = ClaimRequest {
            owner: owner.clone(),
            now,
            lease_expires_at: lease_expires_at(
                now,
                Duration::seconds(ctx.lease.fetch_duration_seconds as i64),
            ),
            batch_size,
            max_attempts,
        };
        let claimed = match ctx
            .feed_entry_repo
            .claim_pending_fetch_in_scope(
                &request,
                &workers.excluded.iter().copied().collect::<Vec<_>>(),
                opts.category_key.as_deref(),
            )
            .await
        {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("failed to claim extract entries: {error}");
                summary.claim_error = Some(error.error_kind().to_string());
                break;
            }
        };
        if claimed.is_empty() {
            if workers.active.is_empty() {
                break;
            }
            // Other entries can become due while a slow worker completes.
            // Recheck once after draining instead of polling the empty queue.
            workers.wait_until_at_most(0, &mut summary).await;
            continue;
        }
        let full_batch = claimed.len() == batch_size as usize;
        summary.batches_executed += 1;
        summary.claimed += claimed.len() as u32;
        if let Some(metrics) = metrics {
            ingest_metrics::extract_claimed(metrics, claimed.len() as u64);
        }
        workers
            .excluded
            .extend(claimed.iter().map(|entry| entry.id));
        for entry in claimed {
            workers
                .wait_until_at_most(concurrency as usize - 1, &mut summary)
                .await;
            workers.active.spawn(ExtractFlow::process_entry(
                Arc::clone(ctx),
                owner.clone(),
                entry,
                max_attempts,
            ));
        }
        // A short page already observed the tail; finish it before probing.
        workers
            .wait_until_at_most(if full_batch { overlap } else { 0 }, &mut summary)
            .await;
    }
    // A cap or a storage error stops new claims, not previously leased work.
    workers.wait_until_at_most(0, &mut summary).await;
    summary
}
