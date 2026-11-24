//! B1 settle (R6 / R7, ADR 0012 §3): before a category's selection, decide
//! the failed-unknown records of that category — `failed` with the recovery
//! mark, whose report may or may not have reached the destination. They keep
//! their snapshot's articles out of selection until decided:
//! - a record with a recorded write (path and candidates): its candidates
//!   are looked up read-only at the recorded path —
//!   - found → `published_remote` with the receipt, the articles still
//!     `ready_for_publish` promoted;
//!   - absent, after the quiet period (R7 N2) → `remote_write_absent`, the
//!     articles selectable again (by the same run's freeze);
//!   - absent within the quiet period, an error or the deadline → left as
//!     it is, touched so the next run tries the others first; a rate limit
//!     stops the settle for this run and persists its reset (S-b);
//! - a legacy record (no recorded write; R7 L1 / L2): never settled here —
//!   reported `operator_required`, for `publish-audit`.
//!
//! The records covered are those whose snapshot holds an article this run's
//! selection window could pick (R7 N4), whatever their report date.
//! Read-only towards the destination. A settle failure never fails the
//! category's publish: it is logged, reported as an event, and selection
//! goes on.

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{PublishError, PublishTarget, PublishedArtifact, with_request_deadline};
use rss_ai_news_report::render_relative_path;
use rss_ai_news_storage::{PublishAdvanceExtras, SettleCandidate, SettleScope};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::PublishFlow;
use super::freeze::published_since;
use super::remote::rate_limit_retry_not_before;
use crate::events::RunEventEmitter;

/// Most failed-unknown records one category settles per run (A4).
const SETTLE_LIMIT: u32 = 10;
/// Most legacy and other-destination records one settle reports per run.
const REPORT_LIMIT: u32 = 50;
/// R7 N2: margin added to the publish lease before a recorded write may be
/// ruled absent (see [`quiet_period_ends`]).
const QUIET_MARGIN: Duration = Duration::hours(1);
/// The `publish_settle` reason of an absent write still in its quiet period.
pub(super) const QUIET_PERIOD_REASON: &str = "quiet_period";
/// The outcome of a legacy record, which only an operator settles.
pub(super) const OPERATOR_REQUIRED: &str = "operator_required";

/// What one settle attempt found.
enum Lookup {
    Found(PublishedArtifact),
    Absent,
    Unsettled(PublishError),
}

/// R7 N2: when a write authorised at `authorized_at` can no longer be in
/// flight: the publish lease (every request of that attempt was cut off at
/// the remote deadline, within the lease) plus [`QUIET_MARGIN`]. `None` (no
/// recorded time) never ends: such a record is left to an operator.
fn quiet_period_ends(
    authorized_at: Option<OffsetDateTime>,
    lease_seconds: u64,
) -> Option<OffsetDateTime> {
    let lease = Duration::seconds(i64::try_from(lease_seconds).unwrap_or(i64::MAX));
    authorized_at?.checked_add(lease)?.checked_add(QUIET_MARGIN)
}

impl PublishFlow {
    /// B1: settles up to [`SETTLE_LIMIT`] in-scope failed-unknown records of
    /// `category_key` that hold a recorded write and were initialised for
    /// the configured remote target, least recently tried first, within the
    /// remote budget of the publish lease; reports the in-scope legacy
    /// records `operator_required` and those of another target identity
    /// `skipped` (both keep their articles and wait for an operator). No
    /// remote target (a local-only run) → no settle. `window_hours` = this
    /// run's selection window; `path_template` = the category's report path
    /// template (for the current path a legacy report would have).
    pub(super) async fn settle_failed_unknown(
        &self,
        category_key: &str,
        path_template: Option<&str>,
        window_hours: u32,
        emitter: &RunEventEmitter<'_>,
    ) {
        let Some(target) = self.ctx.publish_target_remote.as_ref() else {
            return;
        };
        let Some(identity) = target.target_identity() else {
            return;
        };
        let now = OffsetDateTime::now_utc();
        let scope = SettleScope {
            category_key,
            target_identity: &identity,
            window_since: published_since(now, window_hours),
            window_until: now,
            now,
        };
        let path_template = path_template
            .filter(|template| !template.trim().is_empty())
            .unwrap_or(&self.ctx.template.path_template);
        let repo = &self.ctx.publish_record_repo;

        match repo.list_settle_legacy(&scope, REPORT_LIMIT).await {
            Ok(legacy) => {
                for record in &legacy {
                    // The current path is a hint for the operator; when it does
                    // not render (an unparseable report date), the reason says why.
                    let (current_path, path_note) = match render_relative_path(
                        path_template,
                        &record.category_key,
                        &record.report_date,
                    ) {
                        Ok(path) => (Some(path), String::new()),
                        Err(error) => (None, format!("; current path: {}", error.display_user())),
                    };
                    self.emit_settle(
                        emitter,
                        record,
                        OPERATOR_REQUIRED,
                        format!(
                            "no recorded write to check (recorded before this release); \
                             confirm with `rss-ai-news --category {category_key} publish-audit` \
                             and `publish-audit --found {id}` or `--absent {id}`{path_note}",
                            id = record.id
                        ),
                        None,
                        current_path.as_deref(),
                    )
                    .await;
                }
            }
            Err(error) => tracing::warn!(
                category_key,
                ?error,
                "listing legacy failed-unknown records failed"
            ),
        }
        // Records of another destination: this target cannot settle them;
        // they keep their articles until an operator decides (A4). Reported,
        // not touched.
        match repo.list_settle_skipped(&scope, REPORT_LIMIT).await {
            Ok(skipped) => {
                for record in &skipped {
                    let reason = format!(
                        "initialised for {}, not the configured {identity}",
                        record
                            .remote_target
                            .as_deref()
                            .unwrap_or("no remote destination")
                    );
                    self.emit_settle(emitter, record, "skipped", reason, None, None)
                        .await;
                }
            }
            Err(error) => tracing::warn!(
                category_key,
                ?error,
                "listing failed-unknown records of other destinations failed"
            ),
        }
        let candidates = match repo.list_settle_candidates(&scope, SETTLE_LIMIT).await {
            Ok(candidates) => candidates,
            Err(error) => {
                tracing::warn!(
                    category_key,
                    ?error,
                    "listing failed-unknown records failed; selection goes on"
                );
                emitter
                    .emit(
                        "publish_settle",
                        "warn",
                        None,
                        None,
                        "failed-unknown records could not be listed",
                        Some(json!({
                            "phase": "settle",
                            "category": category_key,
                            "outcome": "unsettled",
                            "reason": error.display_user(),
                        })),
                    )
                    .await;
                return;
            }
        };
        let deadline = super::remote::remote_deadline(self.ctx.lease.publish_duration_seconds);
        let mut stopped: Option<String> = None;
        for record in &candidates {
            if let Some(reason) = &stopped {
                // Not attempted: the next run tries it (it is not touched).
                self.emit_settle(emitter, record, "skipped", reason.clone(), None, None)
                    .await;
                continue;
            }
            if Instant::now() >= deadline {
                stopped = Some("settle deadline reached".to_string());
                self.emit_settle(
                    emitter,
                    record,
                    "skipped",
                    "settle deadline reached".to_string(),
                    None,
                    None,
                )
                .await;
                continue;
            }
            if self
                .settle_one(target.as_ref(), record, deadline, emitter)
                .await
            {
                // S-b: GitHub asked this client to stop; no more lookups
                // against it in this run.
                stopped = Some("settle stopped by a rate limit of the target".to_string());
            }
        }
    }

    /// Settles one record with a recorded write; `true` = the lookup met a
    /// rate limit (the settle stops for this run).
    async fn settle_one(
        &self,
        target: &dyn PublishTarget,
        record: &SettleCandidate,
        deadline: Instant,
        emitter: &RunEventEmitter<'_>,
    ) -> bool {
        let candidates = record.unverified_candidates();
        let path = record.unverified_write_path.clone().unwrap_or_default();
        let lookup = match tokio::time::timeout_at(
            deadline,
            with_request_deadline(deadline, target.find_remote_blobs(&path, &candidates)),
        )
        .await
        {
            Ok(Ok(Some((artifact, _blob)))) => Lookup::Found(artifact),
            Ok(Ok(None)) => Lookup::Absent,
            Ok(Err(error)) => Lookup::Unsettled(error),
            Err(_) => Lookup::Unsettled(PublishError::RemoteTimeout),
        };
        let now = OffsetDateTime::now_utc();
        let repo = &self.ctx.publish_record_repo;
        let mut retry_not_before = None;
        let mut rate_limited = false;
        let (outcome, reason, receipt) = match lookup {
            Lookup::Found(artifact) => {
                let receipt = PublishAdvanceExtras {
                    local_path: None,
                    remote_target: artifact.remote_target.clone(),
                    commit_sha: artifact.commit_sha.clone(),
                };
                match repo.settle_found(record.id, &receipt, now).await {
                    Ok(true) => ("found", format!("report found at {path}"), Some(artifact)),
                    Ok(false) => (
                        "skipped",
                        "the record is no longer failed-unknown".to_string(),
                        None,
                    ),
                    Err(error) => (
                        "unsettled",
                        format!("found, but not recorded: {}", error.display_user()),
                        None,
                    ),
                }
            }
            Lookup::Absent => {
                let quiet_until = quiet_period_ends(
                    record.unverified_write_authorized_at,
                    self.ctx.lease.publish_duration_seconds,
                );
                if quiet_until.is_none_or(|until| now < until) {
                    // R7 N2: a request authorised that recently may still be
                    // on its way; absent at this HEAD proves nothing yet.
                    ("unsettled", QUIET_PERIOD_REASON.to_string(), None)
                } else {
                    match repo.settle_absent(record.id, now).await {
                        Ok(true) => ("absent", format!("no earlier write at {path}"), None),
                        Ok(false) => (
                            "skipped",
                            "the record is no longer failed-unknown".to_string(),
                            None,
                        ),
                        Err(error) => (
                            "unsettled",
                            format!("absent, but not recorded: {}", error.display_user()),
                            None,
                        ),
                    }
                }
            }
            Lookup::Unsettled(error) => {
                if error.rate_limit_reset().is_some() {
                    rate_limited = true;
                    retry_not_before = rate_limit_retry_not_before(&error, now);
                }
                ("unsettled", error.display_user(), None)
            }
        };
        if outcome == "unsettled"
            && let Err(error) = repo
                .touch_settle_attempt(record.id, now, retry_not_before)
                .await
        {
            tracing::warn!(
                publish_record_id = record.id,
                ?error,
                "settle attempt could not be recorded"
            );
        }
        self.emit_settle(emitter, record, outcome, reason, receipt.as_ref(), None)
            .await;
        rate_limited
    }

    async fn emit_settle(
        &self,
        emitter: &RunEventEmitter<'_>,
        record: &SettleCandidate,
        outcome: &str,
        reason: String,
        receipt: Option<&PublishedArtifact>,
        current_path: Option<&str>,
    ) {
        let level = match outcome {
            "unsettled" | OPERATOR_REQUIRED => "warn",
            _ => "info",
        };
        emitter
            .emit(
                "publish_settle",
                level,
                Some("publish_record"),
                Some(record.id),
                &format!("failed-unknown record settle: {outcome}"),
                Some(json!({
                    "phase": "settle",
                    "category": record.category_key,
                    "report_date": record.report_date,
                    "outcome": outcome,
                    "reason": reason,
                    "recorded_path": record.unverified_write_path,
                    "current_path": current_path,
                    "commit_sha": receipt.and_then(|receipt| receipt.commit_sha.as_deref()),
                    "remote_target": receipt.and_then(|receipt| receipt.remote_target.as_deref()),
                })),
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(rfc3339: &str) -> OffsetDateTime {
        OffsetDateTime::parse(rfc3339, &time::format_description::well_known::Rfc3339).unwrap()
    }

    /// R7 N2: the quiet period is the lease plus an hour after the latest
    /// authorisation; with no recorded time it never ends.
    #[test]
    fn quiet_period_is_the_lease_plus_an_hour_after_the_authorisation() {
        assert_eq!(
            quiet_period_ends(Some(at("2026-11-24T10:00:00Z")), 300),
            Some(at("2026-11-24T11:05:00Z"))
        );
        assert_eq!(quiet_period_ends(None, 300), None);
    }
}
