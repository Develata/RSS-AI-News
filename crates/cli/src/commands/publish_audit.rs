//! `publish-audit` (R7 L3 / R8, ADR 0012 §3): the unsettled publish
//! records, with read-only evidence from the destination, and an operator's
//! confirmation of one record's outcome (`--found <ID> [--path <P>]
//! [--target <owner/repo:branch>] [--commit <SHA>]`, `--absent <ID>`).
//!
//! The listing opens storage read-only (R9 Q10: no migration, no config
//! rotation); only a confirmation opens it for writing.
//!
//! A confirmation shows its evidence before anything is written (R8 P6):
//! pretty output prints and flushes it first, and a failed write to stdout
//! aborts with nothing recorded; JSON output keeps one final document,
//! which carries the evidence.

use std::collections::HashMap;
use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig};
use rss_ai_news_publish::RemoteEntry;
use rss_ai_news_runtime::{
    AuditAction as RuntimeAction, AuditConfirm, AuditPlan, AuditRecord, AuditRequest, PublishFlow,
};
use serde::Serialize;
use time::format_description::well_known::Rfc3339;

use crate::{
    args::{Cli, OutputFormat, PublishAuditArgs},
    context_factory::{build_publish_deps, open_read_storage, open_write_storage},
    error::CliError,
    exit_code::ExitCode,
    output::{CommandSummary, RenderedError},
};

#[derive(Debug, Clone, Serialize)]
pub struct AuditCommit {
    pub sha: String,
    pub date: Option<String>,
    pub message: String,
}

/// What one path holds at one commit of one destination.
#[derive(Debug, Clone, Serialize)]
pub struct AuditPathEntry {
    /// `current`, `recorded` or `confirm`.
    pub role: &'static str,
    pub destination: String,
    pub path: String,
    pub commit: String,
    /// `file`, `absent`, `symlink`, `submodule`, `directory`, `mode <m>`,
    /// or `unknown` (R9 Q10: the read failed; see `evidence_errors`).
    pub entry: String,
    pub blob_sha: Option<String>,
    pub candidate: Option<bool>,
    pub history: Vec<AuditCommit>,
    pub history_truncated: bool,
    pub history_since: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditSighting {
    pub path: String,
    pub commit: String,
    pub blob_sha: String,
    pub at_head: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub publish_record_id: i64,
    pub category: String,
    pub report_date: String,
    /// `failed` (failed-unknown) or `stored_local` (its lease expired).
    pub state: String,
    pub last_error: Option<String>,
    pub remote_target: Option<String>,
    /// `legacy` (no recorded write: an operator must confirm it) or
    /// `recorded`.
    pub kind: &'static str,
    pub recorded_path: Option<String>,
    pub candidates: Vec<String>,
    pub authorized_at: Option<String>,
    pub current_path: Option<String>,
    /// The commit every read of the configured destination was pinned to.
    pub head_commit: Option<String>,
    pub paths: Vec<AuditPathEntry>,
    pub candidate_seen: Option<AuditSighting>,
    /// R9 Q10: the candidate lookup failed: `candidate_seen` = null is not
    /// "not seen".
    pub candidate_unknown: bool,
    /// R10-4: `seen`, `not_seen` or `unknown` (the lookup did not complete:
    /// it failed, or the head or the target could not be read); null for a
    /// record without candidates.
    pub candidate_status: Option<&'static str>,
    pub evidence_errors: Vec<String>,
}

/// R10-4: what the JSON says about a record's candidates.
fn candidate_status(has_candidates: bool, seen: bool, unknown: bool) -> Option<&'static str> {
    match (has_candidates, seen, unknown) {
        (false, _, _) => None,
        (true, true, _) => Some("seen"),
        (true, false, true) => Some("unknown"),
        (true, false, false) => Some("not_seen"),
    }
}

fn rfc3339(at: Option<time::OffsetDateTime>) -> Option<String> {
    at.and_then(|at| at.format(&Rfc3339).ok())
}

impl From<AuditRecord> for AuditEntry {
    fn from(record: AuditRecord) -> Self {
        let kind = if record.is_legacy() {
            "legacy"
        } else {
            "recorded"
        };
        let evidence = record.evidence;
        let candidate_status = candidate_status(
            !record.candidates.is_empty(),
            evidence.candidate_seen.is_some(),
            evidence.candidate_unknown,
        );
        Self {
            publish_record_id: record.id,
            category: record.category_key,
            report_date: record.report_date,
            state: record.state,
            last_error: record.last_error,
            remote_target: record.remote_target,
            kind,
            recorded_path: record.recorded_path,
            candidates: record.candidates,
            authorized_at: rfc3339(record.authorized_at),
            current_path: record.current_path,
            head_commit: evidence.head_commit,
            paths: evidence
                .paths
                .into_iter()
                .map(|item| {
                    let (entry, blob_sha) = match item.entry {
                        Some(RemoteEntry::Absent) => ("absent".to_string(), None),
                        Some(RemoteEntry::File { blob_sha }) => {
                            ("file".to_string(), Some(blob_sha))
                        }
                        Some(RemoteEntry::NotAFile { kind }) => (kind, None),
                        None => ("unknown".to_string(), None),
                    };
                    AuditPathEntry {
                        role: item.role,
                        destination: item.destination,
                        path: item.path,
                        commit: item.commit,
                        entry,
                        blob_sha,
                        candidate: item.candidate,
                        history: item
                            .history
                            .into_iter()
                            .map(|commit| AuditCommit {
                                sha: commit.sha,
                                date: commit.date,
                                message: commit.message,
                            })
                            .collect(),
                        history_truncated: item.history_truncated,
                        history_since: rfc3339(item.history_since),
                    }
                })
                .collect(),
            candidate_seen: evidence.candidate_seen.map(|seen| AuditSighting {
                path: seen.path,
                commit: seen.commit,
                blob_sha: seen.blob_sha,
                at_head: seen.at_head,
            }),
            candidate_status,
            candidate_unknown: evidence.candidate_unknown,
            evidence_errors: evidence.errors,
        }
    }
}

/// What a confirmation did.
#[derive(Debug, Clone, Serialize)]
pub struct AuditAction {
    /// `found` or `absent`.
    pub action: &'static str,
    pub publish_record_id: i64,
    /// `confirmed` or `refused` (nothing written).
    pub result: &'static str,
    pub path: Option<String>,
    pub receipt_target: Option<String>,
    pub commit_sha: Option<String>,
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublishAuditCommandSummary {
    pub records: Vec<AuditEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action: Option<AuditAction>,
    /// The records were printed before the confirmation was recorded
    /// (pretty output): the summary does not print them again.
    #[serde(skip)]
    pub evidence_printed: bool,
}

impl CommandSummary for PublishAuditCommandSummary {
    fn exit_code(&self) -> ExitCode {
        if self
            .action
            .as_ref()
            .is_some_and(|action| action.result == "refused")
        {
            ExitCode::RuntimeError
        } else {
            ExitCode::Success
        }
    }

    fn errors(&self) -> Vec<RenderedError> {
        self.action
            .iter()
            .filter_map(|action| {
                action.refusal.as_ref().map(|refusal| RenderedError {
                    kind: "publish_audit_refused".to_string(),
                    message: refusal.clone(),
                })
            })
            .collect()
    }

    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        if !self.evidence_printed {
            if self.records.is_empty() && self.action.is_none() {
                writeln!(writer, "No failed-unknown publish records.")?;
            }
            for record in &self.records {
                render_record(writer, record)?;
            }
        }
        if let Some(action) = &self.action {
            writeln!(writer)?;
            match action.result {
                "confirmed" => match action.action {
                    "found" => writeln!(
                        writer,
                        "Confirmed found: record {} published at {} (commit {}).",
                        action.publish_record_id,
                        action.receipt_target.as_deref().unwrap_or(""),
                        action.commit_sha.as_deref().unwrap_or("")
                    )?,
                    _ => writeln!(
                        writer,
                        "Confirmed absent: record {} no longer holds its articles.",
                        action.publish_record_id
                    )?,
                },
                _ => writeln!(
                    writer,
                    "Refused ({}): {}",
                    action.action,
                    action.refusal.as_deref().unwrap_or("")
                )?,
            }
        }
        Ok(())
    }
}

fn render_record(writer: &mut dyn Write, record: &AuditEntry) -> io::Result<()> {
    writeln!(
        writer,
        "Record {} [{}] {} — {} ({})",
        record.publish_record_id, record.category, record.report_date, record.kind, record.state
    )?;
    if let Some(error) = &record.last_error {
        writeln!(writer, "  last error:     {error}")?;
    }
    writeln!(
        writer,
        "  destination:    {}",
        record.remote_target.as_deref().unwrap_or("none")
    )?;
    match &record.recorded_path {
        Some(path) => writeln!(
            writer,
            "  recorded write: {path} (candidates: {}; first authorised {})",
            record.candidates.join(", "),
            record.authorized_at.as_deref().unwrap_or("unknown")
        )?,
        None => writeln!(writer, "  recorded write: none (legacy)")?,
    }
    writeln!(
        writer,
        "  current path:   {}",
        record.current_path.as_deref().unwrap_or("unknown")
    )?;
    if let Some(head) = &record.head_commit {
        writeln!(writer, "  pinned head:    {head}")?;
    }
    for item in &record.paths {
        let candidate = match item.candidate {
            Some(true) => ", one of the candidates",
            Some(false) => ", none of the candidates",
            None => "",
        };
        let entry = match item.entry.as_str() {
            "unknown" => "unknown (could not check)",
            entry => entry,
        };
        writeln!(
            writer,
            "  [{}] {} {} at commit {}: {}{}{}",
            item.role,
            item.destination,
            item.path,
            item.commit,
            entry,
            item.blob_sha
                .as_deref()
                .map(|blob| format!(" (blob {blob})"))
                .unwrap_or_default(),
            candidate
        )?;
        for commit in &item.history {
            writeln!(
                writer,
                "    commit {} {} {}",
                commit.sha,
                commit.date.as_deref().unwrap_or(""),
                commit.message
            )?;
        }
        if item.history_truncated {
            writeln!(writer, "    (more commits touched this path)")?;
        }
    }
    if !record.candidates.is_empty() {
        match &record.candidate_seen {
            Some(seen) => writeln!(
                writer,
                "  candidate seen: {} at {} commit {}{}",
                seen.blob_sha,
                seen.path,
                seen.commit,
                if seen.at_head {
                    " (head)"
                } else {
                    " (history)"
                }
            )?,
            None if record.candidate_unknown => {
                writeln!(writer, "  candidate seen: unknown (could not check)")?
            }
            None => writeln!(writer, "  candidate seen: no")?,
        }
    }
    for error in &record.evidence_errors {
        writeln!(writer, "  evidence error: {error}")?;
    }
    Ok(())
}

/// R8 P6: the evidence of a confirmation, printed and flushed before it is
/// recorded (pretty output only).
fn print_evidence(writer: &mut dyn Write, record: AuditEntry, about_to: &str) -> io::Result<()> {
    render_record(writer, &record)?;
    writeln!(writer, "  about to record: {about_to}")?;
    writer.flush()
}

pub async fn run(
    cli: &Cli,
    args: &PublishAuditArgs,
) -> Result<PublishAuditCommandSummary, CliError> {
    run_with_writer(cli, args, &mut io::stdout()).await
}

/// [`run`] with the evidence of a confirmation written to `evidence`
/// (stdout in production) before it is recorded.
pub async fn run_with_writer(
    cli: &Cli,
    args: &PublishAuditArgs,
    evidence: &mut dyn Write,
) -> Result<PublishAuditCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let categories: Vec<CategoryConfig> = loaded.categories_filtered().cloned().collect();
    let path_templates = categories
        .iter()
        .filter_map(|category| {
            loaded
                .effective_for_category(&category.category.key)
                .map(|effective| {
                    (
                        category.category.key.clone(),
                        effective.path_template.clone(),
                    )
                })
        })
        .collect::<HashMap<_, _>>();
    let flow = |pool: &rss_ai_news_storage::StoragePool| {
        build_publish_deps(&loaded, pool, false).map(PublishFlow::new)
    };

    let (action, id, runtime_action) = match (args.found, args.absent) {
        (Some(id), _) => (
            "found",
            id,
            RuntimeAction::Found {
                path: args.path.as_deref(),
                target: args.target.as_deref(),
                commit: args.commit.as_deref(),
            },
        ),
        (None, Some(id)) => ("absent", id, RuntimeAction::Absent),
        (None, None) => {
            // R9 Q10: the listing writes nothing, so it opens storage
            // read-only: no migration, no config rotation.
            let pool = open_read_storage(&loaded).await?;
            let records = flow(&pool)?
                .audit(cli.category.as_deref(), &path_templates)
                .await?
                .into_iter()
                .map(AuditEntry::from)
                .collect();
            return Ok(PublishAuditCommandSummary {
                records,
                action: None,
                evidence_printed: false,
            });
        }
    };
    let pool = open_write_storage(&loaded).await?;
    let flow = flow(&pool)?;
    let request = AuditRequest {
        id,
        category_key: cli.category.as_deref(),
        action: runtime_action,
    };
    let refused =
        |record: AuditRecord, refusal: String, evidence_printed: bool| PublishAuditCommandSummary {
            records: if record.category_key.is_empty() {
                Vec::new()
            } else {
                vec![record.into()]
            },
            action: Some(AuditAction {
                action,
                publish_record_id: id,
                result: "refused",
                path: None,
                receipt_target: None,
                commit_sha: None,
                refusal: Some(refusal),
            }),
            evidence_printed,
        };
    let prepared = match flow.audit_prepare(&request, &path_templates).await? {
        AuditPlan::Ready(prepared) => prepared,
        AuditPlan::Refused { record, refusal } => {
            return Ok(refused(record, refusal.describe(), false));
        }
    };
    let pretty = cli.output_format == OutputFormat::Pretty;
    if pretty {
        // Nothing is recorded unless the operator could see the evidence.
        print_evidence(
            evidence,
            prepared.record.clone().into(),
            &prepared.describe(),
        )
        .map_err(CliError::Io)?;
    }
    Ok(match flow.audit_commit(*prepared).await? {
        AuditConfirm::Confirmed(confirmed) => PublishAuditCommandSummary {
            records: vec![confirmed.record.into()],
            action: Some(AuditAction {
                action,
                publish_record_id: id,
                result: "confirmed",
                path: confirmed.path,
                receipt_target: confirmed.receipt_target,
                commit_sha: confirmed.commit_sha,
                refusal: None,
            }),
            evidence_printed: pretty,
        },
        AuditConfirm::Refused { record, refusal } => refused(record, refusal.describe(), pretty),
    })
}

#[cfg(test)]
mod tests {
    use rss_ai_news_runtime::{AuditEvidence, PathEvidence};

    use super::*;

    /// R9 Q10 (a): a path that could not be read is `unknown`, never
    /// `absent`, in JSON and in the pretty text; a failed candidate lookup
    /// is `candidate_unknown` and "unknown (could not check)", not "no".
    #[test]
    fn unread_evidence_is_shown_as_unknown() {
        let record = AuditRecord {
            id: 7,
            category_key: "ai".to_string(),
            report_date: "2026-04-28".to_string(),
            state: "failed".to_string(),
            last_error: None,
            remote_target: Some("owner/repo:main".to_string()),
            recorded_path: Some("reports/ai.md".to_string()),
            candidates: vec!["5bd1e5c0a5e6b0f6d7f3c1aa7c84b25f7e5ef1c2".to_string()],
            authorized_at: None,
            current_path: Some("reports/ai.md".to_string()),
            evidence: AuditEvidence {
                head_commit: Some("1111111111111111111111111111111111111111".to_string()),
                paths: vec![PathEvidence {
                    role: "current",
                    destination: "owner/repo:main".to_string(),
                    path: "reports/ai.md".to_string(),
                    commit: "1111111111111111111111111111111111111111".to_string(),
                    entry: None,
                    candidate: None,
                    history: Vec::new(),
                    history_truncated: false,
                    history_since: None,
                }],
                candidate_seen: None,
                candidate_unknown: true,
                errors: vec!["current path reports/ai.md: unavailable".to_string()],
            },
        };

        let entry = AuditEntry::from(record);
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["paths"][0]["entry"], "unknown");
        assert_eq!(json["candidate_unknown"], true);
        assert_eq!(json["candidate_status"], "unknown");
        let mut pretty = Vec::new();
        render_record(&mut pretty, &entry).unwrap();
        let pretty = String::from_utf8(pretty).unwrap();
        assert!(pretty.contains(": unknown (could not check)"), "{pretty}");
        assert!(
            pretty.contains("candidate seen: unknown (could not check)"),
            "{pretty}"
        );
        assert!(!pretty.contains("absent"), "{pretty}");
        assert!(!pretty.contains("candidate seen: no"), "{pretty}");
    }
}
