//! R7 L3 / R8: `publish-audit`, an operator's view of the unsettled writes
//! and the confirmation of their outcome.
//!
//! An unsettled write — a failed-unknown record (`failed` + the recovery
//! mark), or a marked `stored_local` record whose lease expired (R8 P4) —
//! holds its snapshot's articles until its report is known to be at a
//! destination or known not to be. The settle confirms only reports it
//! finds (R8 D1); everything else is decided here:
//! - [`PublishFlow::audit`] lists them with read-only evidence, every read
//!   of one invocation pinned to one head commit and labelled with its path
//!   and commit (R8 P6);
//! - [`PublishFlow::audit_prepare`] checks an operator's `--found` or
//!   `--absent` and gathers the evidence; nothing is written, so the caller
//!   shows the evidence first; [`PublishFlow::audit_commit`] then records
//!   it:
//!   - `--found` on a record with candidates (R9 E2 / Q2 / Q3): bound to
//!     its recorded destination and path P; the commit the receipt names —
//!     the pinned head, else the first of the path's history commits that
//!     shows a candidate, or the commit the operator names with `--commit`
//!     — passes the one check of the settle (`candidate_at`: the Trees
//!     entry is a regular file whose blob is a candidate);
//!   - `--found` on a legacy record: a regular file at the path at the
//!     pinned commit (or `--commit`), possibly at another repository or
//!     branch (`--target`, R8 P5);
//!   - then the holder check of that destination under its lock and
//!     `published_remote` with that receipt;
//!   - `--absent`: the earlier write ruled out, the articles released (a
//!     `stored_local` record becomes `failed`, never sent again).
//!
//! A manual `--path` must be canonical (R9 Q2: no empty, `.` or `..`
//! segment, no leading or trailing `/`); it is checked, like every other
//! argument, before anything is read. With an explicit category, a record
//! of another category is refused, in the final SQL guard too. The final
//! guard also compares the row version the evidence was gathered at (R9
//! Q1): a claim, send or release since refuses the decision as stale. The
//! decision's evidence is kept as `last_error` in the same statement as the
//! state change (R9 Q10).

use std::collections::HashMap;
use std::sync::Arc;

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{
    PublishError, PublishTarget, RemoteCommit, RemoteEntry, is_canonical_remote_path,
    with_request_deadline,
};
use rss_ai_news_report::render_relative_path;
use rss_ai_news_storage::{
    AbsentConfirmation, ConfirmFoundOutcome, FailedUnknownRecord, PublishAdvanceExtras,
    SettleConfirmation, WriteAuthorization,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::PublishFlow;
use super::remote::remote_deadline;
use super::settle::{
    HISTORY_LIMIT, HISTORY_MARGIN, candidate_at, candidate_in_history, locate_candidate,
};
use crate::RuntimeError;
use crate::events::RunEventEmitter;

/// What `publish-audit` shows for one unsettled write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub id: i64,
    pub category_key: String,
    pub report_date: String,
    /// `failed` (failed-unknown) or `stored_local` (R8 P4).
    pub state: String,
    pub last_error: Option<String>,
    /// The destination identity the record was initialised for.
    pub remote_target: Option<String>,
    /// The recorded write's path; `None` = a legacy record.
    pub recorded_path: Option<String>,
    pub candidates: Vec<String>,
    /// When the first candidate of the set was authorised.
    pub authorized_at: Option<OffsetDateTime>,
    /// The final path the report has under the current configuration.
    pub current_path: Option<String>,
    pub evidence: AuditEvidence,
}

impl AuditRecord {
    pub fn is_legacy(&self) -> bool {
        self.recorded_path.is_none()
    }
}

/// Read-only evidence from the destination; every lookup that failed is
/// named in `errors` (an audit never fails on them).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditEvidence {
    /// The commit every read of the configured destination was pinned to
    /// (its head when the audit started).
    pub head_commit: Option<String>,
    /// What each path holds, labelled.
    pub paths: Vec<PathEvidence>,
    /// A record with candidates: where one was seen — at the recorded path
    /// at the pinned commit, or in that path's history since the first
    /// authorisation. `None` = not seen, not looked for, or (with
    /// `candidate_unknown`) could not be checked.
    pub candidate_seen: Option<CandidateSighting>,
    /// R9 Q10 / R10-4: a record with candidates whose candidate lookup did
    /// not complete — it failed, or it never ran because the head or the
    /// target could not be read (the reason is in `errors`): not seen is not
    /// known. It starts `true` for such a record and becomes `false` only
    /// once the lookup completed.
    pub candidate_unknown: bool,
    pub errors: Vec<String>,
}

/// What one path holds at one commit of one destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEvidence {
    /// `current` (the path the report renders to now), `recorded` (the
    /// recorded write's path) or `confirm` (the path a `--found` records).
    pub role: &'static str,
    /// The destination identity read (`owner/repo:branch`).
    pub destination: String,
    pub path: String,
    pub commit: String,
    /// What the path holds; `None` = it could not be read (R9 Q10: not
    /// checked, never shown as absent; the error is in the evidence's
    /// `errors`).
    pub entry: Option<RemoteEntry>,
    /// A record with candidates whose path was read: whether the file
    /// there is one of them.
    pub candidate: Option<bool>,
    /// Commits reachable from `commit` that touched `path` since
    /// `history_since`, at most ten (`HISTORY_LIMIT`); `history_truncated` =
    /// more did.
    pub history: Vec<RemoteCommit>,
    pub history_truncated: bool,
    pub history_since: Option<OffsetDateTime>,
}

/// Where a candidate blob of a record was seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateSighting {
    pub path: String,
    pub commit: String,
    pub blob_sha: String,
    /// At the pinned commit itself (not only in the history).
    pub at_head: bool,
}

/// Why an operator's confirmation was refused; nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditRefusal {
    /// No unsettled write has this id.
    NotFailedUnknown { id: i64 },
    /// R8 P6: the record is of another category than the one asked for.
    OtherCategory {
        id: i64,
        category_key: String,
        requested: String,
    },
    /// No remote target is configured, or it is not the record's.
    NoDestination { reason: String },
    /// R8 P5: `--target` confirms legacy records only.
    TargetForLegacyOnly { id: i64 },
    /// R9 Q2: a manual `--path` with an empty, `.` or `..` segment, or a
    /// leading or trailing `/`.
    BadPath { path: String },
    /// R9 Q2: a record with candidates is confirmed at its recorded path
    /// only.
    NotTheRecordedPath { path: String, recorded: String },
    /// R9 Q1: the record changed (a claim, a send authorisation, a release)
    /// after the evidence was gathered.
    Stale { id: i64 },
    /// R8 P5: `--target` is not `owner/repo:branch` (or the configured
    /// target cannot reach another destination).
    BadTarget { identity: String },
    /// `--commit` is not a 40-digit lowercase hex commit id.
    BadCommit { commit: String },
    /// `--found`: no regular file at the path at the commit.
    NoFile {
        path: String,
        commit: String,
        reason: String,
    },
    /// R8 P6: `--found` on a record with candidates: the file at the path is
    /// none of them, and none was there in the path's history.
    NotACandidate {
        path: String,
        commit: String,
        blob_sha: String,
    },
    /// `--found`: another record holds that destination.
    HeldBy { path: String, holder_id: i64 },
}

impl AuditRefusal {
    pub fn describe(&self) -> String {
        match self {
            Self::NotFailedUnknown { id } => format!(
                "publish record {id} is not an unsettled write (failed-unknown, or stored_local \
                 with an expired lease): nothing to confirm"
            ),
            Self::OtherCategory {
                id,
                category_key,
                requested,
            } => format!(
                "publish record {id} is of category {category_key}, not {requested}; nothing was \
                 written"
            ),
            Self::NoDestination { reason } => reason.clone(),
            Self::TargetForLegacyOnly { id } => format!(
                "publish record {id} has a recorded write; --target confirms legacy records only \
                 (its report is looked for at its recorded destination)"
            ),
            Self::BadPath { path } => format!(
                "--path {path}: not a canonical repository path (an empty, `.` or `..` segment, \
                 or a leading or trailing `/`); nothing was read or written"
            ),
            Self::NotTheRecordedPath { path, recorded } => format!(
                "--path {path}: the record's write was to {recorded}; a record with a recorded \
                 write is confirmed at that path only (omit --path); nothing was written"
            ),
            Self::Stale { id } => format!(
                "publish record {id} changed after its evidence was gathered (claimed, sent or \
                 released since); nothing was written: re-run the command to see the current \
                 evidence"
            ),
            Self::BadTarget { identity } => format!(
                "--target {identity}: not a destination of the configured target \
                 (owner/repo:branch)"
            ),
            Self::BadCommit { commit } => {
                format!("--commit {commit}: not a 40-digit lowercase hex commit id")
            }
            Self::NoFile {
                path,
                commit,
                reason,
            } => format!(
                "no regular file to record at {path} at commit {commit}: {reason}; nothing was \
                 written"
            ),
            Self::NotACandidate {
                path,
                commit,
                blob_sha,
            } => format!(
                "the file at {path} at commit {commit} (blob {blob_sha}) is none of the record's \
                 candidates, and no candidate was found in the path's history; nothing was \
                 written"
            ),
            Self::HeldBy { path, holder_id } => format!(
                "{path} is held by publish record {holder_id}; nothing was written (settle that \
                 record first, or confirm another path with --path)"
            ),
        }
    }
}

/// An operator's request: `--found` (with an optional path, destination
/// and commit) or `--absent`, for record `id`, of `category_key` when one
/// was named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditRequest<'a> {
    pub id: i64,
    pub category_key: Option<&'a str>,
    pub action: AuditAction<'a>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditAction<'a> {
    Found {
        /// A legacy record's path (default: its current path); a record
        /// with candidates is confirmed at its recorded path only.
        path: Option<&'a str>,
        /// R8 P5: `owner/repo:branch` of another destination (legacy only).
        target: Option<&'a str>,
        /// R8 P5 / R9 E2: the commit to check instead of the destination's
        /// head (and, for a record with candidates, its path's history).
        commit: Option<&'a str>,
    },
    Absent,
}

/// What [`PublishFlow::audit_prepare`] found: a confirmation ready to be
/// recorded, or a refusal. Nothing was written either way.
// One value per operator command: the size of a variant does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditPlan {
    Ready(Box<PreparedAudit>),
    Refused {
        record: AuditRecord,
        refusal: AuditRefusal,
    },
}

/// A checked confirmation, with the evidence to show before
/// [`PublishFlow::audit_commit`] records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedAudit {
    pub record: AuditRecord,
    category_key: Option<String>,
    step: Step,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Found {
        record: FailedUnknownRecord,
        identity: String,
        receipt_target: String,
        path: String,
        commit: String,
        note: String,
    },
    Absent {
        record: FailedUnknownRecord,
    },
}

impl PreparedAudit {
    /// What [`PublishFlow::audit_commit`] will record.
    pub fn describe(&self) -> String {
        match &self.step {
            Step::Found {
                record,
                identity,
                path,
                commit,
                ..
            } => format!(
                "record {} will be recorded published at {identity} {path} (commit {commit})",
                record.id
            ),
            Step::Absent { record } => format!(
                "record {}'s earlier write will be ruled out and its articles released",
                record.id
            ),
        }
    }
}

/// What an operator's confirmation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditConfirm {
    Confirmed(AuditConfirmation),
    /// Nothing was written; `record` is what the audit showed (empty for an
    /// unknown id).
    Refused {
        record: AuditRecord,
        refusal: AuditRefusal,
    },
}

/// The result of an operator's confirmation, with the evidence shown first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditConfirmation {
    pub record: AuditRecord,
    /// `found`: the path recorded and its receipt.
    pub path: Option<String>,
    pub receipt_target: Option<String>,
    pub commit_sha: Option<String>,
}

impl PublishFlow {
    /// R7 L3 / R8 P6: the unsettled writes (of `category_key`, or all),
    /// lowest ids first, each with read-only evidence; the configured
    /// destination's head is read once and every path read at it.
    /// `path_templates` = the effective path template of each category (the
    /// global one when missing).
    pub async fn audit(
        &self,
        category_key: Option<&str>,
        path_templates: &HashMap<String, String>,
    ) -> Result<Vec<AuditRecord>, RuntimeError> {
        let records = self
            .ctx
            .publish_record_repo
            .list_failed_unknown(category_key, OffsetDateTime::now_utc())
            .await?;
        let head = match records.is_empty() {
            true => None,
            false => Some(self.pinned_head().await),
        };
        let mut audited = Vec::with_capacity(records.len());
        for record in records {
            audited.push(
                self.audit_record(record, path_templates, head.as_ref())
                    .await,
            );
        }
        Ok(audited)
    }

    /// R8 P6: checks `request` and gathers its evidence without writing
    /// anything. Every argument is checked before anything is read (R9 Q2).
    pub async fn audit_prepare(
        &self,
        request: &AuditRequest<'_>,
        path_templates: &HashMap<String, String>,
    ) -> Result<AuditPlan, RuntimeError> {
        let id = request.id;
        let Some(record) = self.failed_unknown(id).await? else {
            return Ok(AuditPlan::Refused {
                record: placeholder(id),
                refusal: AuditRefusal::NotFailedUnknown { id },
            });
        };
        if let Some(requested) = request.category_key
            && requested != record.category_key
        {
            return Ok(AuditPlan::Refused {
                record: placeholder(id),
                refusal: AuditRefusal::OtherCategory {
                    id,
                    category_key: record.category_key.clone(),
                    requested: requested.to_string(),
                },
            });
        }
        if let AuditAction::Found {
            path,
            target,
            commit,
        } = request.action
            && let Some(refusal) = found_arguments_refusal(&record, path, target, commit)
        {
            return Ok(AuditPlan::Refused {
                record: unread(&record),
                refusal,
            });
        }
        let head = self.pinned_head().await;
        let audited = self
            .audit_record(record.clone(), path_templates, Some(&head))
            .await;
        let category_key = request.category_key.map(str::to_string);
        let AuditAction::Found {
            path,
            target: other,
            commit,
        } = request.action
        else {
            return Ok(AuditPlan::Ready(Box::new(PreparedAudit {
                record: audited,
                category_key,
                step: Step::Absent { record },
            })));
        };
        let found = Found {
            record,
            audited,
            category_key,
            head,
        };
        Ok(match found.record.is_legacy() {
            true => self.prepare_legacy_found(found, path, other, commit).await,
            false => self.prepare_recorded_found(found, commit).await,
        })
    }

    /// Exact recovery verified this record's path and single candidate before
    /// starting remote reads. Only look up that path, pinned to this head.
    pub(super) async fn verify_recorded_send(&self, record: FailedUnknownRecord) -> AuditPlan {
        let head = self.pinned_head().await;
        let mut audited = unread(&record);
        audited.evidence.head_commit = head.as_ref().ok().cloned();
        let category_key = Some(record.category_key.clone());
        self.prepare_recorded_found(
            Found {
                record,
                audited,
                category_key,
                head,
            },
            None,
        )
        .await
    }

    /// R9 E2 / Q3: `--found` on a record with candidates, at its recorded
    /// destination and path P only: the commit the receipt names is the
    /// pinned head, else the first history commit showing a candidate, or
    /// the operator's `--commit` (no history then); it passes
    /// [`candidate_at`].
    async fn prepare_recorded_found(&self, found: Found, commit: Option<&str>) -> AuditPlan {
        let Found {
            record,
            mut audited,
            category_key,
            head,
        } = found;
        let refuse = |audited: AuditRecord, refusal| AuditPlan::Refused {
            record: audited,
            refusal,
        };
        let path = record.unverified_write_path.clone().unwrap_or_default();
        let target = match self.destination_of(&record) {
            Ok(target) => target,
            Err(refusal) => return refuse(audited, refusal),
        };
        let identity = target.target_identity().unwrap_or_default();
        let at = match (commit, &head) {
            (Some(commit), _) => commit.to_string(),
            (None, Ok(head)) => head.clone(),
            (None, Err(reason)) => {
                return refuse(
                    audited,
                    AuditRefusal::NoFile {
                        path,
                        commit: String::new(),
                        reason: reason.clone(),
                    },
                );
            }
        };
        let candidates = record.unverified_candidates();
        let (state, hit) = match self
            .within(candidate_at(target.as_ref(), &path, &candidates, &at))
            .await
        {
            Ok(checked) => checked,
            Err(error) => {
                return refuse(
                    audited,
                    AuditRefusal::NoFile {
                        path,
                        commit: at,
                        reason: error.display_user(),
                    },
                );
            }
        };
        audited.evidence.paths.push(PathEvidence {
            role: "confirm",
            destination: identity.clone(),
            path: path.clone(),
            commit: at.clone(),
            entry: Some(state.entry.clone()),
            candidate: Some(hit.is_some()),
            history: Vec::new(),
            history_truncated: false,
            history_since: None,
        });
        let not_there = |audited: AuditRecord, history: &str| {
            refuse(
                audited,
                match state.file_blob() {
                    Some(blob) => AuditRefusal::NotACandidate {
                        path: path.clone(),
                        commit: at.clone(),
                        blob_sha: blob.to_string(),
                    },
                    None => AuditRefusal::NoFile {
                        path: path.clone(),
                        commit: at.clone(),
                        reason: format!("{}{history}", entry_reason(&state.entry)),
                    },
                },
            )
        };
        let hit = match (hit, commit) {
            (Some(hit), _) => hit,
            (None, Some(_)) => return not_there(audited, ""),
            (None, None) => {
                let since = record
                    .unverified_write_authorized_at
                    .map(|first| first - HISTORY_MARGIN);
                match self
                    .within(candidate_in_history(
                        target.as_ref(),
                        &path,
                        &candidates,
                        &at,
                        since,
                    ))
                    .await
                {
                    Ok((Some(hit), _)) => hit,
                    Ok((None, truncated)) => {
                        let history = match truncated {
                            true => format!(
                                ", and no candidate in the {HISTORY_LIMIT} newest commits of its \
                                 history (more touched it: name the commit with --commit)"
                            ),
                            false => ", and no candidate in its history".to_string(),
                        };
                        return not_there(audited, &history);
                    }
                    Err(error) => {
                        return refuse(
                            audited,
                            AuditRefusal::NoFile {
                                path: path.clone(),
                                commit: at.clone(),
                                reason: format!("history: {}", error.display_user()),
                            },
                        );
                    }
                }
            }
        };
        if commit.is_none() && audited.evidence.candidate_unknown {
            audited.evidence.candidate_seen = Some(CandidateSighting {
                path: path.clone(),
                at_head: hit.commit == at,
                commit: hit.commit.clone(),
                blob_sha: hit.blob_sha.clone(),
            });
            audited.evidence.candidate_unknown = false;
        }
        let note = format!(
            "confirmed found by publish-audit at {identity} {path} (commit {}, blob {}); {}",
            hit.commit,
            hit.blob_sha,
            evidence_summary(&audited, &record)
        );
        AuditPlan::Ready(Box::new(PreparedAudit {
            record: audited,
            category_key,
            step: Step::Found {
                identity,
                receipt_target: state.receipt_target,
                path,
                commit: hit.commit,
                note,
                record,
            },
        }))
    }

    /// `--found` on a legacy record: a regular file at `--path` (default:
    /// the current path) at the pinned head or `--commit`, at the record's
    /// destination or another (`--target`, R8 P5; the configured one reuses
    /// the pinned head, R9 Q10).
    async fn prepare_legacy_found(
        &self,
        found: Found,
        path: Option<&str>,
        other: Option<&str>,
        commit: Option<&str>,
    ) -> AuditPlan {
        let Found {
            record,
            mut audited,
            category_key,
            head,
        } = found;
        let refuse = |audited: AuditRecord, refusal| AuditPlan::Refused {
            record: audited,
            refusal,
        };
        let id = record.id;
        let (target, own_head) = match other {
            Some(identity) => {
                let Some(configured) = self.ctx.publish_target_remote.as_ref() else {
                    return refuse(audited, no_configured_target());
                };
                if configured.target_identity().as_deref() == Some(identity) {
                    (Arc::clone(configured), Some(head.clone()))
                } else {
                    let Some(target) = configured.for_destination(identity) else {
                        return refuse(
                            audited,
                            AuditRefusal::BadTarget {
                                identity: identity.to_string(),
                            },
                        );
                    };
                    (target, None)
                }
            }
            None => match self.destination_of(&record) {
                Ok(target) => (target, Some(head.clone())),
                Err(refusal) => return refuse(audited, refusal),
            },
        };
        let identity = target.target_identity().unwrap_or_default();
        let Some(path) = path
            .map(str::to_string)
            .or_else(|| audited.current_path.clone())
        else {
            return refuse(
                audited,
                AuditRefusal::NoFile {
                    path: String::new(),
                    commit: String::new(),
                    reason: "no recorded or current path; pass --path".to_string(),
                },
            );
        };
        let commit = match (commit, own_head) {
            (Some(commit), _) => commit.to_string(),
            (None, Some(Ok(head))) => head,
            (None, Some(Err(reason))) => {
                return refuse(
                    audited,
                    AuditRefusal::NoFile {
                        path,
                        commit: String::new(),
                        reason,
                    },
                );
            }
            (None, None) => match self.within(target.head_commit()).await {
                Ok(head) => head,
                Err(error) => {
                    return refuse(
                        audited,
                        AuditRefusal::NoFile {
                            path,
                            commit: String::new(),
                            reason: error.display_user(),
                        },
                    );
                }
            },
        };
        let state = match self
            .within(target.inspect_remote_path(&path, &commit))
            .await
        {
            Ok(state) => state,
            Err(error) => {
                return refuse(
                    audited,
                    AuditRefusal::NoFile {
                        path,
                        commit,
                        reason: error.display_user(),
                    },
                );
            }
        };
        audited.evidence.paths.push(PathEvidence {
            role: "confirm",
            destination: identity.clone(),
            path: path.clone(),
            commit: commit.clone(),
            entry: Some(state.entry.clone()),
            candidate: None,
            history: Vec::new(),
            history_truncated: false,
            history_since: None,
        });
        let Some(blob) = state.file_blob().map(str::to_string) else {
            let reason = entry_reason(&state.entry);
            return refuse(
                audited,
                AuditRefusal::NoFile {
                    path,
                    commit,
                    reason,
                },
            );
        };
        let note = format!(
            "confirmed found by publish-audit at {identity} {path} (commit {commit}, blob \
             {blob}); legacy record {id} initialised for {}; {}",
            record
                .remote_target
                .as_deref()
                .unwrap_or("no remote destination"),
            evidence_summary(&audited, &record)
        );
        AuditPlan::Ready(Box::new(PreparedAudit {
            record: audited,
            category_key,
            step: Step::Found {
                record,
                identity,
                receipt_target: state.receipt_target,
                path,
                commit,
                note,
            },
        }))
    }

    /// R8 P6: records a prepared confirmation (the evidence was shown).
    /// The final guard rechecks the record's state, category and, for
    /// `--found`, the destination's holders.
    pub async fn audit_commit(
        &self,
        prepared: PreparedAudit,
    ) -> Result<AuditConfirm, RuntimeError> {
        let PreparedAudit {
            record: audited,
            category_key,
            step,
        } = prepared;
        let now = OffsetDateTime::now_utc();
        match step {
            Step::Found {
                record,
                identity,
                receipt_target,
                path,
                commit,
                note,
            } => {
                let receipt = PublishAdvanceExtras {
                    local_path: None,
                    remote_target: Some(receipt_target.clone()),
                    commit_sha: Some(commit.clone()),
                };
                let outcome = self
                    .ctx
                    .publish_record_repo
                    .confirm_settle_found(&SettleConfirmation {
                        id: record.id,
                        category_key: category_key.as_deref(),
                        destination: WriteAuthorization {
                            id: record.id,
                            category_key: &record.category_key,
                            target_identity: &identity,
                            receipt_target: &receipt_target,
                            path: &path,
                            blob_sha: "",
                        },
                        receipt: &receipt,
                        note: Some(&note),
                        row_version: Some(&record.row_version),
                        now,
                    })
                    .await?;
                match outcome {
                    ConfirmFoundOutcome::Settled => {}
                    ConfirmFoundOutcome::HeldBy { holder_id } => {
                        return Ok(AuditConfirm::Refused {
                            record: audited,
                            refusal: AuditRefusal::HeldBy { path, holder_id },
                        });
                    }
                    ConfirmFoundOutcome::NotFailedUnknown => {
                        let refusal = self.refusal_after_miss(&record).await?;
                        return Ok(AuditConfirm::Refused {
                            record: audited,
                            refusal,
                        });
                    }
                }
                self.emit_confirmed(
                    &record,
                    "found",
                    &format!("report recorded at {identity} {path} (commit {commit})"),
                    Some((&identity, &path, &commit)),
                )
                .await;
                Ok(AuditConfirm::Confirmed(AuditConfirmation {
                    record: audited,
                    path: Some(path),
                    receipt_target: Some(receipt_target),
                    commit_sha: Some(commit),
                }))
            }
            Step::Absent { record } => {
                let note = format!(
                    "ruled absent by publish-audit; {}",
                    evidence_summary(&audited, &record)
                );
                if !self
                    .ctx
                    .publish_record_repo
                    .confirm_settle_absent(&AbsentConfirmation {
                        id: record.id,
                        category_key: category_key.as_deref(),
                        row_version: Some(&record.row_version),
                        note: Some(&note),
                        now,
                    })
                    .await?
                {
                    let refusal = self.refusal_after_miss(&record).await?;
                    return Ok(AuditConfirm::Refused {
                        record: audited,
                        refusal,
                    });
                }
                self.emit_confirmed(
                    &record,
                    "absent",
                    "earlier write ruled out by an operator",
                    None,
                )
                .await;
                Ok(AuditConfirm::Confirmed(AuditConfirmation {
                    record: audited,
                    path: None,
                    receipt_target: None,
                    commit_sha: None,
                }))
            }
        }
    }

    /// [`Self::audit_prepare`] then [`Self::audit_commit`], for a caller
    /// that shows nothing in between.
    pub async fn audit_confirm(
        &self,
        request: &AuditRequest<'_>,
        path_templates: &HashMap<String, String>,
    ) -> Result<AuditConfirm, RuntimeError> {
        match self.audit_prepare(request, path_templates).await? {
            AuditPlan::Ready(prepared) => self.audit_commit(*prepared).await,
            AuditPlan::Refused { record, refusal } => Ok(AuditConfirm::Refused { record, refusal }),
        }
    }

    /// R9 Q1: why the final guard matched nothing: the record is still an
    /// unsettled write at another row version (stale evidence), or it is no
    /// longer one.
    async fn refusal_after_miss(
        &self,
        record: &FailedUnknownRecord,
    ) -> Result<AuditRefusal, RuntimeError> {
        Ok(match self.failed_unknown(record.id).await? {
            Some(current) if current.row_version != record.row_version => {
                AuditRefusal::Stale { id: record.id }
            }
            _ => AuditRefusal::NotFailedUnknown { id: record.id },
        })
    }

    async fn failed_unknown(&self, id: i64) -> Result<Option<FailedUnknownRecord>, RuntimeError> {
        Ok(self
            .ctx
            .publish_record_repo
            .find_failed_unknown(id, OffsetDateTime::now_utc())
            .await?)
    }

    /// The configured destination's head, read once per invocation.
    async fn pinned_head(&self) -> Result<String, String> {
        let Some(target) = self.ctx.publish_target_remote.as_ref() else {
            return Err(no_configured_target().describe());
        };
        self.within(target.head_commit())
            .await
            .map_err(|error| format!("head: {}", error.display_user()))
    }

    /// The configured remote target, if it is the destination `record` was
    /// initialised for.
    fn destination_of(
        &self,
        record: &FailedUnknownRecord,
    ) -> Result<Arc<dyn PublishTarget>, AuditRefusal> {
        let Some(target) = self.ctx.publish_target_remote.as_ref() else {
            return Err(no_configured_target());
        };
        let identity = target.target_identity();
        if identity.is_some() && identity.as_deref() != record.remote_target.as_deref() {
            return Err(AuditRefusal::NoDestination {
                reason: format!(
                    "the record was initialised for {}, the configured target is {}",
                    record
                        .remote_target
                        .as_deref()
                        .unwrap_or("no remote destination"),
                    identity.unwrap_or_default()
                ),
            });
        }
        Ok(Arc::clone(target))
    }

    /// `call` cut off at the publish lease's remote budget.
    async fn within<T>(
        &self,
        call: impl std::future::Future<Output = Result<T, PublishError>>,
    ) -> Result<T, PublishError> {
        within(
            remote_deadline(self.ctx.lease.publish_duration_seconds),
            call,
        )
        .await
    }

    /// The evidence of one record: what the current and the recorded path
    /// hold at the pinned `head`, their histories, and where a candidate was
    /// seen.
    async fn audit_record(
        &self,
        record: FailedUnknownRecord,
        path_templates: &HashMap<String, String>,
        head: Option<&Result<String, String>>,
    ) -> AuditRecord {
        let template = path_templates
            .get(&record.category_key)
            .cloned()
            .unwrap_or_else(|| self.ctx.template.path_template.clone());
        let relative = render_relative_path(&template, &record.category_key, &record.report_date);
        let candidates = record.unverified_candidates();
        // R10-4: unknown until the lookup completes.
        let mut evidence = AuditEvidence {
            candidate_unknown: !candidates.is_empty(),
            ..AuditEvidence::default()
        };
        let target = match self.destination_of(&record) {
            Ok(target) => Some(target),
            Err(refusal) => {
                evidence.errors.push(refusal.describe());
                None
            }
        };
        let current_path = match (&relative, &target) {
            (Ok(relative), Some(target)) => target.remote_path(relative),
            (Ok(relative), None) => Some(relative.clone()),
            (Err(error), _) => {
                evidence
                    .errors
                    .push(format!("current path: {}", error.display_user()));
                None
            }
        };
        let since = match &record.unverified_write_path {
            Some(_) => record
                .unverified_write_authorized_at
                .map(|at| at - HISTORY_MARGIN),
            None => record
                .local_stored_at
                .map(|stored| stored - Duration::days(1)),
        };
        if let Some(target) = &target {
            match head {
                Some(Ok(head)) => {
                    evidence.head_commit = Some(head.clone());
                    let identity = target.target_identity().unwrap_or_default();
                    let mut paths = Vec::new();
                    if let Some(path) = &current_path {
                        paths.push(("current", path.clone()));
                    }
                    if let Some(recorded) = &record.unverified_write_path
                        && current_path.as_deref() != Some(recorded.as_str())
                    {
                        paths.push(("recorded", recorded.clone()));
                    }
                    for (role, path) in paths {
                        let item = self
                            .path_evidence(
                                target.as_ref(),
                                &identity,
                                role,
                                &path,
                                head,
                                &candidates,
                                since,
                                &mut evidence.errors,
                            )
                            .await;
                        evidence.paths.push(item);
                    }
                    if let Some(recorded) = &record.unverified_write_path {
                        match self
                            .within(sighting(
                                target.as_ref(),
                                recorded,
                                &candidates,
                                head,
                                since,
                            ))
                            .await
                        {
                            Ok(seen) => {
                                evidence.candidate_seen = seen;
                                evidence.candidate_unknown = false;
                            }
                            Err(error) => {
                                evidence
                                    .errors
                                    .push(format!("candidates: {}", error.display_user()));
                            }
                        }
                    }
                }
                Some(Err(reason)) => evidence.errors.push(reason.clone()),
                None => {}
            }
        }
        AuditRecord {
            current_path,
            evidence,
            ..unread(&record)
        }
    }

    /// What `path` holds at `head` and the commits that touched it.
    #[allow(clippy::too_many_arguments)]
    async fn path_evidence(
        &self,
        target: &dyn PublishTarget,
        identity: &str,
        role: &'static str,
        path: &str,
        head: &str,
        candidates: &[String],
        since: Option<OffsetDateTime>,
        errors: &mut Vec<String>,
    ) -> PathEvidence {
        let mut item = PathEvidence {
            role,
            destination: identity.to_string(),
            path: path.to_string(),
            commit: head.to_string(),
            entry: None,
            candidate: None,
            history: Vec::new(),
            history_truncated: false,
            history_since: since,
        };
        match self.within(target.inspect_remote_path(path, head)).await {
            Ok(state) => {
                item.candidate = (!candidates.is_empty()).then(|| {
                    state
                        .file_blob()
                        .is_some_and(|blob| candidates.iter().any(|candidate| candidate == blob))
                });
                item.entry = Some(state.entry);
            }
            Err(error) => errors.push(format!("{role} path {path}: {}", error.display_user())),
        }
        match self
            .within(target.path_history(path, head, since, HISTORY_LIMIT))
            .await
        {
            Ok(history) => {
                item.history = history.commits;
                item.history_truncated = history.truncated;
            }
            Err(error) => errors.push(format!(
                "{role} path {path} history: {}",
                error.display_user()
            )),
        }
        item
    }

    async fn emit_confirmed(
        &self,
        record: &FailedUnknownRecord,
        outcome: &str,
        reason: &str,
        confirmed_at: Option<(&str, &str, &str)>,
    ) {
        let emitter = RunEventEmitter {
            run_id: &self.ctx.run.run_id,
            stage: "publish",
            repo: self.ctx.event_repo.as_ref(),
        };
        emitter
            .emit(
                "publish_settle",
                "info",
                Some("publish_record"),
                Some(record.id),
                &format!("failed-unknown record settle: {outcome} (operator)"),
                Some(json!({
                    "phase": "settle",
                    "category": record.category_key,
                    "report_date": record.report_date,
                    "state": record.state,
                    "outcome": outcome,
                    "reason": reason,
                    "row_version": record.row_version,
                    "confirmed_by": "publish-audit",
                    "initialised_for": record.remote_target,
                    "destination": confirmed_at.map(|(identity, _, _)| identity),
                    "path": confirmed_at.map(|(_, path, _)| path),
                    "commit_sha": confirmed_at.map(|(_, _, commit)| commit),
                })),
            )
            .await;
    }
}

/// R8 P6 / D1: where one of `candidates` was at `path`: at `head`, or in a
/// commit reachable from it that touched the path since `since` (at most
/// [`HISTORY_LIMIT`] read), each passing the settle's check (R9 Q3).
/// Read-only.
async fn sighting(
    target: &dyn PublishTarget,
    path: &str,
    candidates: &[String],
    head: &str,
    since: Option<OffsetDateTime>,
) -> Result<Option<CandidateSighting>, PublishError> {
    let (hit, _) = locate_candidate(target, path, candidates, head, since).await?;
    Ok(hit.map(|hit| CandidateSighting {
        path: path.to_string(),
        at_head: hit.commit == head,
        commit: hit.commit,
        blob_sha: hit.blob_sha,
    }))
}

/// The intermediate state of a `--found`: the record, its evidence so far,
/// the category asked for and the pinned head.
struct Found {
    record: FailedUnknownRecord,
    audited: AuditRecord,
    category_key: Option<String>,
    head: Result<String, String>,
}

/// R9 Q2: the checks of a `--found` that need nothing read: a canonical
/// `--path`, a full `--commit` id; for a record with a recorded write, no
/// `--target` and no other path than the recorded one.
fn found_arguments_refusal(
    record: &FailedUnknownRecord,
    path: Option<&str>,
    target: Option<&str>,
    commit: Option<&str>,
) -> Option<AuditRefusal> {
    if let Some(path) = path
        && !is_canonical_remote_path(path)
    {
        return Some(AuditRefusal::BadPath {
            path: path.to_string(),
        });
    }
    if let Some(commit) = commit
        && !is_commit_id(commit)
    {
        return Some(AuditRefusal::BadCommit {
            commit: commit.to_string(),
        });
    }
    let recorded = record.unverified_write_path.as_deref()?;
    if target.is_some() {
        return Some(AuditRefusal::TargetForLegacyOnly { id: record.id });
    }
    match path {
        Some(path) if path != recorded => Some(AuditRefusal::NotTheRecordedPath {
            path: path.to_string(),
            recorded: recorded.to_string(),
        }),
        _ => None,
    }
}

/// Why `entry` is no regular file.
fn entry_reason(entry: &RemoteEntry) -> String {
    match entry {
        RemoteEntry::Absent => "nothing there".to_string(),
        RemoteEntry::NotAFile { kind } => format!("a {kind}, not a regular file"),
        RemoteEntry::File { blob_sha } => format!("a regular file (blob {blob_sha})"),
    }
}

/// R9 Q10: the evidence a decision was taken on, kept with it: the pinned
/// head, what each path held there, the candidates and the row version.
fn evidence_summary(audited: &AuditRecord, record: &FailedUnknownRecord) -> String {
    let evidence = &audited.evidence;
    let paths = evidence
        .paths
        .iter()
        .filter(|item| item.role != "confirm")
        .map(|item| {
            let entry = match &item.entry {
                Some(RemoteEntry::File { blob_sha }) => format!("file {blob_sha}"),
                Some(RemoteEntry::Absent) => "absent".to_string(),
                Some(RemoteEntry::NotAFile { kind }) => kind.clone(),
                None => "could not check".to_string(),
            };
            format!("{} {} {entry}", item.role, item.path)
        })
        .collect::<Vec<_>>();
    let seen = match (&evidence.candidate_seen, evidence.candidate_unknown) {
        (Some(seen), _) => format!("candidate seen at commit {}", seen.commit),
        (None, true) => "candidate unknown (not checked)".to_string(),
        (None, false) if audited.candidates.is_empty() => "no candidates (legacy)".to_string(),
        (None, false) => "no candidate seen".to_string(),
    };
    format!(
        "evidence: head {}; {}; recorded path {}; candidates {}; {seen}; row version {}",
        evidence.head_commit.as_deref().unwrap_or("not read"),
        if paths.is_empty() {
            "no path read".to_string()
        } else {
            paths.join(", ")
        },
        record.unverified_write_path.as_deref().unwrap_or("none"),
        if audited.candidates.is_empty() {
            "none".to_string()
        } else {
            audited.candidates.join(",")
        },
        record.row_version
    )
}

fn no_configured_target() -> AuditRefusal {
    AuditRefusal::NoDestination {
        reason: "no remote target is configured (GitHub owner, repo and token)".to_string(),
    }
}

/// A full git commit id: 40 lowercase hex digits.
fn is_commit_id(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// What the database holds for `record`, no evidence read yet: a record
/// with candidates has its candidate status unknown (R11-3; R10-4's rule
/// also for a refusal before any read).
fn unread(record: &FailedUnknownRecord) -> AuditRecord {
    let candidates = record.unverified_candidates();
    AuditRecord {
        id: record.id,
        category_key: record.category_key.clone(),
        report_date: record.report_date.clone(),
        state: record.state.clone(),
        last_error: record.last_error.clone(),
        remote_target: record.remote_target.clone(),
        recorded_path: record.unverified_write_path.clone(),
        authorized_at: record.unverified_write_authorized_at,
        current_path: None,
        evidence: AuditEvidence {
            candidate_unknown: !candidates.is_empty(),
            ..AuditEvidence::default()
        },
        candidates,
    }
}

/// A record the confirmation could not show (unknown id, another
/// category's record).
fn placeholder(id: i64) -> AuditRecord {
    AuditRecord {
        id,
        category_key: String::new(),
        report_date: String::new(),
        state: String::new(),
        last_error: None,
        remote_target: None,
        recorded_path: None,
        candidates: Vec::new(),
        authorized_at: None,
        current_path: None,
        evidence: AuditEvidence::default(),
    }
}

/// `call` cut off at `deadline` (the publish lease's remote budget).
async fn within<T>(
    deadline: Instant,
    call: impl std::future::Future<Output = Result<T, PublishError>>,
) -> Result<T, PublishError> {
    match tokio::time::timeout_at(deadline, with_request_deadline(deadline, call)).await {
        Ok(result) => result,
        Err(_) => Err(PublishError::RemoteTimeout),
    }
}
