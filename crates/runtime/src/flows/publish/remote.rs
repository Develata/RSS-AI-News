//! [`PublishFlow`] 的 remote 阶段：单条 publish_remote + 批量 publish_remote_batch。
//!
//! `PreparedRemote` 为本阶段私有的批量预备态。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use rss_ai_news_domain::dto::publish::{RemoteBlob, RenderedReport};
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{
    PublishError, PublishTarget, PublishedArtifact, REMOTE_WRITE_UNVERIFIED_KIND, WriteGuard,
    with_request_deadline,
};
use rss_ai_news_report::{RenderConfig, ReportError};
use rss_ai_news_storage::{
    AuthorizeOutcome, ClaimRequest, ClaimedPublishRecord, PublishAdvanceExtras, PublishState,
    PublishTimestampField, TerminalAdvanceOutcome, TerminalAdvanceStatus, UnverifiedWriteUpdate,
    WriteAuthorization, build_owner_id, lease_expires_at,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::artifact::{DeliveryTarget, report_for_delivery};
use super::dto::{
    PublishRemoteBatchOptions, PublishRemoteBatchOutcome, PublishRemoteOptions,
    PublishRemoteOutcome, PublishRemoteStatus,
};
use super::{OwnershipGuard, PublishFlow};
use super::{render_templates_from_ctx, rendered_timestamp};
use crate::events::RunEventEmitter;

struct PreparedRemote {
    publish_record_id: i64,
    promote_article_ids: Vec<i64>,
    item_count: u32,
    /// R5-2: what the batch write puts at the destination for this record.
    blob: RemoteBlob,
    report: RenderedReport,
    /// R7 S-c: the record already holds candidates at that path (recovering
    /// with its recorded path there), so it keeps the path in this batch.
    holds_path: bool,
    /// R5-6: the record was recovering an unverified write at claim.
    recovering: bool,
    /// R6: the candidate set at claim (C0).
    claimed_candidates: Vec<String>,
    /// R6: this record's write as the send authorisation checks it.
    member: GuardMember,
}

impl PreparedRemote {
    /// The release context of this member of a batch: never `single`.
    fn context(&self, sent: bool) -> ReleaseContext<'_> {
        ReleaseContext {
            written: Some(&self.blob),
            claimed_candidates: &self.claimed_candidates,
            recovering: self.recovering,
            sent,
            authorized_once: false,
            single: false,
        }
    }
}

// Start the shared preparation/remote budget before claiming so claim latency
// consumes it too. Reserve 20% for releases; claim and cleanup database writes
// retain their own failure/recovery semantics rather than being cancelled here.
pub(super) fn remote_deadline(lease_seconds: u64) -> Instant {
    let lease = StdDuration::from_secs(lease_seconds);
    Instant::now() + (lease - lease / 5)
}

/// P-B2: a remote call cut off by [`remote_deadline`] may already have
/// written. Half of the reserved 20% of the lease is given to a read-only
/// HEAD check; the other half stays for the database release. The
/// owner-guarded advance still refuses a record whose lease was lost.
fn verify_deadline(deadline: Instant, lease_seconds: u64) -> Instant {
    deadline + StdDuration::from_secs(lease_seconds) / 10
}

/// Read-only receipt lookup after a remote timeout. `Ok` = the destination
/// holds every report; `RemoteTimeout` = it does not (the timeout stands);
/// `RemoteWriteUnverified` = the check failed or ran out of time, so whether
/// the cut-off call wrote is unknown (R3F-B2).
async fn verify_after_timeout(
    target: &dyn PublishTarget,
    reports: &[RenderedReport],
    until: Instant,
) -> Result<rss_ai_news_publish::PublishedBatchArtifact, PublishError> {
    let unverified = |verification: PublishError| PublishError::RemoteWriteUnverified {
        write: Box::new(PublishError::RemoteTimeout),
        verification: Box::new(verification),
    };
    if Instant::now() >= until {
        return Err(unverified(PublishError::RemoteTimeout));
    }
    match tokio::time::timeout_at(
        until,
        with_request_deadline(until, target.find_published(reports)),
    )
    .await
    {
        Ok(Ok(Some(batch))) if batch.artifacts.len() == reports.len() => {
            tracing::info!(
                reports = reports.len(),
                commit_sha = batch.commit_sha.as_deref(),
                "remote publish timed out but the destination already holds every report"
            );
            Ok(batch)
        }
        Ok(Ok(_)) => Err(PublishError::RemoteTimeout),
        Ok(Err(error)) => {
            tracing::warn!(?error, "post-timeout HEAD check failed; outcome unverified");
            Err(unverified(error))
        }
        Err(_) => {
            tracing::warn!("post-timeout HEAD check ran out of time; outcome unverified");
            Err(unverified(PublishError::RemoteTimeout))
        }
    }
}

/// `last_error` reason of a recovery deferred before its check settled (R4-1).
pub(super) const EARLIER_WRITE_UNVERIFIED: &str =
    "github write of an earlier attempt still unverified";
/// `last_error` reason of a receipt the destination holds but the database
/// did not record (R5-1).
const RECEIPT_NOT_RECORDED: &str = "github holds the report but its receipt was not recorded";

/// R4-1: the record's previous remote attempt ended
/// `remote_write_unverified` — its write may have landed.
fn has_unverified_write(claimed: &ClaimedPublishRecord) -> bool {
    claimed.last_error_kind.as_deref() == Some(REMOTE_WRITE_UNVERIFIED_KIND)
}

/// R6: the path of the writes in the candidate set, `None` when the set is
/// empty (a target that records no blob, a record marked before migration
/// 0010 or a fresh one).
fn recorded_path<'a>(claimed: &'a ClaimedPublishRecord, candidates: &[String]) -> Option<&'a str> {
    claimed
        .unverified_write_path
        .as_deref()
        .filter(|_| !candidates.is_empty())
}

/// R4-1: read-only fixed-HEAD content check for a record whose earlier write
/// is unverified, run before any write. `Ok(Some(receipt))` = the
/// destination already holds it (record this receipt and send nothing);
/// `Ok(None)` = it is confirmed absent (write normally, charged normally);
/// `Err` = the check failed, was rate limited or ran out of the remote
/// deadline, so nothing is settled: [`PublishError::EarlierWriteUnverified`],
/// released deferred.
///
/// R6: with a candidate set the check reads, at one head, the blob at the
/// recorded `path` and asks whether it is one of `candidates` — where the
/// earlier writes went, whatever the configured prefix, path template or
/// report templates say now; any candidate that landed settles the record,
/// with its own receipt. Without one (a target that records nothing, or a
/// record marked before migration 0010) it looks for the report as rendered
/// now.
async fn check_earlier_write(
    target: &dyn PublishTarget,
    report: &RenderedReport,
    recorded: Option<(&str, &[String])>,
    deadline: Instant,
) -> Result<Option<PublishedArtifact>, PublishError> {
    let unsettled = |verification: PublishError| PublishError::EarlierWriteUnverified {
        verification: Box::new(verification),
    };
    if Instant::now() >= deadline {
        return Err(unsettled(PublishError::RemoteTimeout));
    }
    if let Some((path, candidates)) = recorded {
        return match tokio::time::timeout_at(
            deadline,
            with_request_deadline(deadline, target.find_remote_blobs(path, candidates)),
        )
        .await
        {
            Ok(Ok(Some((artifact, blob_sha)))) => {
                tracing::info!(
                    commit_sha = artifact.commit_sha.as_deref(),
                    path,
                    blob_sha = blob_sha.as_str(),
                    "earlier unverified write found at HEAD; recording its receipt"
                );
                Ok(Some(artifact))
            }
            Ok(Ok(None)) => Ok(None),
            Ok(Err(error)) => Err(unsettled(error)),
            Err(_) => Err(unsettled(PublishError::RemoteTimeout)),
        };
    }
    match tokio::time::timeout_at(
        deadline,
        with_request_deadline(
            deadline,
            target.find_published(std::slice::from_ref(report)),
        ),
    )
    .await
    {
        Ok(Ok(Some(mut batch))) if batch.artifacts.len() == 1 => {
            tracing::info!(
                commit_sha = batch.commit_sha.as_deref(),
                "earlier unverified write found at HEAD; recording its receipt"
            );
            Ok(Some(batch.artifacts.remove(0)))
        }
        // A target breaking the one-artifact-per-report contract settles
        // nothing either.
        Ok(Ok(Some(batch))) => Err(unsettled(PublishError::api(
            502,
            format!(
                "find_published returned {} artifacts for 1 report",
                batch.artifacts.len()
            ),
        ))),
        Ok(Ok(None)) => Ok(None),
        Ok(Err(error)) => Err(unsettled(error)),
        Err(_) => Err(unsettled(PublishError::RemoteTimeout)),
    }
}

/// R5-5: kind of a write held because another category's record holds its
/// destination.
pub(super) const REMOTE_PATH_CONFLICT_KIND: &str = "remote_path_conflict";
/// Outcome kind of every item of a batch that repeats a record id.
const DUPLICATE_BATCH_RECORD_KIND: &str = "duplicate_publish_record";
/// R6 (A5): kind of a write refused because the record's candidate set is
/// full.
const REMOTE_CANDIDATES_FULL_KIND: &str = "remote_candidates_full";

/// R5-4: the recovery check confirmed the earlier writes absent at their
/// recorded path. If this attempt would write elsewhere, a request of an
/// earlier attempt may still land there and leave two copies, so the attempt
/// is held: `Some` = [`PublishError::EarlierWriteUnverified`] carrying
/// [`PublishError::RemoteDestinationChanged`] (deferred, candidates kept).
/// Same path → `None`, write (GitHub's update-by-sha and the batch's
/// fast-forward-only ref update keep one file there). No recorded path (rows
/// marked before migration 0010, targets that record none) → `None`, as
/// R4-1.
fn destination_changed(
    recorded: Option<&str>,
    written: Option<&RemoteBlob>,
) -> Option<PublishError> {
    let recorded = recorded?;
    if written.is_some_and(|written| written.path == recorded) {
        return None;
    }
    Some(PublishError::EarlierWriteUnverified {
        verification: Box::new(PublishError::RemoteDestinationChanged {
            recorded: recorded.to_string(),
            current: written.map(|written| written.path.clone()),
        }),
    })
}

/// R6: what a failed attempt's release does. `update` = what happens to the
/// candidate set; `keep` = the mark kind is persisted instead of the real
/// one (the event still carries the real one); `remains` = the set is not
/// empty afterwards, so the storage's final-kind rule persists the mark
/// anyway.
#[derive(Debug)]
struct MarkDecision<'a> {
    keep: bool,
    update: UnverifiedWriteUpdate<'a>,
    remains: bool,
}

impl MarkDecision<'_> {
    /// Whether the persisted kind is the recovery mark.
    fn marked(&self) -> bool {
        self.keep || self.remains
    }
}

/// What a release needs to decide the candidate set (R6): the blob this
/// attempt's write put (or would have put) at the destination, the
/// candidate set at claim (C0), whether the record was recovering at claim,
/// whether the send authorisation cleared a request of this attempt
/// (`sent`) and exactly one (`authorized_once`, R7 S-d), and whether that
/// was the single-report path (one PUT) rather than a batch.
#[derive(Debug, Clone, Copy)]
struct ReleaseContext<'a> {
    written: Option<&'a RemoteBlob>,
    claimed_candidates: &'a [String],
    recovering: bool,
    sent: bool,
    authorized_once: bool,
    single: bool,
}

impl<'a> ReleaseContext<'a> {
    /// A release before anything of this attempt was authorised.
    fn unsent(claimed_candidates: &'a [String], recovering: bool, single: bool) -> Self {
        Self {
            written: None,
            claimed_candidates,
            recovering,
            sent: false,
            authorized_once: false,
            single,
        }
    }
}

/// R6 release decision (the DB is the only truth; a release never writes a
/// candidate back):
/// - nothing authorised in this attempt (`!sent`, whatever the error —
///   held, unconfirmed, a storage error at the authorisation, a timeout or
///   failure before it): C0 empty → `Clear`, otherwise `Keep` (an extra,
///   unsent blob a failed authorisation may have committed can never be
///   found);
/// - the single-report path whose one authorised PUT — exactly one
///   authorisation in this attempt (R7 S-d: a target that asked twice may
///   have sent B twice) — ended in a definite refusal
///   ([`PublishError::is_definite_refusal`]) for a blob B that is not in C0
///   → `Remove(B)`: that request did not land, and no earlier request
///   carried B;
/// - everything else that was sent → `Keep`: a 5xx, a transport failure, a
///   deadline or an unverified outcome may have landed, a batch may have
///   sent more than one request, and with B in C0 an earlier request with
///   the same blob may still land. A batch never removes.
///
/// The mark kind is persisted for a record recovering at claim, for the
/// unverified kinds and for a sent write not proven refused; otherwise the
/// real kind (the final-kind rule still persists the mark while candidates
/// remain).
fn release_decision<'a>(error: &PublishError, context: ReleaseContext<'a>) -> MarkDecision<'a> {
    let refused_single =
        context.sent && context.authorized_once && context.single && error.is_definite_refusal();
    let update = if !context.sent {
        if context.claimed_candidates.is_empty() {
            UnverifiedWriteUpdate::Clear
        } else {
            UnverifiedWriteUpdate::Keep
        }
    } else {
        match context.written {
            Some(written)
                if refused_single && !context.claimed_candidates.contains(&written.blob_sha) =>
            {
                UnverifiedWriteUpdate::Remove(&written.blob_sha)
            }
            _ => UnverifiedWriteUpdate::Keep,
        }
    };
    let keep = context.recovering
        || matches!(
            error,
            PublishError::RemoteWriteUnverified { .. }
                | PublishError::EarlierWriteUnverified { .. }
        )
        || (context.sent && !refused_single);
    // The set after the update: C0 plus this attempt's blob once authorised.
    let authorized = context
        .written
        .filter(|_| context.sent)
        .map(|written| written.blob_sha.as_str());
    let set = context
        .claimed_candidates
        .iter()
        .map(String::as_str)
        .chain(authorized)
        .collect::<Vec<_>>();
    let remains = match update {
        UnverifiedWriteUpdate::Clear => false,
        UnverifiedWriteUpdate::Keep => !set.is_empty(),
        UnverifiedWriteUpdate::Remove(removed) => set.iter().any(|blob| *blob != removed),
    };
    MarkDecision {
        keep,
        update,
        remains,
    }
}

/// R6: one record's write as the send authorisation checks it: the record,
/// its category, the target identity it was initialised for and the receipt
/// and blob of the write. Every remote write records a blob (R7 N5: a report
/// the target gives none is refused before any send). A record or target
/// without an identity or a receipt passes `""`, which matches no holder.
#[derive(Debug, Clone)]
struct GuardMember {
    id: i64,
    category_key: String,
    target_identity: String,
    receipt_target: String,
    blob: RemoteBlob,
}

impl GuardMember {
    fn new(claimed: &ClaimedPublishRecord, target: &dyn PublishTarget, blob: &RemoteBlob) -> Self {
        Self {
            id: claimed.id,
            category_key: claimed.category_key.clone(),
            target_identity: claimed.remote_target.clone().unwrap_or_default(),
            receipt_target: target.receipt_target(&blob.path).unwrap_or_default(),
            blob: blob.clone(),
        }
    }

    fn authorization(&self) -> WriteAuthorization<'_> {
        WriteAuthorization {
            id: self.id,
            category_key: &self.category_key,
            target_identity: &self.target_identity,
            receipt_target: &self.receipt_target,
            path: &self.blob.path,
            blob_sha: &self.blob.blob_sha,
        }
    }
}

/// R6: why the send authorisation refused a write; the runtime releases the
/// attempt by it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GuardRefusal {
    /// Another worker took a member over (or the lease check failed).
    LeaseLost,
    /// `holder_id`, a record of another category, holds member
    /// `record_id`'s destination.
    HeldBy { record_id: i64, holder_id: i64 },
    /// Member `record_id`'s candidate set is full.
    CandidatesFull { record_id: i64 },
    /// The authorisation could not be recorded (its commit outcome may be
    /// unknown): treated as unsent; charged only if the storage error is not
    /// retryable (so it cannot repeat uncharged forever).
    Storage { reason: String, retryable: bool },
}

/// R5-9 / R6: asked by the target right before each mutating request (a
/// contents PUT, a ref PATCH), after the reads it depends on. In one storage
/// transaction it checks that this worker still holds every member in
/// `stored_local`, that no other category's record holds a member's
/// destination, and adds each member's blob to its candidate set
/// ([`rss_ai_news_storage::PublishRecordRepository::authorize_remote_write`]).
/// It counts the authorised requests (R7 S-d); any other outcome is kept for
/// the runtime and refused as [`PublishError::WriteNotConfirmed`]. A takeover
/// after the authorisation, before the request reaches GitHub, is not
/// excluded (ADR 0012 §3, R5-9).
struct LeaseGuard<'a> {
    repo: &'a dyn rss_ai_news_storage::PublishRecordRepository,
    owner: &'a str,
    members: Vec<GuardMember>,
    exact: bool,
    authorizations: std::sync::atomic::AtomicUsize,
    refusal: std::sync::Mutex<Option<GuardRefusal>>,
}

impl<'a> LeaseGuard<'a> {
    fn new(
        repo: &'a dyn rss_ai_news_storage::PublishRecordRepository,
        owner: &'a str,
        members: Vec<GuardMember>,
        exact: bool,
    ) -> Self {
        Self {
            repo,
            owner,
            members,
            exact,
            authorizations: std::sync::atomic::AtomicUsize::new(0),
            refusal: std::sync::Mutex::new(None),
        }
    }

    /// Whether a mutating request of this attempt was authorised.
    fn sent(&self) -> bool {
        self.authorizations() > 0
    }

    /// How many mutating requests of this attempt were authorised.
    fn authorizations(&self) -> usize {
        self.authorizations
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Why the last authorisation refused, if it did.
    fn refusal(&self) -> Option<GuardRefusal> {
        self.refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn authorize(&self) -> Result<AuthorizeOutcome, rss_ai_news_storage::StorageError> {
        let authorizations = self
            .members
            .iter()
            .map(GuardMember::authorization)
            .collect::<Vec<_>>();
        let now = OffsetDateTime::now_utc();
        if self.exact {
            self.repo
                .authorize_remote_write_exact(self.owner, &authorizations, now)
                .await
        } else {
            self.repo
                .authorize_remote_write(self.owner, &authorizations, now)
                .await
        }
    }
}

#[async_trait::async_trait]
impl WriteGuard for LeaseGuard<'_> {
    async fn confirm(&self) -> Result<(), PublishError> {
        let (refusal, reason) = match self.authorize().await {
            Ok(AuthorizeOutcome::Authorized) => {
                self.authorizations
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(());
            }
            Ok(AuthorizeOutcome::LeaseLost) => (
                GuardRefusal::LeaseLost,
                "another worker took the publish record over".to_string(),
            ),
            Ok(AuthorizeOutcome::HeldBy {
                record_id,
                holder_id,
            }) => (
                GuardRefusal::HeldBy {
                    record_id,
                    holder_id,
                },
                format!(
                    "the destination of publish record {record_id} is held by publish record \
                     {holder_id} of another category"
                ),
            ),
            Ok(AuthorizeOutcome::CandidatesFull { record_id }) => (
                GuardRefusal::CandidatesFull { record_id },
                format!("publish record {record_id} holds too many unsettled writes"),
            ),
            Err(error) => {
                let reason = format!("write authorization failed: {}", error.display_user());
                (
                    GuardRefusal::Storage {
                        reason: reason.clone(),
                        retryable: error.is_retryable(),
                    },
                    reason,
                )
            }
        };
        *self
            .refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(refusal);
        Err(PublishError::WriteNotConfirmed { reason })
    }
}

/// The single-report write within `deadline`, `guard` asked right before
/// the PUT (R5-9 / R6). A call cut off by the deadline is verified read-only
/// before it is reported (P-B2) — only if the guard authorised its write
/// (R2); otherwise nothing was sent and the timeout stands.
async fn send_report(
    target: &dyn PublishTarget,
    report: &RenderedReport,
    guard: &LeaseGuard<'_>,
    deadline: Instant,
    lease_seconds: u64,
) -> Result<PublishedArtifact, PublishError> {
    if Instant::now() >= deadline {
        return Err(PublishError::RemoteTimeout);
    }
    match tokio::time::timeout_at(
        deadline,
        with_request_deadline(deadline, target.publish_guarded(report, guard)),
    )
    .await
    {
        Ok(result) => result,
        Err(_) if !guard.sent() => Err(PublishError::RemoteTimeout),
        // The cancelled call may already have written.
        Err(_) => verify_after_timeout(
            target,
            std::slice::from_ref(report),
            verify_deadline(deadline, lease_seconds),
        )
        .await
        .map(|mut batch| batch.artifacts.remove(0)),
    }
}

/// Longest wait a rate limit may impose on the next claim. GitHub's primary
/// quota resets within the hour; a larger (or hostile) reset time must not
/// park a record — which keeps owning its snapshot's articles — for longer.
const MAX_RATE_LIMIT_WAIT: Duration = Duration::hours(1);

/// R1-P-S12: GitHub asks to wait until `reset_at` (Retry-After or quota
/// reset) before trying again; persisted so the next claim honours it.
/// Capped at `now + MAX_RATE_LIMIT_WAIT`; `None` for other errors and for a
/// reset that is not in the future (no wait to honour — persisting `now`
/// would only make a same-millisecond re-claim miss on SQLite's rounding).
/// Also applies to the rate limit an unverified write's HEAD verification ran
/// into (R3F-B2, [`PublishError::rate_limit_reset`]).
pub(super) fn rate_limit_retry_not_before(
    error: &PublishError,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let reset_at = error.rate_limit_reset()?;
    if reset_at <= now {
        return None;
    }
    let latest = now.checked_add(MAX_RATE_LIMIT_WAIT).unwrap_or(now);
    Some(reset_at.min(latest))
}

/// An attempt released without charging the stage budget — the record keeps
/// its state and its snapshot's articles, the claim is refunded and only
/// `next_attempt_at` (if any) delays the next claim:
/// - R3F-B2: a write whose HEAD verification did not complete;
/// - R4-1: a record whose earlier write is still unverified;
/// - R3F-S12 / R4-4: every rate limit, whether or not it leaves a future wait
///   to persist. GitHub refused the request; that is not a failed attempt, so
///   even the last budget must not fold the record to `failed`. A deadline
///   already past (`Retry-After: 0`, or one that elapsed before the release)
///   stores no wait; the record is retried at the next run, one attempt per
///   run, with no request resent inside a claim (R3F-B1).
fn is_deferred_retry(error: &PublishError) -> bool {
    matches!(
        error,
        PublishError::RemoteWriteUnverified { .. }
            | PublishError::EarlierWriteUnverified { .. }
            | PublishError::GitHubRateLimit { .. }
            // R5-9: nothing was sent; not an attempt to charge.
            | PublishError::WriteNotConfirmed { .. }
    )
}

enum RemotePreparationError {
    Report(ReportError),
    Timeout,
}

async fn prepare_remote_report(
    delivery: impl Future<Output = Result<(RenderedReport, Vec<i64>), ReportError>>,
    id: i64,
    deadline: Instant,
    emitter: &RunEventEmitter<'_>,
    phase: &'static str,
) -> Result<(RenderedReport, Vec<i64>), RemotePreparationError> {
    // A stalled event insert or snapshot read consumes the same lease budget
    // as the remote call. A timed-out preparation must remain retryable.
    if Instant::now() >= deadline {
        return Err(RemotePreparationError::Timeout);
    }
    let prepared = tokio::time::timeout_at(deadline, async {
        emitter
            .emit(
                "publish_started",
                "info",
                Some("publish_record"),
                Some(id),
                "remote publish started",
                Some(json!({ "phase": phase })),
            )
            .await;
        delivery.await
    })
    .await
    .map_err(|_| RemotePreparationError::Timeout)?
    .map_err(RemotePreparationError::Report)?;
    // Timeout cannot preempt synchronous rendering inside a single future poll.
    if Instant::now() >= deadline {
        return Err(RemotePreparationError::Timeout);
    }
    Ok(prepared)
}

/// R7 N5: the refusal of a report whose write the target would not record
/// (`remote_blob` gave none): permanent, before any send.
fn no_remote_blob(report: &RenderedReport) -> PublishError {
    PublishError::InvalidPath(format!(
        "{}: the remote target records no blob for this report, so a write \
         that lands could not be recovered after a crash",
        report.relative_path
    ))
}

/// Target drift guard: a `stored_local` record carries the destination it was
/// initialised for (`owner/repo:branch`). If the configured target now
/// declares a different identity, sending would publish the frozen snapshot to
/// a repository/branch nobody chose for it, so the stage refuses before any
/// request. Targets without an identity are not compared.
fn target_drift(
    claimed: &ClaimedPublishRecord,
    target: &dyn PublishTarget,
) -> Option<PublishError> {
    let current = target.target_identity()?;
    if claimed.remote_target.as_deref() == Some(current.as_str()) {
        None
    } else {
        Some(PublishError::RemoteTargetMismatch {
            stored: claimed.remote_target.clone(),
            current,
        })
    }
}

fn mismatch_status(error: &PublishError) -> PublishRemoteStatus {
    match error {
        PublishError::RemoteTargetMismatch { stored, current } => {
            PublishRemoteStatus::TargetMismatch {
                stored: stored.clone(),
                current: current.clone(),
            }
        }
        other => PublishRemoteStatus::Failed {
            error_kind: other.error_kind().to_string(),
        },
    }
}

impl PublishFlow {
    async fn refuse_target_drift(
        &self,
        claimed: &ClaimedPublishRecord,
        owner: &str,
        target: &dyn PublishTarget,
        context: ReleaseContext<'_>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<PublishRemoteStatus> {
        let error = target_drift(claimed, target)?;
        match self.ctx.publish_record_repo.frozen_inputs(claimed.id).await {
            Ok(Some(_)) => {
                self.release_evidence_refusal(
                    claimed.id,
                    owner,
                    PublishState::StoredLocal,
                    &error.to_string(),
                    context.recovering,
                    emitter,
                )
                .await
            }
            Ok(None) => {
                self.release_publish_error_for_record(
                    claimed.id, owner, &error, context, phase, emitter,
                )
                .await
            }
            Err(error) => {
                let error_kind = self
                    .release_preparation_error(
                        claimed.id,
                        owner,
                        &RemotePreparationError::Report(ReportError::Storage(error)),
                        context,
                        emitter,
                    )
                    .await;
                return Some(PublishRemoteStatus::Failed { error_kind });
            }
        }
        Some(mismatch_status(&error))
    }

    pub async fn publish_remote(&self, opts: PublishRemoteOptions) -> PublishRemoteOutcome {
        self.publish_remote_inner(None, Some(opts)).await
    }

    /// 只领取指定 `publish_record_id`（且处于 `StoredLocal`）的记录；单分类
    /// `publish` 命令使用，避免全库 claim 领到其他分类的记录。
    pub async fn publish_remote_record(
        &self,
        publish_record_id: i64,
        opts: PublishRemoteOptions,
    ) -> PublishRemoteOutcome {
        self.publish_remote_inner(Some(publish_record_id), Some(opts))
            .await
    }

    pub(super) async fn publish_remote_record_exact(&self, id: i64) -> PublishRemoteOutcome {
        self.publish_remote_inner(Some(id), None).await
    }

    async fn publish_remote_inner(
        &self,
        publish_record_id: Option<i64>,
        opts: Option<PublishRemoteOptions>,
    ) -> PublishRemoteOutcome {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        let target = match self.ctx.publish_target_remote.as_ref() {
            Some(target) => Arc::clone(target),
            None => {
                tracing::warn!("publish_remote called without publish_target_remote configured");
                return PublishRemoteOutcome {
                    publish_record_id: 0,
                    status: PublishRemoteStatus::MissingTarget,
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                };
            }
        };

        // W15 §5：publish CLI 断点续跑时 publish_remote 可能是本次 run 的
        // 首次 claim（record 停在 stored_local），同样接 ① + ②（codex
        // W15-P4 复审）。
        let exact = opts.is_none();
        if !exact {
            self.run_publish_maintenance(&emitter).await;
        }

        if let Some(status) = self
            .rate_limited_send(target.as_ref(), publish_record_id.into_iter(), &emitter)
            .await
        {
            return PublishRemoteOutcome {
                publish_record_id: publish_record_id.unwrap_or(0),
                status,
                commit_sha: None,
                remote_target: None,
                item_count: 0,
            };
        }

        let deadline = remote_deadline(self.ctx.lease.publish_duration_seconds);
        let now = OffsetDateTime::now_utc();
        let owner = build_owner_id();
        let claim = ClaimRequest {
            owner: owner.clone(),
            now,
            lease_expires_at: lease_expires_at(
                now,
                Duration::seconds(self.ctx.lease.publish_duration_seconds as i64),
            ),
            batch_size: 1,
            max_attempts: self.ctx.retry.publish_max_attempts,
        };
        let claimed_result = if let Some(publish_record_id) = publish_record_id {
            self.ctx
                .publish_record_repo
                .claim_local_for_remote_publish_by_ids(&claim, &[publish_record_id])
                .await
        } else {
            self.ctx
                .publish_record_repo
                .claim_local_for_remote_publish(&claim)
                .await
        };
        let claimed = match claimed_result {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("claim local for remote publish failed: {error}");
                return PublishRemoteOutcome {
                    publish_record_id: 0,
                    status: PublishRemoteStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                };
            }
        };
        let claimed = match claimed.into_iter().next() {
            Some(claimed) => claimed,
            None => {
                return PublishRemoteOutcome {
                    publish_record_id: 0,
                    status: PublishRemoteStatus::NothingToClaim,
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                };
            }
        };

        let unverified_write = has_unverified_write(&claimed);
        if exact && unverified_write {
            self.release_evidence_refusal(claimed.id, &owner, PublishState::StoredLocal,
                "an earlier write became unverified; resume again to check the recorded destination read-only",
                true, &emitter).await;
            return PublishRemoteOutcome {
                publish_record_id: claimed.id,
                status: PublishRemoteStatus::Failed {
                    error_kind: REMOTE_WRITE_UNVERIFIED_KIND.into(),
                },
                commit_sha: None,
                remote_target: None,
                item_count: 0,
            };
        }
        // R6: C0, the candidate set at claim.
        let claimed_candidates = claimed.unverified_candidates();
        let unsent = ReleaseContext::unsent(&claimed_candidates, unverified_write, true);
        if let Some(status) = self
            .refuse_target_drift(
                &claimed,
                &owner,
                target.as_ref(),
                unsent,
                "publish_remote",
                &emitter,
            )
            .await
        {
            return PublishRemoteOutcome {
                publish_record_id: claimed.id,
                status,
                commit_sha: None,
                remote_target: None,
                item_count: 0,
            };
        }

        if let Some(status) = self
            .remote_ownership_status(
                claimed.id,
                &owner,
                unverified_write,
                "publish_remote",
                &emitter,
            )
            .await
        {
            return PublishRemoteOutcome {
                publish_record_id: claimed.id,
                status,
                commit_sha: None,
                remote_target: None,
                item_count: 0,
            };
        }

        let render_config = || {
            opts.map(|opts| RenderConfig {
                category_display_name: opts.category_display_name,
                report_title: opts.report_title,
                generated_at: rendered_timestamp(claimed.rendered_at, opts.generated_at),
                templates: render_templates_from_ctx(&self.ctx, opts.path_template.as_deref()),
            })
        };
        let (report, promote_article_ids) = match prepare_remote_report(
            report_for_delivery(&self.ctx, &claimed, DeliveryTarget::Remote, render_config),
            claimed.id,
            deadline,
            &emitter,
            "publish_remote",
        )
        .await
        {
            Ok(report) => report,
            Err(error) => {
                let error_kind = self
                    .release_preparation_error(claimed.id, &owner, &error, unsent, &emitter)
                    .await;
                return PublishRemoteOutcome {
                    publish_record_id: claimed.id,
                    status: PublishRemoteStatus::Failed { error_kind },
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                };
            }
        };

        let item_count = promote_article_ids.len() as u32;

        let lease_seconds = self.ctx.lease.publish_duration_seconds;
        // R5-2: what a write of this report puts at the destination now.
        // R7 N5: a write whose blob is not recorded could land and be lost
        // to a crash; refused before any send.
        let Some(written) = target.remote_blob(&report) else {
            let error = no_remote_blob(&report);
            self.release_publish_error_for_record(
                claimed.id,
                &owner,
                &error,
                unsent,
                "publish_remote",
                &emitter,
            )
            .await;
            return PublishRemoteOutcome {
                publish_record_id: claimed.id,
                status: PublishRemoteStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                },
                commit_sha: None,
                remote_target: None,
                item_count,
            };
        };
        let recorded = recorded_path(&claimed, &claimed_candidates);
        let member = GuardMember::new(&claimed, target.as_ref(), &written);
        // R6: the send authorisation, asked right before the PUT.
        let guard = LeaseGuard::new(
            self.ctx.publish_record_repo.as_ref(),
            &owner,
            vec![member.clone()],
            exact,
        );
        // Gates in order: R4-1 recovery check (read-only, before any write)
        // → R5-4 hold on a changed destination → R5-5 read-only holder check
        // (a held record skips the target's reads) → send, authorised at the
        // PUT.
        let settled = if unverified_write {
            match check_earlier_write(
                target.as_ref(),
                &report,
                recorded.map(|path| (path, claimed_candidates.as_slice())),
                deadline,
            )
            .await
            {
                Ok(Some(found)) => Some(Ok(found)),
                Ok(None) => destination_changed(recorded, Some(&written)).map(Err),
                Err(error) => Some(Err(error)),
            }
        } else {
            None
        };
        let result = match settled {
            Some(result) => result,
            None => {
                if let Err(status) = self
                    .gate_remote_write(&member, &owner, unsent, exact, "publish_remote", &emitter)
                    .await
                {
                    return PublishRemoteOutcome {
                        publish_record_id: claimed.id,
                        status,
                        commit_sha: None,
                        remote_target: None,
                        item_count,
                    };
                }
                send_report(target.as_ref(), &report, &guard, deadline, lease_seconds).await
            }
        };
        let now = OffsetDateTime::now_utc();
        let artifact = match result {
            Ok(artifact) => artifact,
            Err(error) => {
                let context = ReleaseContext {
                    written: Some(&written),
                    sent: guard.sent(),
                    authorized_once: guard.authorizations() == 1,
                    ..unsent
                };
                let status = match guard.refusal() {
                    Some(refusal) => {
                        self.release_refused_write(
                            claimed.id,
                            &owner,
                            &refusal,
                            &error,
                            context,
                            Some(written.path.as_str()),
                            "publish_remote",
                            &emitter,
                        )
                        .await
                    }
                    None => {
                        self.release_publish_error_for_record(
                            claimed.id,
                            &owner,
                            &error,
                            context,
                            "publish_remote",
                            &emitter,
                        )
                        .await;
                        PublishRemoteStatus::Failed {
                            error_kind: error.error_kind().to_string(),
                        }
                    }
                };
                return PublishRemoteOutcome {
                    publish_record_id: claimed.id,
                    status,
                    commit_sha: None,
                    remote_target: None,
                    item_count,
                };
            }
        };

        let status = self
            .advance_published_remote(
                claimed.id,
                &owner,
                promote_article_ids,
                &artifact,
                item_count,
                "publish_remote",
                "published remotely",
                now,
                &emitter,
            )
            .await;
        PublishRemoteOutcome {
            publish_record_id: claimed.id,
            status,
            commit_sha: artifact.commit_sha,
            remote_target: artifact.remote_target,
            item_count,
        }
    }

    /// R9 Q11: this run's settle saw `target` rate limited and the wait is
    /// not over: the send stage claims and sends nothing (the records stay
    /// as they are, for a later run) and reports `github_rate_limit` for
    /// `ids`. `None` = no such wait.
    async fn rate_limited_send(
        &self,
        target: &dyn PublishTarget,
        ids: impl Iterator<Item = i64>,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<PublishRemoteStatus> {
        let identity = target.target_identity()?;
        let until = self.settle_cooldown(&identity, OffsetDateTime::now_utc())?;
        let error_kind = PublishError::rate_limit(until).error_kind().to_string();
        for id in ids {
            emitter
                .emit(
                    "publish_failed",
                    "warn",
                    Some("publish_record"),
                    Some(id),
                    &format!(
                        "not sent: {identity} is rate limited until {until} (seen by this run's \
                         settle); the record is left for a later run"
                    ),
                    Some(json!({
                        "phase": "publish_remote",
                        "error_kind": error_kind,
                        "claimed": false,
                    })),
                )
                .await;
        }
        Some(PublishRemoteStatus::Failed { error_kind })
    }

    pub async fn publish_remote_batch(
        &self,
        opts: PublishRemoteBatchOptions,
    ) -> PublishRemoteBatchOutcome {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        let target = match self.ctx.publish_target_remote.as_ref() {
            Some(target) => Arc::clone(target),
            None => {
                tracing::warn!(
                    "publish_remote_batch called without publish_target_remote configured"
                );
                return PublishRemoteBatchOutcome {
                    commit_sha: None,
                    items: opts
                        .items
                        .into_iter()
                        .map(|item| PublishRemoteOutcome {
                            publish_record_id: item.publish_record_id,
                            status: PublishRemoteStatus::MissingTarget,
                            commit_sha: None,
                            remote_target: None,
                            item_count: 0,
                        })
                        .collect(),
                };
            }
        };
        if opts.items.is_empty() {
            return PublishRemoteBatchOutcome {
                items: Vec::new(),
                commit_sha: None,
            };
        }
        // One claim serves every item with its id, so a repeated id would
        // send one snapshot twice (e.g. under two path templates). A caller
        // bug: nothing is claimed or sent.
        let mut seen = std::collections::HashSet::new();
        if !opts
            .items
            .iter()
            .all(|item| seen.insert(item.publish_record_id))
        {
            tracing::error!("publish_remote_batch called with a repeated publish_record_id");
            return PublishRemoteBatchOutcome {
                commit_sha: None,
                items: opts
                    .items
                    .into_iter()
                    .map(|item| PublishRemoteOutcome {
                        publish_record_id: item.publish_record_id,
                        status: PublishRemoteStatus::Failed {
                            error_kind: DUPLICATE_BATCH_RECORD_KIND.to_string(),
                        },
                        commit_sha: None,
                        remote_target: None,
                        item_count: 0,
                    })
                    .collect(),
            };
        }

        if let Some(status) = self
            .rate_limited_send(
                target.as_ref(),
                opts.items.iter().map(|item| item.publish_record_id),
                &emitter,
            )
            .await
        {
            self.run_publish_maintenance(&emitter).await;
            return PublishRemoteBatchOutcome {
                commit_sha: None,
                items: opts
                    .items
                    .into_iter()
                    .map(|item| PublishRemoteOutcome {
                        publish_record_id: item.publish_record_id,
                        status: status.clone(),
                        commit_sha: None,
                        remote_target: None,
                        item_count: 0,
                    })
                    .collect(),
            };
        }

        // R6: the batch release rules (never Remove, one verdict for every
        // member) hold only for a target that lands a batch all or nothing
        // (GitHub: one commit, one ref update). Any other target publishes
        // member by member through the single-report path, so each member
        // gets its own result, its own release and the single path's
        // Remove-after-refusal rule. There is no batch commit then.
        if !target.batch_is_atomic() {
            let mut items = Vec::with_capacity(opts.items.len());
            for item in opts.items {
                let publish_record_id = item.publish_record_id;
                let mut outcome = self
                    .publish_remote_record(
                        publish_record_id,
                        PublishRemoteOptions {
                            category_display_name: item.category_display_name,
                            report_title: item.report_title,
                            generated_at: item.generated_at,
                            path_template: item.path_template,
                        },
                    )
                    .await;
                // The single path reports id 0 when it claims nothing; a
                // batch outcome names its member.
                outcome.publish_record_id = publish_record_id;
                items.push(outcome);
            }
            return PublishRemoteBatchOutcome {
                items,
                commit_sha: None,
            };
        }

        // W15 §5：remote batch 是独立 CLI 入口（publish_all 跨类目第二阶段），
        // 首次 claim 前执行一次 ① reclaim + ② sweep（顺序固定，best-effort）。
        self.run_publish_maintenance(&emitter).await;

        let deadline = remote_deadline(self.ctx.lease.publish_duration_seconds);
        let now = OffsetDateTime::now_utc();
        let owner = build_owner_id();
        let ids = opts
            .items
            .iter()
            .map(|item| item.publish_record_id)
            .collect::<Vec<_>>();
        let claim = ClaimRequest {
            owner: owner.clone(),
            now,
            lease_expires_at: lease_expires_at(
                now,
                Duration::seconds(self.ctx.lease.publish_duration_seconds as i64),
            ),
            batch_size: ids.len() as u32,
            max_attempts: self.ctx.retry.publish_max_attempts,
        };
        let claimed = match self
            .ctx
            .publish_record_repo
            .claim_local_for_remote_publish_by_ids(&claim, &ids)
            .await
        {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::error!("claim local publish records by ids failed: {error}");
                return PublishRemoteBatchOutcome {
                    commit_sha: None,
                    items: opts
                        .items
                        .into_iter()
                        .map(|item| PublishRemoteOutcome {
                            publish_record_id: item.publish_record_id,
                            status: PublishRemoteStatus::Failed {
                                error_kind: error.error_kind().to_string(),
                            },
                            commit_sha: None,
                            remote_target: None,
                            item_count: 0,
                        })
                        .collect(),
                };
            }
        };
        let claimed_by_id = claimed
            .into_iter()
            .map(|claimed| (claimed.id, claimed))
            .collect::<HashMap<_, _>>();

        let mut prepared = Vec::new();
        let mut outcomes = Vec::with_capacity(opts.items.len());
        for item in opts.items {
            let claimed = match claimed_by_id.get(&item.publish_record_id) {
                Some(claimed) => claimed,
                None => {
                    outcomes.push(PublishRemoteOutcome {
                        publish_record_id: item.publish_record_id,
                        status: PublishRemoteStatus::NothingToClaim,
                        commit_sha: None,
                        remote_target: None,
                        item_count: 0,
                    });
                    continue;
                }
            };

            let recovering = has_unverified_write(claimed);
            let claimed_candidates = claimed.unverified_candidates();
            let unsent = ReleaseContext::unsent(&claimed_candidates, recovering, false);
            if let Some(status) = self
                .refuse_target_drift(
                    claimed,
                    &owner,
                    target.as_ref(),
                    unsent,
                    "publish_remote_batch",
                    &emitter,
                )
                .await
            {
                outcomes.push(PublishRemoteOutcome {
                    publish_record_id: claimed.id,
                    status,
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                });
                continue;
            }

            // Only the losing record leaves the batch; the rest still commit.
            if let Some(status) = self
                .remote_ownership_status(
                    claimed.id,
                    &owner,
                    recovering,
                    "publish_remote_batch",
                    &emitter,
                )
                .await
            {
                outcomes.push(PublishRemoteOutcome {
                    publish_record_id: claimed.id,
                    status,
                    commit_sha: None,
                    remote_target: None,
                    item_count: 0,
                });
                continue;
            }

            let render_config = || {
                Some(RenderConfig {
                    category_display_name: item.category_display_name,
                    report_title: item.report_title,
                    generated_at: rendered_timestamp(claimed.rendered_at, item.generated_at),
                    templates: render_templates_from_ctx(&self.ctx, item.path_template.as_deref()),
                })
            };
            let (report, promote_article_ids) = match prepare_remote_report(
                report_for_delivery(&self.ctx, claimed, DeliveryTarget::Remote, render_config),
                claimed.id,
                deadline,
                &emitter,
                "publish_remote_batch",
            )
            .await
            {
                Ok(report) => report,
                Err(error) => {
                    let error_kind = self
                        .release_preparation_error(claimed.id, &owner, &error, unsent, &emitter)
                        .await;
                    outcomes.push(PublishRemoteOutcome {
                        publish_record_id: claimed.id,
                        status: PublishRemoteStatus::Failed { error_kind },
                        commit_sha: None,
                        remote_target: None,
                        item_count: 0,
                    });
                    continue;
                }
            };

            let item_count = promote_article_ids.len() as u32;
            // R7 N5: a member whose write records no blob fails before any send.
            let Some(blob) = target.remote_blob(&report) else {
                let error = no_remote_blob(&report);
                self.release_publish_error_for_record(
                    claimed.id,
                    &owner,
                    &error,
                    unsent,
                    "publish_remote_batch",
                    &emitter,
                )
                .await;
                outcomes.push(PublishRemoteOutcome {
                    publish_record_id: claimed.id,
                    status: PublishRemoteStatus::Failed {
                        error_kind: error.error_kind().to_string(),
                    },
                    commit_sha: None,
                    remote_target: None,
                    item_count,
                });
                continue;
            };
            // R4-1: each record with an unverified earlier write is checked on
            // its own (`find_published` is all-or-nothing over its input, so a
            // sibling's absence must not hide this record's landed write).
            // Found → recorded from its receipt and left out of the batch
            // write; check failed → deferred; confirmed absent → written with
            // the batch.
            if recovering {
                let recorded = recorded_path(claimed, &claimed_candidates);
                match check_earlier_write(
                    target.as_ref(),
                    &report,
                    recorded.map(|path| (path, claimed_candidates.as_slice())),
                    deadline,
                )
                .await
                {
                    Ok(Some(artifact)) => {
                        let status = self
                            .advance_published_remote(
                                claimed.id,
                                &owner,
                                promote_article_ids,
                                &artifact,
                                item_count,
                                "publish_remote_batch",
                                "earlier remote write recorded in batch",
                                OffsetDateTime::now_utc(),
                                &emitter,
                            )
                            .await;
                        outcomes.push(PublishRemoteOutcome {
                            publish_record_id: claimed.id,
                            status,
                            commit_sha: artifact.commit_sha,
                            remote_target: artifact.remote_target,
                            item_count,
                        });
                        continue;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        self.release_publish_error_for_record(
                            claimed.id,
                            &owner,
                            &error,
                            unsent,
                            "publish_remote_batch",
                            &emitter,
                        )
                        .await;
                        outcomes.push(PublishRemoteOutcome {
                            publish_record_id: claimed.id,
                            status: PublishRemoteStatus::Failed {
                                error_kind: error.error_kind().to_string(),
                            },
                            commit_sha: None,
                            remote_target: None,
                            item_count,
                        });
                        continue;
                    }
                }
                // R5-4: confirmed absent, but this batch would write elsewhere.
                if let Some(hold) = destination_changed(recorded, Some(&blob)) {
                    self.release_publish_error_for_record(
                        claimed.id,
                        &owner,
                        &hold,
                        unsent,
                        "publish_remote_batch",
                        &emitter,
                    )
                    .await;
                    outcomes.push(PublishRemoteOutcome {
                        publish_record_id: claimed.id,
                        status: PublishRemoteStatus::Failed {
                            error_kind: hold.error_kind().to_string(),
                        },
                        commit_sha: None,
                        remote_target: None,
                        item_count,
                    });
                    continue;
                }
            }
            let member = GuardMember::new(claimed, target.as_ref(), &blob);
            let holds_path = recovering
                && !claimed_candidates.is_empty()
                && recorded_path(claimed, &claimed_candidates)
                    .is_some_and(|recorded| recorded.eq_ignore_ascii_case(&blob.path));
            prepared.push(PreparedRemote {
                publish_record_id: claimed.id,
                promote_article_ids,
                item_count,
                blob,
                holds_path,
                report,
                recovering,
                claimed_candidates,
                member,
            });
        }

        // R6: members aimed at one path would make the authorisation hold
        // the later one by the earlier one on every run. The lowest id keeps
        // the path for this batch; the others are released as held by it.
        let prepared = self
            .release_batch_path_collisions(prepared, &owner, &emitter, &mut outcomes)
            .await;
        // R5-5, read-only, after every member was checked: the records this
        // batch recovered or left unverified are on record by now, so a member
        // aimed at one of their destinations is held without the target's
        // reads. A member stopped here leaves the batch (its report with it —
        // `prepared` is the batch, in order).
        let mut ready = Vec::with_capacity(prepared.len());
        for item in prepared {
            match self
                .gate_remote_write(
                    &item.member,
                    &owner,
                    item.context(false),
                    false,
                    "publish_remote_batch",
                    &emitter,
                )
                .await
            {
                Ok(()) => ready.push(item),
                Err(status) => outcomes.push(PublishRemoteOutcome {
                    publish_record_id: item.publish_record_id,
                    status,
                    commit_sha: None,
                    remote_target: None,
                    item_count: item.item_count,
                }),
            }
        }
        let prepared = ready;
        if prepared.is_empty() {
            return PublishRemoteBatchOutcome {
                items: outcomes,
                commit_sha: None,
            };
        }
        let reports = prepared
            .iter()
            .map(|item| item.report.clone())
            .collect::<Vec<_>>();
        // R6: one authorisation for the whole batch, asked before each ref
        // update.
        let guard = LeaseGuard::new(
            self.ctx.publish_record_repo.as_ref(),
            &owner,
            prepared.iter().map(|item| item.member.clone()).collect(),
            false,
        );

        let result = if Instant::now() >= deadline {
            Err(PublishError::RemoteTimeout)
        } else {
            match tokio::time::timeout_at(
                deadline,
                with_request_deadline(deadline, target.publish_many_guarded(&reports, &guard)),
            )
            .await
            {
                Ok(result) => result,
                // R2: nothing was authorised, so nothing was sent.
                Err(_) if !guard.sent() => Err(PublishError::RemoteTimeout),
                // The cancelled call may already have written.
                Err(_) => {
                    verify_after_timeout(
                        target.as_ref(),
                        &reports,
                        verify_deadline(deadline, self.ctx.lease.publish_duration_seconds),
                    )
                    .await
                }
            }
        };
        let now = OffsetDateTime::now_utc();
        let batch = match result {
            Ok(batch) if batch.artifacts.len() == prepared.len() => batch,
            Ok(batch) => {
                let error = PublishError::api(
                    502,
                    format!(
                        "publish_many returned {} artifacts for {} reports",
                        batch.artifacts.len(),
                        prepared.len()
                    ),
                );
                self.release_publish_error_for_prepared(
                    &prepared,
                    &owner,
                    &error,
                    guard.sent(),
                    &emitter,
                )
                .await;
                for item in prepared {
                    outcomes.push(PublishRemoteOutcome {
                        publish_record_id: item.publish_record_id,
                        status: PublishRemoteStatus::Failed {
                            error_kind: error.error_kind().to_string(),
                        },
                        commit_sha: None,
                        remote_target: None,
                        item_count: item.item_count,
                    });
                }
                return PublishRemoteBatchOutcome {
                    items: outcomes,
                    commit_sha: None,
                };
            }
            Err(error) => {
                let refusal = guard.refusal();
                for item in &prepared {
                    let context = item.context(guard.sent());
                    // R6: a hold or a full set found by the authorisation
                    // aborts the batch for this attempt: the member it names
                    // gets its own release, the others an unsent one.
                    let status = match &refusal {
                        Some(
                            refusal @ (GuardRefusal::HeldBy { record_id, .. }
                            | GuardRefusal::CandidatesFull { record_id }),
                        ) if *record_id == item.publish_record_id => {
                            self.release_refused_write(
                                item.publish_record_id,
                                &owner,
                                refusal,
                                &error,
                                context,
                                Some(item.blob.path.as_str()),
                                "publish_remote_batch",
                                &emitter,
                            )
                            .await
                        }
                        // A lost lease or a storage error concerns every member.
                        Some(
                            refusal @ (GuardRefusal::LeaseLost | GuardRefusal::Storage { .. }),
                        ) => {
                            self.release_refused_write(
                                item.publish_record_id,
                                &owner,
                                refusal,
                                &error,
                                context,
                                Some(item.blob.path.as_str()),
                                "publish_remote_batch",
                                &emitter,
                            )
                            .await
                        }
                        _ => {
                            self.release_publish_error_for_record(
                                item.publish_record_id,
                                &owner,
                                &error,
                                context,
                                "publish_remote_batch",
                                &emitter,
                            )
                            .await;
                            PublishRemoteStatus::Failed {
                                error_kind: error.error_kind().to_string(),
                            }
                        }
                    };
                    outcomes.push(PublishRemoteOutcome {
                        publish_record_id: item.publish_record_id,
                        status,
                        commit_sha: None,
                        remote_target: None,
                        item_count: item.item_count,
                    });
                }
                return PublishRemoteBatchOutcome {
                    items: outcomes,
                    commit_sha: None,
                };
            }
        };

        for (item, artifact) in prepared.into_iter().zip(batch.artifacts) {
            let status = self
                .advance_published_remote(
                    item.publish_record_id,
                    &owner,
                    item.promote_article_ids,
                    &artifact,
                    item.item_count,
                    "publish_remote_batch",
                    "published remotely in batch",
                    now,
                    &emitter,
                )
                .await;
            outcomes.push(PublishRemoteOutcome {
                publish_record_id: item.publish_record_id,
                status,
                commit_sha: artifact.commit_sha,
                remote_target: artifact.remote_target,
                item_count: item.item_count,
            });
        }

        PublishRemoteBatchOutcome {
            items: outcomes,
            commit_sha: batch.commit_sha,
        }
    }

    /// R6: of the members of one batch aimed at one path (ASCII letters
    /// folded, as the holder check compares), one stays in the batch — the
    /// member that already holds candidates at that path (R7 S-c), else the
    /// lowest record id; every other one is released as held by it (no
    /// write, not charged, `remote_path_conflict`), so the batch's single
    /// authorisation can never hold one member by another.
    async fn release_batch_path_collisions(
        &self,
        prepared: Vec<PreparedRemote>,
        owner: &str,
        emitter: &RunEventEmitter<'_>,
        outcomes: &mut Vec<PublishRemoteOutcome>,
    ) -> Vec<PreparedRemote> {
        // The keeper of a path: a member that already holds candidates there
        // (R7 S-c: otherwise the authorisation would hold the lower id by it
        // on every run), else the lowest id. Ranked `(holds, id)`.
        let mut keeper_by_path = HashMap::<String, (bool, i64)>::new();
        for item in &prepared {
            let rank = (!item.holds_path, item.publish_record_id);
            let keeper = keeper_by_path
                .entry(item.blob.path.to_ascii_lowercase())
                .or_insert(rank);
            *keeper = (*keeper).min(rank);
        }
        let mut kept = Vec::with_capacity(prepared.len());
        for item in prepared {
            let keeper = keeper_by_path
                .get(&item.blob.path.to_ascii_lowercase())
                .map(|(_, id)| *id)
                .filter(|keeper| *keeper != item.publish_record_id);
            let Some(keeper) = keeper else {
                kept.push(item);
                continue;
            };
            self.release_path_conflict(
                item.publish_record_id,
                owner,
                &item.blob.path,
                keeper,
                item.context(false),
                "publish_remote_batch",
                emitter,
            )
            .await;
            outcomes.push(PublishRemoteOutcome {
                publish_record_id: item.publish_record_id,
                status: PublishRemoteStatus::Failed {
                    error_kind: REMOTE_PATH_CONFLICT_KIND.to_string(),
                },
                commit_sha: None,
                remote_target: None,
                item_count: item.item_count,
            });
        }
        kept
    }

    /// R5-5, read-only (R6): before the target's reads, whether another
    /// category's record holds `member`'s destination — published there, or
    /// its write there unsettled. `Ok` = go on (the authorisation at the
    /// write decides); `Err` = the attempt ended here (released) with that
    /// status: held → no write, claim refunded, ownership kept,
    /// `remote_path_conflict`; a storage error → nothing written, released
    /// per R5-6 (`context.recovering` keeps the mark). Nothing is written by
    /// the check itself.
    async fn gate_remote_write(
        &self,
        member: &GuardMember,
        owner: &str,
        context: ReleaseContext<'_>,
        exact: bool,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) -> Result<(), PublishRemoteStatus> {
        let authorization = member.authorization();
        let repo = self.ctx.publish_record_repo.as_ref();
        let holder = if exact {
            repo.find_remote_destination_holder_exact(&authorization)
                .await
        } else {
            repo.find_remote_destination_holder(&authorization).await
        };
        match holder {
            Ok(None) => Ok(()),
            Ok(Some(holder)) => {
                self.release_path_conflict(
                    member.id,
                    owner,
                    authorization.path,
                    holder,
                    context,
                    phase,
                    emitter,
                )
                .await;
                Err(PublishRemoteStatus::Failed {
                    error_kind: REMOTE_PATH_CONFLICT_KIND.to_string(),
                })
            }
            Err(error) => {
                self.release_storage_error_before_write(
                    member.id,
                    owner,
                    &error,
                    context.recovering,
                    phase,
                    emitter,
                )
                .await;
                Err(PublishRemoteStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                })
            }
        }
    }

    /// R6: releases an attempt whose send authorisation refused (`refusal`;
    /// `error` is the [`PublishError::WriteNotConfirmed`] the target returned)
    /// and returns the member's status: held → the path-conflict release;
    /// candidates full → the charged release of A5; a lost lease or a
    /// retryable storage error → the unconfirmed write's release (deferred;
    /// owner-guarded, so a record another worker holds is left alone); a
    /// storage error that is not retryable → the same release, charged.
    #[allow(clippy::too_many_arguments)]
    async fn release_refused_write(
        &self,
        publish_record_id: i64,
        owner: &str,
        refusal: &GuardRefusal,
        error: &PublishError,
        context: ReleaseContext<'_>,
        path: Option<&str>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishRemoteStatus {
        match refusal {
            GuardRefusal::HeldBy { holder_id, .. } => {
                self.release_path_conflict(
                    publish_record_id,
                    owner,
                    path.unwrap_or_default(),
                    *holder_id,
                    context,
                    phase,
                    emitter,
                )
                .await;
                PublishRemoteStatus::Failed {
                    error_kind: REMOTE_PATH_CONFLICT_KIND.to_string(),
                }
            }
            GuardRefusal::CandidatesFull { .. } => {
                self.release_candidates_full(publish_record_id, owner, context, phase, emitter)
                    .await;
                PublishRemoteStatus::Failed {
                    error_kind: REMOTE_CANDIDATES_FULL_KIND.to_string(),
                }
            }
            GuardRefusal::LeaseLost
            | GuardRefusal::Storage {
                retryable: true, ..
            } => {
                self.release_publish_error_for_record(
                    publish_record_id,
                    owner,
                    error,
                    context,
                    phase,
                    emitter,
                )
                .await;
                PublishRemoteStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                }
            }
            GuardRefusal::Storage {
                retryable: false, ..
            } => {
                self.release_publish_error_as(
                    publish_record_id,
                    owner,
                    error,
                    context,
                    false,
                    phase,
                    emitter,
                )
                .await;
                PublishRemoteStatus::Failed {
                    error_kind: error.error_kind().to_string(),
                }
            }
        }
    }

    /// R5-6: a storage error before this attempt's write was sent. A fresh
    /// record has nothing in flight: the usual classified release. A
    /// recovering record keeps its mark: charged like any retryable failure,
    /// or `failed` if permanent, with the recovery kind persisted.
    async fn release_storage_error_before_write(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &rss_ai_news_storage::StorageError,
        recovering: bool,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let now = OffsetDateTime::now_utc();
        if !recovering {
            self.release_classified_failure(publish_record_id, owner, error, phase, now, emitter)
                .await;
            return;
        }
        let message = format!("{EARLIER_WRITE_UNVERIFIED}: {}", error.display_user());
        let mut budget_exhausted = false;
        let released = if error.is_retryable() {
            self.ctx
                .publish_record_repo
                .release_retryable_failure_keeping_mark(
                    publish_record_id,
                    owner,
                    &message,
                    REMOTE_WRITE_UNVERIFIED_KIND,
                    self.ctx.retry.publish_max_attempts,
                    None,
                    // Nothing was written: the candidates of claim are intact.
                    UnverifiedWriteUpdate::Keep,
                    now,
                )
                .await
                .map(|outcome| {
                    budget_exhausted = outcome.exhausted;
                    outcome.released
                })
        } else {
            self.ctx
                .publish_record_repo
                .release_permanent_failure(
                    publish_record_id,
                    owner,
                    &message,
                    REMOTE_WRITE_UNVERIFIED_KIND,
                    UnverifiedWriteUpdate::Keep,
                    now,
                )
                .await
        };
        if let Err(persist_err) = &released {
            tracing::warn!(
                publish_record_id,
                phase,
                ?persist_err,
                "release could not be persisted; lease recovery remains available",
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": error.error_kind(),
                    "retryable": error.is_retryable(),
                    "budget_exhausted": budget_exhausted,
                    "recovery_mark_kept": matches!(released, Ok(true)),
                })),
            )
            .await;
    }

    /// R5-5: releases a write held because record `holder` (another
    /// category, or a lower id of the same batch aimed at the same path)
    /// holds its destination `path`: no write, claim refunded, state and
    /// ownership kept. The candidate set follows the R6 decision for an
    /// unconfirmed write (`context`); a record that ends without the mark
    /// persists `remote_path_conflict`, the event says `remote_path_conflict`
    /// either way.
    #[allow(clippy::too_many_arguments)]
    async fn release_path_conflict(
        &self,
        publish_record_id: i64,
        owner: &str,
        path: &str,
        holder: i64,
        context: ReleaseContext<'_>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let now = OffsetDateTime::now_utc();
        let message = format!(
            "remote path {path} is held by publish record {holder}; \
             record {publish_record_id} keeps its snapshot and cannot send to that path"
        );
        let decision = release_decision(
            &PublishError::WriteNotConfirmed {
                reason: message.clone(),
            },
            context,
        );
        let kind = if decision.keep {
            REMOTE_WRITE_UNVERIFIED_KIND
        } else {
            REMOTE_PATH_CONFLICT_KIND
        };
        let released = self
            .ctx
            .publish_record_repo
            .release_deferred_retry(
                publish_record_id,
                owner,
                PublishState::StoredLocal,
                &message,
                kind,
                None,
                decision.update,
                now,
            )
            .await;
        if let Err(persist_err) = &released {
            tracing::warn!(
                publish_record_id,
                phase,
                ?persist_err,
                "path-conflict release could not be persisted; lease recovery remains available",
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": REMOTE_PATH_CONFLICT_KIND,
                    "path": path,
                    "holder_record_id": holder,
                    "budget_exhausted": false,
                    "attempt_refunded": matches!(released, Ok(true)),
                    "recovery_mark_kept": decision.marked() && matches!(released, Ok(true)),
                })),
            )
            .await;
    }

    /// R6 (A5): the authorisation refused because the record's candidate set
    /// is full. Nothing is sent; a charged retryable release keeps every
    /// candidate (and with them the mark), so the stage budget ends in
    /// failed-unknown (settled by a found report or by `publish-audit`,
    /// R8 D1) — no uncharged loop.
    async fn release_candidates_full(
        &self,
        publish_record_id: i64,
        owner: &str,
        context: ReleaseContext<'_>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let now = OffsetDateTime::now_utc();
        let message = format!(
            "publish record {publish_record_id} already holds the most unsettled github writes \
             it may hold; nothing sent until a recovery check settles them"
        );
        let released = self
            .ctx
            .publish_record_repo
            .release_retryable_failure_keeping_mark(
                publish_record_id,
                owner,
                &message,
                REMOTE_CANDIDATES_FULL_KIND,
                self.ctx.retry.publish_max_attempts,
                None,
                UnverifiedWriteUpdate::Keep,
                now,
            )
            .await;
        if let Err(persist_err) = &released {
            tracing::warn!(
                publish_record_id,
                phase,
                ?persist_err,
                "candidates-full release could not be persisted; lease recovery remains available",
            );
        }
        let released_row = released.as_ref().is_ok_and(|outcome| outcome.released);
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": REMOTE_CANDIDATES_FULL_KIND,
                    "budget_exhausted": released.as_ref().is_ok_and(|outcome| outcome.exhausted),
                    // The set is full, so the final-kind rule persists the mark.
                    "recovery_mark_kept": released_row && !context.claimed_candidates.is_empty(),
                })),
            )
            .await;
    }

    /// Pre-write ownership guard for a claimed `stored_local` record (P-B1);
    /// `None` = clear to send.
    async fn remote_ownership_status(
        &self,
        publish_record_id: i64,
        owner: &str,
        unverified_write: bool,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<PublishRemoteStatus> {
        match self
            .guard_snapshot_ownership(
                publish_record_id,
                owner,
                PublishState::StoredLocal,
                unverified_write,
                phase,
                emitter,
            )
            .await
        {
            OwnershipGuard::Clear => None,
            OwnershipGuard::Conflict { article_id } => {
                Some(PublishRemoteStatus::ArticleConflict { article_id })
            }
            OwnershipGuard::Failed { error_kind } => {
                Some(PublishRemoteStatus::Failed { error_kind })
            }
        }
    }

    /// Terminal advance `stored_local → published_remote` with the receipt of
    /// `artifact`, promoting the snapshot's articles; emits
    /// `publish_succeeded` (`message`) on success.
    #[allow(clippy::too_many_arguments)]
    async fn advance_published_remote(
        &self,
        publish_record_id: i64,
        owner: &str,
        promote_article_ids: Vec<i64>,
        artifact: &PublishedArtifact,
        item_count: u32,
        phase: &'static str,
        message: &str,
        now: OffsetDateTime,
        emitter: &RunEventEmitter<'_>,
    ) -> PublishRemoteStatus {
        let extras = PublishAdvanceExtras {
            local_path: None,
            remote_target: artifact.remote_target.clone(),
            commit_sha: artifact.commit_sha.clone(),
        };
        match self
            .ctx
            .publish_record_repo
            .release_terminal_advance_with_articles(
                publish_record_id,
                owner,
                PublishState::StoredLocal,
                PublishState::PublishedRemote,
                PublishTimestampField::RemotePublishedAt,
                promote_article_ids,
                extras,
                now,
            )
            .await
        {
            Ok(TerminalAdvanceOutcome {
                status: TerminalAdvanceStatus::Advanced,
            }) => {
                emitter
                    .emit(
                        "publish_succeeded",
                        "info",
                        Some("publish_record"),
                        Some(publish_record_id),
                        message,
                        Some(json!({
                            "phase": phase,
                            "commit_sha": artifact.commit_sha.as_deref(),
                            "remote_target": artifact.remote_target.as_deref(),
                            "item_count": item_count
                        })),
                    )
                    .await;
                PublishRemoteStatus::PublishedRemote
            }
            Ok(TerminalAdvanceOutcome {
                status: TerminalAdvanceStatus::PublishRecordConflict,
            }) => PublishRemoteStatus::Conflicted,
            Ok(TerminalAdvanceOutcome {
                status: TerminalAdvanceStatus::ArticleStateConflict { article_id },
            }) => PublishRemoteStatus::ArticleConflict { article_id },
            // R5-1: every caller holds a receipt, so the destination has the
            // report; only its record is missing. Left leased, the record
            // would be reclaimed and — on the last stage budget — swept to
            // `failed`, releasing articles that are already published. It is
            // deferred instead, marked for recovery: the next claim finds the
            // report with a read-only check and records the receipt without a
            // write. This holds for non-retryable storage errors too: once the
            // destination holds the report, `failed` is never the right end.
            // R6: the blob behind the receipt is already a candidate (the
            // authorisation added it, or the recovery found it there), so the
            // set is kept and that check looks where the report is even if
            // the paths change meanwhile.
            Err(error) => {
                self.release_unverified_recovery(
                    publish_record_id,
                    owner,
                    &error,
                    RECEIPT_NOT_RECORDED,
                    UnverifiedWriteUpdate::Keep,
                    phase,
                    emitter,
                )
                .await;
                PublishRemoteStatus::Failed {
                    error_kind: REMOTE_WRITE_UNVERIFIED_KIND.to_string(),
                }
            }
        }
    }

    /// Releases a record whose remote outcome is not on record, without
    /// charging the stage: state kept, claim refunded,
    /// `last_error_kind = remote_write_unverified` so the next claim starts
    /// with the read-only check. `reason` opens `last_error`:
    /// - [`EARLIER_WRITE_UNVERIFIED`] (R4-1): a retryable failure (`cause`: a
    ///   snapshot or ownership read) before the HEAD check of a record whose
    ///   earlier write is unverified — nothing written, nothing settled;
    /// - [`RECEIPT_NOT_RECORDED`] (R5-1): the destination holds the report
    ///   but persisting its receipt failed (`cause`).
    ///
    /// `unverified_write` (R6): `Keep` in both cases — the record keeps
    /// checking the candidates it holds.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn release_unverified_recovery(
        &self,
        publish_record_id: i64,
        owner: &str,
        cause: &dyn ClassifiedError,
        reason: &str,
        unverified_write: UnverifiedWriteUpdate<'_>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let now = OffsetDateTime::now_utc();
        let message = format!("{reason}: {}", cause.display_user());
        let released = self
            .ctx
            .publish_record_repo
            .release_deferred_retry(
                publish_record_id,
                owner,
                PublishState::StoredLocal,
                &message,
                REMOTE_WRITE_UNVERIFIED_KIND,
                None,
                unverified_write,
                now,
            )
            .await;
        if let Err(persist_err) = &released {
            tracing::warn!(
                publish_record_id,
                phase,
                ?persist_err,
                "deferred release could not be persisted; lease recovery remains available",
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": REMOTE_WRITE_UNVERIFIED_KIND,
                    "cause_kind": cause.error_kind(),
                    "budget_exhausted": false,
                    "attempt_refunded": matches!(released, Ok(true)),
                })),
            )
            .await;
    }

    async fn release_publish_error_for_prepared(
        &self,
        prepared: &[PreparedRemote],
        owner: &str,
        error: &PublishError,
        sent: bool,
        emitter: &RunEventEmitter<'_>,
    ) {
        for item in prepared {
            self.release_publish_error_for_record(
                item.publish_record_id,
                owner,
                error,
                item.context(sent),
                "publish_remote_batch",
                emitter,
            )
            .await;
        }
    }

    /// Releases a failed remote attempt: deferred (not charged), charged
    /// retryable, or permanent, by the error; the candidate set and the
    /// persisted kind follow [`release_decision`] (R6) — when the mark is
    /// persisted, the event says `recovery_mark_kept` next to the real
    /// `error_kind`.
    async fn release_publish_error_for_record(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &PublishError,
        context: ReleaseContext<'_>,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        self.release_publish_error_as(
            publish_record_id,
            owner,
            error,
            context,
            is_deferred_retry(error),
            phase,
            emitter,
        )
        .await;
    }

    /// [`Self::release_publish_error_for_record`] with the deferral decided
    /// by the caller (`deferred` = not charged).
    #[allow(clippy::too_many_arguments)]
    async fn release_publish_error_as(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &PublishError,
        context: ReleaseContext<'_>,
        deferred: bool,
        phase: &'static str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let now = OffsetDateTime::now_utc();
        let message = error.display_user();
        let retry_not_before = rate_limit_retry_not_before(error, now);
        let mut budget_exhausted = false;
        let decision = release_decision(error, context);
        let kind = if decision.keep {
            REMOTE_WRITE_UNVERIFIED_KIND
        } else {
            error.error_kind()
        };
        let release_result = if deferred {
            // Every caller releases a record claimed for the remote stage.
            self.ctx
                .publish_record_repo
                .release_deferred_retry(
                    publish_record_id,
                    owner,
                    PublishState::StoredLocal,
                    &message,
                    kind,
                    retry_not_before,
                    decision.update,
                    now,
                )
                .await
        } else if error.is_retryable() {
            self.ctx
                .publish_record_repo
                .release_retryable_failure_keeping_mark(
                    publish_record_id,
                    owner,
                    &message,
                    kind,
                    self.ctx.retry.publish_max_attempts,
                    retry_not_before,
                    decision.update,
                    now,
                )
                .await
                .map(|outcome| {
                    budget_exhausted = outcome.exhausted;
                    outcome.released
                })
        } else {
            self.ctx
                .publish_record_repo
                .release_permanent_failure(
                    publish_record_id,
                    owner,
                    &message,
                    kind,
                    decision.update,
                    now,
                )
                .await
        };
        // R4-7: only a deferred release that updated the row refunded the
        // claim (`Ok(false)` = the lease was lost, nothing changed).
        let attempt_refunded = deferred && matches!(release_result, Ok(true));
        // Reported only once the release that persists it was persisted.
        let mark_kept = decision.marked() && matches!(release_result, Ok(true));
        if let Err(persist_err) = release_result {
            tracing::warn!(
                publish_record_id,
                phase,
                retryable = error.is_retryable(),
                ?persist_err,
                "release failure could not be persisted; lease recovery remains available",
            );
        }
        emitter
            .emit(
                "publish_failed",
                "error",
                Some("publish_record"),
                Some(publish_record_id),
                &message,
                Some(json!({
                    "phase": phase,
                    "error_kind": error.error_kind(),
                    "budget_exhausted": budget_exhausted,
                    // R3F-B2 / S12: released without charging the stage budget.
                    "attempt_refunded": attempt_refunded,
                    // R1-P-S1: where a GitHub failure happened, as fields.
                    "operation": error.github_context().and_then(|context| context.operation),
                    "http_status": error.github_context().and_then(|context| context.http_status),
                    "request_id": error
                        .github_context()
                        .and_then(|context| context.request_id.as_deref()),
                    "retry_not_before": retry_not_before.map(|at| at.to_string()),
                    // R5-4: a recovery held on a changed destination.
                    "recorded_path": error.destination_change().map(|(recorded, _)| recorded),
                    "current_path": error.destination_change().and_then(|(_, current)| current),
                    // R5-6: the persisted kind stayed the recovery kind.
                    "recovery_mark_kept": mark_kept,
                })),
            )
            .await;
    }

    /// Releases a failed preparation and returns the `error_kind` it was
    /// released with. With an unverified write (R4-1, `context.recovering`)
    /// a retryable failure is deferred under `remote_write_unverified`
    /// (nothing written, nothing settled); a permanent report error is
    /// released as usual.
    async fn release_preparation_error(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &RemotePreparationError,
        context: ReleaseContext<'_>,
        emitter: &RunEventEmitter<'_>,
    ) -> String {
        match error {
            RemotePreparationError::Report(ReportError::FrozenEvidence(message)) => {
                self.release_evidence_refusal(
                    publish_record_id,
                    owner,
                    PublishState::StoredLocal,
                    message,
                    context.recovering,
                    emitter,
                )
                .await;
                "frozen_publish_evidence".to_string()
            }
            RemotePreparationError::Report(error) if context.recovering && error.is_retryable() => {
                self.release_unverified_recovery(
                    publish_record_id,
                    owner,
                    error,
                    EARLIER_WRITE_UNVERIFIED,
                    UnverifiedWriteUpdate::Keep,
                    "publish_remote.prepare",
                    emitter,
                )
                .await;
                REMOTE_WRITE_UNVERIFIED_KIND.to_string()
            }
            RemotePreparationError::Report(error) => {
                self.release_report_error(publish_record_id, owner, error, emitter)
                    .await;
                error.error_kind().to_string()
            }
            RemotePreparationError::Timeout => {
                let error = if context.recovering {
                    PublishError::EarlierWriteUnverified {
                        verification: Box::new(PublishError::RemoteTimeout),
                    }
                } else {
                    PublishError::RemoteTimeout
                };
                self.release_publish_error_for_record(
                    publish_record_id,
                    owner,
                    &error,
                    context,
                    "publish_remote.prepare",
                    emitter,
                )
                .await;
                error.error_kind().to_string()
            }
        }
    }

    async fn release_report_error(
        &self,
        publish_record_id: i64,
        owner: &str,
        error: &ReportError,
        emitter: &RunEventEmitter<'_>,
    ) {
        // A snapshot read that failed transiently stays `stored_local`.
        self.release_classified_failure(
            publish_record_id,
            owner,
            error,
            "publish_remote",
            OffsetDateTime::now_utc(),
            emitter,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_deadline_reserves_subsecond_release_time() {
        let before = Instant::now();
        let deadline = remote_deadline(1);
        let after = Instant::now();
        let budget = StdDuration::from_millis(800);
        assert!(deadline >= before + budget);
        assert!(deadline <= after + budget);
        assert!(remote_deadline(0) <= Instant::now());
    }

    /// The storage SQL spells the recovery mark out; it must be the kind the
    /// publish crate classifies (R6).
    #[test]
    fn storage_mark_kind_is_the_publish_recovery_kind() {
        assert_eq!(
            rss_ai_news_storage::UNVERIFIED_WRITE_MARK_KIND,
            REMOTE_WRITE_UNVERIFIED_KIND
        );
    }

    /// R6 release table (+ A5): Clear only when nothing was sent and C0 is
    /// empty; Remove(B) only for the single-report path's one authorised PUT
    /// that was refused outright, with B not in C0; a batch never removes;
    /// everything else that was sent keeps. `(error, C0, sent, single)` →
    /// `(update, mark kind persisted, candidates remain)`.
    #[test]
    fn release_decision_follows_the_r6_table() {
        #[derive(Debug, PartialEq, Clone, Copy)]
        enum Expect {
            Clear,
            Keep,
            Remove,
        }
        let written = RemoteBlob {
            path: "reports/ai.md".to_string(),
            blob_sha: "b".to_string(),
        };
        let none: Vec<String> = Vec::new();
        let earlier_a = vec!["a".to_string()];
        let holds_b = vec!["a".to_string(), "b".to_string()];
        let unverified = || PublishError::RemoteWriteUnverified {
            write: Box::new(PublishError::RemoteTimeout),
            verification: Box::new(PublishError::RemoteTimeout),
        };
        let earlier = || PublishError::EarlierWriteUnverified {
            verification: Box::new(PublishError::RemoteTimeout),
        };
        let conflict = || PublishError::api(409, "conflict");
        let auth = || PublishError::auth("bad credentials");
        let server = || PublishError::api(503, "unavailable");
        let unconfirmed = || PublishError::WriteNotConfirmed {
            reason: "taken over".to_string(),
        };
        type Case<'a> = (PublishError, &'a [String], bool, bool, (Expect, bool, bool));
        let cases: Vec<Case<'_>> = vec![
            // Not sent: C0 decides.
            (server(), &none, false, true, (Expect::Clear, false, false)),
            (
                unconfirmed(),
                &none,
                false,
                false,
                (Expect::Clear, false, false),
            ),
            (
                PublishError::RemoteTimeout,
                &none,
                false,
                true,
                (Expect::Clear, false, false),
            ),
            (
                server(),
                &earlier_a,
                false,
                true,
                (Expect::Keep, true, true),
            ),
            (
                earlier(),
                &earlier_a,
                false,
                false,
                (Expect::Keep, true, true),
            ),
            // A legacy recovering record without candidates keeps the mark kind.
            (earlier(), &none, false, true, (Expect::Clear, true, false)),
            // Single, sent, refused outright, B not in C0: Remove.
            (
                conflict(),
                &none,
                true,
                true,
                (Expect::Remove, false, false),
            ),
            (auth(), &none, true, true, (Expect::Remove, false, false)),
            (
                conflict(),
                &earlier_a,
                true,
                true,
                (Expect::Remove, true, true),
            ),
            // B in C0: an earlier request with B may still land.
            (conflict(), &holds_b, true, true, (Expect::Keep, true, true)),
            // A batch never removes.
            (conflict(), &none, true, false, (Expect::Keep, true, true)),
            (
                conflict(),
                &earlier_a,
                true,
                false,
                (Expect::Keep, true, true),
            ),
            // Sent and ambiguous: Keep.
            (server(), &none, true, true, (Expect::Keep, true, true)),
            (
                PublishError::RemoteTimeout,
                &none,
                true,
                true,
                (Expect::Keep, true, true),
            ),
            (unverified(), &none, true, true, (Expect::Keep, true, true)),
            (
                unverified(),
                &earlier_a,
                true,
                false,
                (Expect::Keep, true, true),
            ),
        ];
        for (error, claimed, sent, single, expect) in cases {
            let decision = release_decision(
                &error,
                ReleaseContext {
                    written: Some(&written),
                    claimed_candidates: claimed,
                    recovering: !claimed.is_empty()
                        || matches!(error, PublishError::EarlierWriteUnverified { .. }),
                    sent,
                    authorized_once: sent,
                    single,
                },
            );
            let got = match decision.update {
                UnverifiedWriteUpdate::Clear => Expect::Clear,
                UnverifiedWriteUpdate::Keep => Expect::Keep,
                UnverifiedWriteUpdate::Remove(blob) => {
                    assert_eq!(blob, "b");
                    Expect::Remove
                }
            };
            assert_eq!(
                (got, decision.marked(), decision.remains),
                expect,
                "{error:?} C0={claimed:?} sent={sent} single={single}"
            );
        }
        // R7 S-d: a single-report attempt that was authorised twice may have
        // sent B twice; a refusal of the last request proves nothing about
        // the first, so B stays.
        let twice = release_decision(
            &conflict(),
            ReleaseContext {
                written: Some(&written),
                claimed_candidates: &none,
                recovering: false,
                sent: true,
                authorized_once: false,
                single: true,
            },
        );
        assert_eq!(twice.update, UnverifiedWriteUpdate::Keep);
        assert!(twice.marked() && twice.remains);
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use rss_ai_news_storage::*;

    struct NoopEvents;
    #[async_trait::async_trait]
    impl RunEventRepository for NoopEvents {
        async fn insert(&self, _: &NewRunEvent) -> Result<i64, StorageError> {
            Ok(1)
        }
    }
    #[tokio::test]
    async fn preparation_ready_after_deadline_is_rejected() {
        let deadline = Instant::now() + StdDuration::from_millis(20);
        // One poll may finish synchronous report preparation after its deadline.
        let delivery = async {
            while Instant::now() < deadline {
                std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            }
            Ok((
                RenderedReport {
                    publish_record_id: 1,
                    category_key: "ai".into(),
                    report_date: "2026-09-10".into(),
                    relative_path: "report.md".into(),
                    markdown_content: String::new(),
                },
                Vec::new(),
            ))
        };
        let result = prepare_remote_report(
            delivery,
            1,
            deadline,
            &RunEventEmitter {
                run_id: "test",
                stage: "publish",
                repo: &NoopEvents,
            },
            "remote",
        )
        .await;
        assert!(
            matches!(result, Err(RemotePreparationError::Timeout)),
            "a ready future must not escape an elapsed preparation budget"
        );
    }
}
