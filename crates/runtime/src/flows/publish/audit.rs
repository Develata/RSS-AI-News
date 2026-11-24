//! R7 L3: `publish-audit`, an operator's view of the failed-unknown records
//! and the confirmation of their outcome.
//!
//! A failed-unknown record (`failed` + the recovery mark) holds its
//! snapshot's articles until its report is known to be at the destination
//! or known not to be. New records carry a recorded write (path and
//! candidates) and are settled automatically (B1); legacy records (marked
//! by migration 0011, no recorded write) are settled only here:
//! - [`PublishFlow::audit`] lists them with read-only evidence from the
//!   destination;
//! - [`PublishFlow::audit_confirm_found`] records the report as published
//!   at a path where a file exists, after the destination's holder check;
//! - [`PublishFlow::audit_confirm_absent`] rules the earlier write out and
//!   releases the articles.

use std::collections::HashMap;

use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_publish::{
    PublishError, PublishTarget, RemoteCommit, RemotePathState, with_request_deadline,
};
use rss_ai_news_report::render_relative_path;
use rss_ai_news_storage::{
    ConfirmFoundOutcome, FailedUnknownRecord, PublishAdvanceExtras, WriteAuthorization,
};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::Instant;

use super::PublishFlow;
use super::remote::remote_deadline;
use crate::RuntimeError;
use crate::events::RunEventEmitter;

/// Most commits listed for one record's path.
const HISTORY_LIMIT: u32 = 10;

/// What `publish-audit` shows for one failed-unknown record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditRecord {
    pub id: i64,
    pub category_key: String,
    pub report_date: String,
    pub last_error: Option<String>,
    /// The destination identity the record was initialised for.
    pub remote_target: Option<String>,
    /// The recorded write's path; `None` = a legacy record.
    pub recorded_path: Option<String>,
    pub candidates: Vec<String>,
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
    /// The head the paths were read at.
    pub head_commit: Option<String>,
    /// Whether a file is at the current path, and its blob.
    pub current_path_exists: Option<bool>,
    pub current_path_blob: Option<String>,
    /// For a recorded write: the blob at the recorded path and whether it is
    /// one of the candidates.
    pub recorded_path_blob: Option<String>,
    pub candidate_at_recorded_path: Option<bool>,
    /// Commits of the branch that touched the checked path since a day
    /// before the record stored its report locally (newest first).
    pub commits: Vec<RemoteCommit>,
    pub errors: Vec<String>,
}

/// Why an operator's confirmation was refused; nothing was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditRefusal {
    /// No failed-unknown record has this id.
    NotFailedUnknown { id: i64 },
    /// No remote target is configured, or it is not the record's.
    NoDestination { reason: String },
    /// `--found`: no file at the path at the destination's head.
    NoFile { path: String, reason: String },
    /// `--found`: another category's record holds that destination.
    HeldBy { path: String, holder_id: i64 },
}

impl AuditRefusal {
    pub fn describe(&self) -> String {
        match self {
            Self::NotFailedUnknown { id } => {
                format!("publish record {id} is not failed-unknown (nothing to confirm)")
            }
            Self::NoDestination { reason } => reason.clone(),
            Self::NoFile { path, reason } => {
                format!("no file to record at {path}: {reason}; nothing was written")
            }
            Self::HeldBy { path, holder_id } => format!(
                "{path} is held by publish record {holder_id} of another category; nothing was \
                 written (settle that record first, or confirm another path with --path)"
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
    /// R7 L3: the failed-unknown records (of `category_key`, or all), lowest
    /// ids first, each with read-only evidence. `path_templates` = the
    /// effective path template of each category (the global one when
    /// missing).
    pub async fn audit(
        &self,
        category_key: Option<&str>,
        path_templates: &HashMap<String, String>,
    ) -> Result<Vec<AuditRecord>, RuntimeError> {
        let records = self
            .ctx
            .publish_record_repo
            .list_failed_unknown(category_key)
            .await?;
        let mut audited = Vec::with_capacity(records.len());
        for record in records {
            audited.push(self.audit_record(record, path_templates).await);
        }
        Ok(audited)
    }

    /// R7 L3: `publish-audit --found <id> [--path <path>]`.
    pub async fn audit_confirm_found(
        &self,
        id: i64,
        path: Option<&str>,
        path_templates: &HashMap<String, String>,
    ) -> Result<AuditConfirm, RuntimeError> {
        let Some(record) = self.failed_unknown(id).await? else {
            return Ok(AuditConfirm::Refused {
                record: placeholder(id),
                refusal: AuditRefusal::NotFailedUnknown { id },
            });
        };
        let audited = self.audit_record(record.clone(), path_templates).await;
        let target = match self.destination_of(&record) {
            Ok(target) => target,
            Err(refusal) => {
                return Ok(AuditConfirm::Refused {
                    record: audited,
                    refusal,
                });
            }
        };
        let Some(path) = path
            .map(str::to_string)
            .or_else(|| audited.recorded_path.clone())
            .or_else(|| audited.current_path.clone())
        else {
            return Ok(AuditConfirm::Refused {
                record: audited,
                refusal: AuditRefusal::NoFile {
                    path: String::new(),
                    reason: "no recorded or current path; pass --path".to_string(),
                },
            });
        };
        let state = match self.inspect(target.as_ref(), &path).await {
            Ok(RemotePathState {
                blob_sha: Some(_),
                head_commit,
                receipt_target,
            }) => (head_commit, receipt_target),
            Ok(RemotePathState { head_commit, .. }) => {
                return Ok(AuditConfirm::Refused {
                    record: audited,
                    refusal: AuditRefusal::NoFile {
                        path,
                        reason: format!("absent at head {head_commit}"),
                    },
                });
            }
            Err(error) => {
                return Ok(AuditConfirm::Refused {
                    record: audited,
                    refusal: AuditRefusal::NoFile {
                        path,
                        reason: error.display_user(),
                    },
                });
            }
        };
        let (head_commit, receipt_target) = state;
        let identity = record.remote_target.clone().unwrap_or_default();
        let destination = WriteAuthorization {
            id,
            category_key: &record.category_key,
            target_identity: &identity,
            receipt_target: &receipt_target,
            path: &path,
            blob_sha: "",
        };
        let receipt = PublishAdvanceExtras {
            local_path: None,
            remote_target: Some(receipt_target.clone()),
            commit_sha: Some(head_commit.clone()),
        };
        match self
            .ctx
            .publish_record_repo
            .confirm_settle_found(id, &destination, &receipt, OffsetDateTime::now_utc())
            .await?
        {
            ConfirmFoundOutcome::Settled => {}
            ConfirmFoundOutcome::HeldBy { holder_id } => {
                return Ok(AuditConfirm::Refused {
                    record: audited,
                    refusal: AuditRefusal::HeldBy { path, holder_id },
                });
            }
            ConfirmFoundOutcome::NotFailedUnknown => {
                return Ok(AuditConfirm::Refused {
                    record: audited,
                    refusal: AuditRefusal::NotFailedUnknown { id },
                });
            }
        }
        self.emit_confirmed(&record, "found", &format!("report recorded at {path}"))
            .await;
        Ok(AuditConfirm::Confirmed(AuditConfirmation {
            record: audited,
            path: Some(path),
            receipt_target: Some(receipt_target),
            commit_sha: Some(head_commit),
        }))
    }

    /// R7 L3: `publish-audit --absent <id>`: the evidence first (best
    /// effort), then the earlier write ruled out — `remote_write_absent`,
    /// the recorded write cleared, the articles released. The explicit id
    /// is the confirmation; no lookup is required to succeed.
    pub async fn audit_confirm_absent(
        &self,
        id: i64,
        path_templates: &HashMap<String, String>,
    ) -> Result<AuditConfirm, RuntimeError> {
        let Some(record) = self.failed_unknown(id).await? else {
            return Ok(AuditConfirm::Refused {
                record: placeholder(id),
                refusal: AuditRefusal::NotFailedUnknown { id },
            });
        };
        let audited = self.audit_record(record.clone(), path_templates).await;
        if !self
            .ctx
            .publish_record_repo
            .settle_absent(id, OffsetDateTime::now_utc())
            .await?
        {
            return Ok(AuditConfirm::Refused {
                record: audited,
                refusal: AuditRefusal::NotFailedUnknown { id },
            });
        }
        self.emit_confirmed(&record, "absent", "earlier write ruled out by an operator")
            .await;
        Ok(AuditConfirm::Confirmed(AuditConfirmation {
            record: audited,
            path: None,
            receipt_target: None,
            commit_sha: None,
        }))
    }

    async fn failed_unknown(&self, id: i64) -> Result<Option<FailedUnknownRecord>, RuntimeError> {
        Ok(self
            .ctx
            .publish_record_repo
            .list_failed_unknown(None)
            .await?
            .into_iter()
            .find(|record| record.id == id))
    }

    /// The configured remote target, if it is the destination `record` was
    /// initialised for.
    fn destination_of(
        &self,
        record: &FailedUnknownRecord,
    ) -> Result<std::sync::Arc<dyn PublishTarget>, AuditRefusal> {
        let Some(target) = self.ctx.publish_target_remote.as_ref() else {
            return Err(AuditRefusal::NoDestination {
                reason: "no remote target is configured (GitHub owner, repo and token)".to_string(),
            });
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
        Ok(std::sync::Arc::clone(target))
    }

    async fn inspect(
        &self,
        target: &dyn PublishTarget,
        path: &str,
    ) -> Result<RemotePathState, PublishError> {
        let deadline = remote_deadline(self.ctx.lease.publish_duration_seconds);
        within(deadline, target.inspect_remote_path(path)).await
    }

    async fn audit_record(
        &self,
        record: FailedUnknownRecord,
        path_templates: &HashMap<String, String>,
    ) -> AuditRecord {
        let template = path_templates
            .get(&record.category_key)
            .cloned()
            .unwrap_or_else(|| self.ctx.template.path_template.clone());
        let relative = render_relative_path(&template, &record.category_key, &record.report_date);
        let mut evidence = AuditEvidence::default();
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
        if let Some(target) = &target {
            let deadline = remote_deadline(self.ctx.lease.publish_duration_seconds);
            if let Some(path) = &current_path {
                match within(deadline, target.inspect_remote_path(path)).await {
                    Ok(state) => {
                        evidence.current_path_exists = Some(state.blob_sha.is_some());
                        evidence.current_path_blob = state.blob_sha;
                        evidence.head_commit = Some(state.head_commit);
                    }
                    Err(error) => evidence
                        .errors
                        .push(format!("current path: {}", error.display_user())),
                }
            }
            let candidates = record.unverified_candidates();
            if let Some(recorded) = &record.unverified_write_path {
                match within(deadline, target.inspect_remote_path(recorded)).await {
                    Ok(state) => {
                        evidence.candidate_at_recorded_path = Some(
                            state
                                .blob_sha
                                .as_ref()
                                .is_some_and(|blob| candidates.contains(blob)),
                        );
                        evidence.recorded_path_blob = state.blob_sha;
                        evidence.head_commit.get_or_insert(state.head_commit);
                    }
                    Err(error) => evidence
                        .errors
                        .push(format!("recorded path: {}", error.display_user())),
                }
            }
            if let Some(path) = record
                .unverified_write_path
                .as_ref()
                .or(current_path.as_ref())
            {
                let since = record
                    .local_stored_at
                    .map(|stored| stored - Duration::days(1));
                match within(deadline, target.path_history(path, since, HISTORY_LIMIT)).await {
                    Ok(commits) => evidence.commits = commits,
                    Err(error) => evidence
                        .errors
                        .push(format!("history: {}", error.display_user())),
                }
            }
        }
        AuditRecord {
            id: record.id,
            category_key: record.category_key.clone(),
            report_date: record.report_date.clone(),
            last_error: record.last_error.clone(),
            remote_target: record.remote_target.clone(),
            recorded_path: record.unverified_write_path.clone(),
            candidates: record.unverified_candidates(),
            current_path,
            evidence,
        }
    }

    async fn emit_confirmed(&self, record: &FailedUnknownRecord, outcome: &str, reason: &str) {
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
                    "outcome": outcome,
                    "reason": reason,
                    "confirmed_by": "publish-audit",
                })),
            )
            .await;
    }
}

/// A record the confirmation could not find.
fn placeholder(id: i64) -> AuditRecord {
    AuditRecord {
        id,
        category_key: String::new(),
        report_date: String::new(),
        last_error: None,
        remote_target: None,
        recorded_path: None,
        candidates: Vec::new(),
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
