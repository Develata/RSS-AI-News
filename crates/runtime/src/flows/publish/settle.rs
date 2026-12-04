//! B1 settle (R6 / R7 / R8, ADR 0012 §3): before a category's selection,
//! look for the reports of the category's unsettled writes — failed-unknown
//! records (`failed` with the recovery mark) and marked `stored_local`
//! records whose lease expired (R8 P4) — whose report may or may not have
//! reached the destination. They keep their snapshot's articles out of
//! selection until decided. The settle decides **found only** (R8 D1, as
//! worded by R9 E3):
//! - a record with a recorded write (path P and candidates C) is found when
//!   P at the destination's head is a regular file whose blob is in C, or
//!   when any of the first [`HISTORY_LIMIT`] commits that touched P since
//!   the first authorisation of C shows one → `published_remote` with that
//!   commit's receipt, the articles still `ready_for_publish` promoted. The
//!   commit a receipt names is always checked by [`candidate_at`] (R9 Q3:
//!   the Trees entry, a regular file, never a symlink);
//! - no match: a failed-unknown record stays as it is, holds its articles
//!   and is reported `operator_required` (only `publish-audit` decides it;
//!   when more commits touched P than were read, the operator can name the
//!   commit with `--found <ID> --commit <SHA>`); a `stored_local` record is
//!   left to its remote stage or the operator; both are touched so the next
//!   run tries the others first;
//! - an error or the deadline leaves the record as it is (touched); a rate
//!   limit stops the settle of that target for the rest of the top-level
//!   run, in every category (R8 P9), and persists its reset (S-b);
//! - a legacy record (no recorded write; R7 L1 / L2): never looked up —
//!   reported `operator_required`, every in-scope one (R8 P10).
//!
//! The records covered are those whose snapshot holds an article this run's
//! selection window could pick (R7 N4), whatever their report date.
//! Read-only towards the destination. A settle failure never fails the
//! category's publish: it is logged, reported as an event, and selection
//! goes on.

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{
    PublishError, PublishTarget, PublishedArtifact, RemotePathState, with_request_deadline,
};
use rss_ai_news_report::render_relative_path;
use rss_ai_news_storage::{PublishAdvanceExtras, SettleCandidate, SettleScope};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::PublishFlow;
use super::freeze::published_since;
use super::remote::rate_limit_retry_not_before;
use crate::events::RunEventEmitter;

/// Most unsettled writes one category looks up per run (A4).
const SETTLE_LIMIT: u32 = 10;
/// Most other-destination records one settle reports per run.
const REPORT_LIMIT: u32 = 50;
/// R8 P10: legacy records are reported a page at a time, at most
/// [`LEGACY_REPORT_CAP`] per settle; the rest are counted in one event.
const LEGACY_PAGE: u32 = 50;
const LEGACY_REPORT_CAP: usize = 500;
/// R8 D1: most commits of a recorded path read for a candidate. More
/// commits since the first authorisation leave the record to an operator.
pub(super) const HISTORY_LIMIT: u32 = 10;
/// R8 D1: the history is read from this long before the first
/// authorisation: our clock against GitHub's commit dates, and what the
/// List-commits `since` filter compares is not documented.
pub(super) const HISTORY_MARGIN: Duration = Duration::days(1);
/// The outcome of a record only an operator settles.
pub(super) const OPERATOR_REQUIRED: &str = "operator_required";
/// Without a known reset, how long a rate-limited target is left alone.
const DEFAULT_COOLDOWN: Duration = Duration::minutes(1);

/// What one lookup found.
pub(super) enum Lookup {
    /// A candidate at the path: at the head, or in a commit of its history.
    Found {
        receipt: PublishedArtifact,
        /// `None` = at the head; `Some(commit)` = only in the history.
        in_history: Option<String>,
    },
    /// No candidate at the head nor in the commits read; `truncated` = more
    /// commits than [`HISTORY_LIMIT`] touched the path.
    NotFound { head: String, truncated: bool },
}

/// A candidate blob of a recorded write, at the commit a receipt names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CandidateAt {
    pub commit: String,
    pub blob_sha: String,
}

/// R9 Q3: the one check of a commit a receipt is to name, for the settle
/// and for `publish-audit --found` alike: the git tree entry at `path` at
/// `commit` (Trees API: the mode, never a symlink's target) is a regular
/// file (`100644` / `100755`) whose blob is one of `candidates`. Returns
/// what the path holds and, when it passes, the candidate. Read-only.
pub(super) async fn candidate_at(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    commit: &str,
) -> Result<(RemotePathState, Option<CandidateAt>), PublishError> {
    let state = target.inspect_remote_path(path, commit).await?;
    let hit = state
        .file_blob()
        .filter(|blob| candidates.iter().any(|candidate| candidate == blob))
        .map(|blob| CandidateAt {
            commit: commit.to_string(),
            blob_sha: blob.to_string(),
        });
    Ok((state, hit))
}

/// [`candidate_at`] behind one Contents read: a commit whose Contents blob
/// at `path` is no candidate cannot pass the Trees check (a regular file's
/// blob is its Contents blob), so only a Contents match is walked. Contents
/// answers a symlink with its target's blob: the Trees check decides.
/// R21-3 (Z5): the copyable `publish-audit` listing of category `key`, with
/// the key as `--category='<key>'` (`shell_word`): one word, which clap reads
/// as the option's value even when the key begins with `-`. Keys never hold
/// a control character (config validation rejects them, T2); for one that
/// did, the listing of every category is given instead, never a value.
fn audit_command(key: &str) -> String {
    match super::store_local::shell_word(key) {
        Some(word) => format!("rss-ai-news --category={word} publish-audit"),
        None => "rss-ai-news publish-audit".to_string(),
    }
}

async fn located_at(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    commit: &str,
) -> Result<Option<CandidateAt>, PublishError> {
    let listed = target.remote_blob_at(path, commit).await?;
    if !listed.is_some_and(|blob| candidates.contains(&blob)) {
        return Ok(None);
    }
    Ok(candidate_at(target, path, candidates, commit).await?.1)
}

/// R8 D1 / R9 E3: the first of the commits reachable from `head` that
/// touched `path` since `since` (at most [`HISTORY_LIMIT`] read; `head`
/// itself skipped) at which a candidate passes [`candidate_at`]; with
/// `truncated` = more commits touched the path than were read. Read-only.
pub(super) async fn candidate_in_history(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    head: &str,
    since: Option<OffsetDateTime>,
) -> Result<(Option<CandidateAt>, bool), PublishError> {
    let history = target
        .path_history(path, head, since, HISTORY_LIMIT)
        .await?;
    for commit in &history.commits {
        if commit.sha == head {
            continue;
        }
        if let Some(hit) = located_at(target, path, candidates, &commit.sha).await? {
            return Ok((Some(hit), history.truncated));
        }
    }
    Ok((None, history.truncated))
}

/// R8 D1 / R9 E3: one of `candidates` at `head`, or else in
/// [`candidate_in_history`]. Read-only.
pub(super) async fn locate_candidate(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    head: &str,
    since: Option<OffsetDateTime>,
) -> Result<(Option<CandidateAt>, bool), PublishError> {
    if candidates.is_empty() {
        return Ok((None, false));
    }
    if let Some(hit) = located_at(target, path, candidates, head).await? {
        return Ok((Some(hit), false));
    }
    candidate_in_history(target, path, candidates, head, since).await
}

/// R8 D1: looks for one of `candidates` at `path` — first at the head of
/// `target`, then in the commits reachable from it that touched `path` since
/// `since` ([`locate_candidate`]). Read-only.
pub(super) async fn find_candidate(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    since: Option<OffsetDateTime>,
) -> Result<Lookup, PublishError> {
    let head = target.head_commit().await?;
    match locate_candidate(target, path, candidates, &head, since).await? {
        (Some(hit), _) => Ok(Lookup::Found {
            receipt: PublishedArtifact {
                local_path: None,
                commit_sha: Some(hit.commit.clone()),
                remote_target: target.receipt_target(path),
            },
            in_history: (hit.commit != head).then_some(hit.commit),
        }),
        (None, truncated) => Ok(Lookup::NotFound { head, truncated }),
    }
}

impl PublishFlow {
    /// B1: settles up to [`SETTLE_LIMIT`] in-scope unsettled writes of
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
        self.report_legacy(&scope, path_template, emitter).await;
        self.report_skipped(&scope, &identity, emitter).await;

        let repo = &self.ctx.publish_record_repo;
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
        let mut stopped = self
            .settle_cooldown(&identity, now)
            .map(|until| format!("the target is rate limited until {until}"));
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
            if let Some(until) = self
                .settle_one(target.as_ref(), record, deadline, emitter)
                .await
            {
                // S-b / R8 P9: GitHub asked this client to stop; no more
                // lookups against it in this run, in any category.
                self.extend_settle_cooldown(&identity, until);
                stopped = Some("settle stopped by a rate limit of the target".to_string());
            }
        }
    }

    /// R7 L2 / R8 P10: reports every in-scope legacy record
    /// `operator_required`, a page at a time, at most [`LEGACY_REPORT_CAP`];
    /// the rest are counted in one more event.
    async fn report_legacy(
        &self,
        scope: &SettleScope<'_>,
        path_template: &str,
        emitter: &RunEventEmitter<'_>,
    ) {
        let repo = &self.ctx.publish_record_repo;
        let mut after = 0;
        let mut reported = 0;
        loop {
            let page = match repo.list_settle_legacy(scope, after, LEGACY_PAGE).await {
                Ok(page) => page,
                Err(error) => {
                    tracing::warn!(
                        category_key = scope.category_key,
                        ?error,
                        "listing legacy failed-unknown records failed"
                    );
                    return;
                }
            };
            for record in &page {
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
                         confirm with `{audit}` \
                         and `publish-audit --found {id}` or `--absent {id}`{path_note}",
                        audit = audit_command(scope.category_key),
                        id = record.id
                    ),
                    None,
                    current_path.as_deref(),
                )
                .await;
                after = record.id;
                reported += 1;
            }
            if page.len() < LEGACY_PAGE as usize {
                return;
            }
            if reported >= LEGACY_REPORT_CAP {
                break;
            }
        }
        let rest = repo.count_settle_legacy(scope, after).await;
        let (count, reason) = match rest {
            Ok(0) => return,
            Ok(count) => (
                Some(count),
                format!(
                    "{count} more legacy records hold articles and were not reported in this run; \
                 list them with `{}`",
                    audit_command(scope.category_key)
                ),
            ),
            Err(error) => (
                None,
                format!(
                    "more legacy records may hold articles (not counted: {}); list them with \
                 `{}`",
                    error.display_user(),
                    audit_command(scope.category_key)
                ),
            ),
        };
        emitter
            .emit(
                "publish_settle",
                "warn",
                None,
                None,
                &format!("failed-unknown record settle: {OPERATOR_REQUIRED} (not reported)"),
                Some(json!({
                    "phase": "settle",
                    "category": scope.category_key,
                    "outcome": OPERATOR_REQUIRED,
                    "not_reported": count,
                    "reason": reason,
                })),
            )
            .await;
    }

    /// Records of another destination: this target cannot settle them; they
    /// keep their articles until an operator decides (A4). Reported, not
    /// touched.
    async fn report_skipped(
        &self,
        scope: &SettleScope<'_>,
        identity: &str,
        emitter: &RunEventEmitter<'_>,
    ) {
        match self
            .ctx
            .publish_record_repo
            .list_settle_skipped(scope, REPORT_LIMIT)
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
                    self.emit_settle(emitter, record, "skipped", reason, None, None)
                        .await;
                }
            }
            Err(error) => tracing::warn!(
                category_key = scope.category_key,
                ?error,
                "listing failed-unknown records of other destinations failed"
            ),
        }
    }

    /// Looks one unsettled write up; `Some(until)` = the lookup met a rate
    /// limit (the settle of this target stops until then).
    async fn settle_one(
        &self,
        target: &dyn PublishTarget,
        record: &SettleCandidate,
        deadline: Instant,
        emitter: &RunEventEmitter<'_>,
    ) -> Option<OffsetDateTime> {
        let candidates = record.unverified_candidates();
        let path = record.unverified_write_path.clone().unwrap_or_default();
        let since = record
            .unverified_write_authorized_at
            .map(|first| first - HISTORY_MARGIN);
        let lookup = match tokio::time::timeout_at(
            deadline,
            with_request_deadline(deadline, find_candidate(target, &path, &candidates, since)),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(PublishError::RemoteTimeout),
        };
        let now = OffsetDateTime::now_utc();
        let repo = &self.ctx.publish_record_repo;
        let stored_local = record.state == "stored_local";
        let mut retry_not_before = None;
        let mut rate_limited = None;
        let (outcome, reason, receipt) = match lookup {
            Ok(Lookup::Found {
                receipt,
                in_history,
            }) => {
                let extras = PublishAdvanceExtras {
                    local_path: None,
                    remote_target: receipt.remote_target.clone(),
                    commit_sha: receipt.commit_sha.clone(),
                };
                let at = match &in_history {
                    None => format!("report found at {path}"),
                    Some(commit) => format!(
                        "report found at {path} in commit {commit} (the file was changed since)"
                    ),
                };
                match repo
                    .settle_found(record.id, &record.category_key, &extras, now)
                    .await
                {
                    Ok(true) => ("found", at, Some(receipt)),
                    Ok(false) => (
                        "skipped",
                        "the record is no longer an unsettled write".to_string(),
                        None,
                    ),
                    Err(error) => (
                        "unsettled",
                        format!("found, but not recorded: {}", error.display_user()),
                        None,
                    ),
                }
            }
            Ok(Lookup::NotFound { head, truncated }) => {
                let history = if truncated {
                    format!(
                        "more than {HISTORY_LIMIT} commits touched it since the first \
                         authorisation, the older ones were not read (name the commit with \
                         `publish-audit --found {id} --commit <SHA>`)",
                        id = record.id
                    )
                } else {
                    "nor in its commits since the first authorisation".to_string()
                };
                if stored_local {
                    // R8 P4: read-only; the record's own remote stage (or an
                    // operator) decides, the settle never releases it.
                    (
                        "unsettled",
                        format!(
                            "no candidate at {path} at head {head}, {history}; a stored_local \
                             record is left to its remote stage or `publish-audit`"
                        ),
                        None,
                    )
                } else {
                    // R8 D1: absent is an operator's call.
                    (
                        OPERATOR_REQUIRED,
                        format!(
                            "no candidate at {path} at head {head}, {history}; confirm with \
                             `{audit}` and `publish-audit --found {id}` or `--absent {id}`",
                            audit = audit_command(&record.category_key),
                            id = record.id
                        ),
                        None,
                    )
                }
            }
            Err(error) => {
                if error.rate_limit_reset().is_some() {
                    retry_not_before = rate_limit_retry_not_before(&error, now);
                    rate_limited = Some(retry_not_before.unwrap_or(now + DEFAULT_COOLDOWN));
                }
                ("unsettled", error.display_user(), None)
            }
        };
        if matches!(outcome, "unsettled" | OPERATOR_REQUIRED)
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

    /// R8 P9: when the settle of `identity` may look again, if it is rate
    /// limited at `now`.
    pub(super) fn settle_cooldown(
        &self,
        identity: &str,
        now: OffsetDateTime,
    ) -> Option<OffsetDateTime> {
        self.settle_cooldowns
            .lock()
            .ok()?
            .get(identity)
            .copied()
            .filter(|until| *until > now)
    }

    /// R8 P9: no lookup against `identity` before `until`, for the rest of
    /// this flow (one top-level run); a later wait is never shortened.
    fn extend_settle_cooldown(&self, identity: &str, until: OffsetDateTime) {
        match self.settle_cooldowns.lock() {
            Ok(mut cooldowns) => {
                let entry = cooldowns.entry(identity.to_string()).or_insert(until);
                if *entry < until {
                    *entry = until;
                }
            }
            Err(error) => tracing::warn!(%error, "settle cooldown not recorded"),
        }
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
                    "state": record.state,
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

    /// R21-3 (Z5, Z8): the whole `publish-audit` command, as `/bin/sh` reads
    /// it, is three words, the second `--category=<key>` for a key with a
    /// leading `-`, `'`, `$`, a space or non-ASCII; no value at all for a key
    /// with a control character (which configuration rejects, T2).
    #[test]
    fn the_audit_command_reads_back_as_three_words() {
        for key in ["ai", "-x'y", "L'équipe $5", "'123'"] {
            let command = audit_command(key);
            assert!(command.starts_with("rss-ai-news --category='"), "{command}");
            #[cfg(unix)]
            {
                let printed = std::process::Command::new("/bin/sh")
                    .arg("-c")
                    .arg(format!("set -- {command}; printf '%s|' \"$#\" \"$@\""))
                    .output()
                    .unwrap();
                assert!(printed.status.success(), "{command}");
                assert_eq!(
                    String::from_utf8(printed.stdout).unwrap(),
                    format!("3|rss-ai-news|--category={key}|publish-audit|"),
                    "{command}"
                );
            }
        }
        assert_eq!(audit_command("a\tb"), "rss-ai-news publish-audit");
    }
}
