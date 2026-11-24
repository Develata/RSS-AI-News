//! B1 settle (R6, ADR 0012 §3): before a category's selection, decide the
//! failed-unknown records of that category — `failed` with the recovery mark,
//! whose report may or may not have reached the destination. They keep their
//! snapshot's articles out of selection until decided here:
//! - found → `published_remote` with the receipt, the articles still
//!   `ready_for_publish` promoted;
//! - absent → `remote_write_absent`, the articles selectable again (by the
//!   same run's freeze);
//! - an error or the deadline → left as it is, touched so the next run tries
//!   the others first.
//!
//! Read-only towards the destination. A settle failure never fails the
//! category's publish: it is logged, reported as an event, and selection
//! goes on.

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{PublishError, PublishTarget, PublishedArtifact};
use rss_ai_news_report::render_relative_path;
use rss_ai_news_storage::{PublishAdvanceExtras, SettleCandidate};
use serde_json::json;
use time::{Duration, OffsetDateTime, UtcOffset};
use tokio::time::Instant;

use super::PublishFlow;
use crate::events::RunEventEmitter;

/// Most failed-unknown records one category settles per run (A4).
const SETTLE_LIMIT: u32 = 10;

/// What one settle attempt found.
enum Lookup {
    Found(PublishedArtifact),
    Absent,
    Unsettled(String),
}

/// The earliest `report_date` a settle covers (A4): the freeze selection
/// window (`candidate_window_hours`, `0` = no window) plus one day, read as
/// the calendar date at UTC−12 — the earliest date any timezone shows — so a
/// record whose articles the window can still select is never left out.
fn report_date_floor(now: OffsetDateTime, window_hours: u32) -> String {
    if window_hours == 0 {
        return "0000-01-01".to_string();
    }
    let earliest = (now - Duration::hours(i64::from(window_hours)) - Duration::days(1))
        .to_offset(UtcOffset::from_hms(-12, 0, 0).unwrap_or(UtcOffset::UTC));
    let date = earliest.date();
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

impl PublishFlow {
    /// B1: settles up to [`SETTLE_LIMIT`] failed-unknown records of
    /// `category_key` initialised for the configured remote target, least
    /// recently tried first, within the remote budget of the publish lease;
    /// records of another target identity are reported skipped (they keep
    /// their articles and wait for an operator). No remote target (a local-only run) → no
    /// settle. `path_template` = the category's report path template (for a
    /// record without a recorded path: A2).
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
        let floor = report_date_floor(now, window_hours);
        let candidates = match self
            .ctx
            .publish_record_repo
            .list_settle_candidates(category_key, &identity, &floor, SETTLE_LIMIT)
            .await
        {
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
        // Records of another destination: this target cannot settle them;
        // they keep their articles until an operator decides (A4). Reported,
        // not touched.
        match self
            .ctx
            .publish_record_repo
            .list_settle_skipped(category_key, &identity, &floor, SETTLE_LIMIT)
            .await
        {
            Ok(skipped) => {
                for record in &skipped {
                    let reason = format!(
                        "initialised for {}, not the configured {identity}",
                        record
                            .remote_target
                            .as_deref()
                            .unwrap_or("no remote destination")
                    );
                    self.emit_settle(emitter, record, "skipped", reason, None)
                        .await;
                }
            }
            Err(error) => tracing::warn!(
                category_key,
                ?error,
                "listing failed-unknown records of other destinations failed"
            ),
        }
        if candidates.is_empty() {
            return;
        }
        let deadline = super::remote::remote_deadline(self.ctx.lease.publish_duration_seconds);
        let path_template = path_template
            .filter(|template| !template.trim().is_empty())
            .unwrap_or(&self.ctx.template.path_template);
        for record in &candidates {
            self.settle_one(target.as_ref(), record, path_template, deadline, emitter)
                .await;
        }
    }

    async fn settle_one(
        &self,
        target: &dyn PublishTarget,
        record: &SettleCandidate,
        path_template: &str,
        deadline: Instant,
        emitter: &RunEventEmitter<'_>,
    ) {
        if Instant::now() >= deadline {
            // Not attempted: the next run tries it first (it is not touched).
            self.emit_settle(
                emitter,
                record,
                "skipped",
                "settle deadline reached".to_string(),
                None,
            )
            .await;
            return;
        }
        let candidates = record.unverified_candidates();
        let (lookup, checked) = match record
            .unverified_write_path
            .as_deref()
            .filter(|_| !candidates.is_empty())
        {
            // R6: the recorded path and candidate set.
            Some(path) => (
                match tokio::time::timeout_at(deadline, target.find_remote_blobs(path, &candidates))
                    .await
                {
                    Ok(Ok(Some((artifact, _blob)))) => Lookup::Found(artifact),
                    Ok(Ok(None)) => Lookup::Absent,
                    Ok(Err(error)) => Lookup::Unsettled(error.display_user()),
                    Err(_) => Lookup::Unsettled(PublishError::RemoteTimeout.display_user()),
                },
                path.to_string(),
            ),
            // A2: no recorded write — a file at the report's current path
            // counts as found; its content is not compared.
            None => {
                match render_relative_path(path_template, &record.category_key, &record.report_date)
                {
                    Ok(relative) => (
                        match tokio::time::timeout_at(deadline, target.find_report_path(&relative))
                            .await
                        {
                            Ok(Ok(Some(artifact))) => Lookup::Found(artifact),
                            Ok(Ok(None)) => Lookup::Absent,
                            Ok(Err(error)) => Lookup::Unsettled(error.display_user()),
                            Err(_) => Lookup::Unsettled(PublishError::RemoteTimeout.display_user()),
                        },
                        relative,
                    ),
                    Err(error) => (Lookup::Unsettled(error.display_user()), String::new()),
                }
            }
        };
        let now = OffsetDateTime::now_utc();
        let repo = &self.ctx.publish_record_repo;
        let (outcome, reason, receipt) = match lookup {
            Lookup::Found(artifact) => {
                let receipt = PublishAdvanceExtras {
                    local_path: None,
                    remote_target: artifact.remote_target.clone(),
                    commit_sha: artifact.commit_sha.clone(),
                };
                match repo.settle_found(record.id, &receipt, now).await {
                    Ok(true) => (
                        "found",
                        format!("report found at {checked}"),
                        Some(artifact),
                    ),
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
            Lookup::Absent => match repo.settle_absent(record.id, now).await {
                Ok(true) => ("absent", format!("no earlier write at {checked}"), None),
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
            },
            Lookup::Unsettled(reason) => ("unsettled", reason, None),
        };
        if outcome == "unsettled"
            && let Err(error) = repo.touch_settle_attempt(record.id, now).await
        {
            tracing::warn!(
                publish_record_id = record.id,
                ?error,
                "settle attempt could not be recorded"
            );
        }
        self.emit_settle(emitter, record, outcome, reason, receipt.as_ref())
            .await;
    }

    async fn emit_settle(
        &self,
        emitter: &RunEventEmitter<'_>,
        record: &SettleCandidate,
        outcome: &str,
        reason: String,
        receipt: Option<&PublishedArtifact>,
    ) {
        let level = if outcome == "unsettled" {
            "warn"
        } else {
            "info"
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

    /// The window plus one day, at the earliest timezone: a 48-hour window at
    /// 2026-11-24T10:00Z reaches back to 2026-11-21T10:00Z, which is
    /// 2026-11-20 at UTC−12.
    #[test]
    fn report_date_floor_is_the_window_plus_a_day_at_the_earliest_zone() {
        assert_eq!(
            report_date_floor(at("2026-11-24T10:00:00Z"), 48),
            "2026-11-20"
        );
        assert_eq!(
            report_date_floor(at("2026-11-24T13:00:00Z"), 48),
            "2026-11-21"
        );
        assert_eq!(
            report_date_floor(at("2026-11-24T10:00:00Z"), 0),
            "0000-01-01"
        );
    }
}
