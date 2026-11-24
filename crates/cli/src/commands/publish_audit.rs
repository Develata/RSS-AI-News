//! `publish-audit` (R7 L3, ADR 0012 §3): the failed-unknown publish records,
//! with read-only evidence from the destination, and an operator's
//! confirmation of one record's outcome (`--found <ID> [--path <P>]`,
//! `--absent <ID>`).

use std::collections::HashMap;
use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig};
use rss_ai_news_runtime::{AuditConfirm, AuditRecord, PublishFlow};
use serde::Serialize;

use crate::{
    args::{Cli, PublishAuditArgs},
    context_factory::{build_publish_deps, open_write_storage},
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

#[derive(Debug, Clone, Serialize)]
pub struct AuditEntry {
    pub publish_record_id: i64,
    pub category: String,
    pub report_date: String,
    pub last_error: Option<String>,
    pub remote_target: Option<String>,
    /// `legacy` (no recorded write: an operator must confirm it) or
    /// `recorded`.
    pub kind: &'static str,
    pub recorded_path: Option<String>,
    pub candidates: Vec<String>,
    pub current_path: Option<String>,
    pub head_commit: Option<String>,
    pub current_path_exists: Option<bool>,
    pub current_path_blob: Option<String>,
    pub recorded_path_blob: Option<String>,
    pub candidate_at_recorded_path: Option<bool>,
    pub commits: Vec<AuditCommit>,
    pub evidence_errors: Vec<String>,
}

impl From<AuditRecord> for AuditEntry {
    fn from(record: AuditRecord) -> Self {
        let kind = if record.is_legacy() {
            "legacy"
        } else {
            "recorded"
        };
        let evidence = record.evidence;
        Self {
            publish_record_id: record.id,
            category: record.category_key,
            report_date: record.report_date,
            last_error: record.last_error,
            remote_target: record.remote_target,
            kind,
            recorded_path: record.recorded_path,
            candidates: record.candidates,
            current_path: record.current_path,
            head_commit: evidence.head_commit,
            current_path_exists: evidence.current_path_exists,
            current_path_blob: evidence.current_path_blob,
            recorded_path_blob: evidence.recorded_path_blob,
            candidate_at_recorded_path: evidence.candidate_at_recorded_path,
            commits: evidence
                .commits
                .into_iter()
                .map(|commit| AuditCommit {
                    sha: commit.sha,
                    date: commit.date,
                    message: commit.message,
                })
                .collect(),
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
        if self.records.is_empty() {
            writeln!(writer, "No failed-unknown publish records.")?;
        }
        for record in &self.records {
            render_record(writer, record)?;
        }
        if let Some(action) = &self.action {
            writeln!(writer)?;
            match action.result {
                "confirmed" => match action.action {
                    "found" => writeln!(
                        writer,
                        "Confirmed found: record {} published at {} (commit {}).",
                        action.publish_record_id,
                        action.path.as_deref().unwrap_or(""),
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
        "Record {} [{}] {} — {}",
        record.publish_record_id, record.category, record.report_date, record.kind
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
            "  recorded write: {path} (candidates: {})",
            record.candidates.join(", ")
        )?,
        None => writeln!(writer, "  recorded write: none (legacy)")?,
    }
    writeln!(
        writer,
        "  current path:   {}",
        record.current_path.as_deref().unwrap_or("unknown")
    )?;
    if let Some(head) = &record.head_commit {
        writeln!(writer, "  head:           {head}")?;
    }
    if let Some(exists) = record.current_path_exists {
        writeln!(
            writer,
            "  at current path: {}",
            if exists {
                format!(
                    "file, blob {}",
                    record.current_path_blob.as_deref().unwrap_or("")
                )
            } else {
                "no file".to_string()
            }
        )?;
    }
    if let Some(at) = record.candidate_at_recorded_path {
        writeln!(
            writer,
            "  at recorded path: {}",
            if at {
                "one of the candidates"
            } else {
                "none of the candidates"
            }
        )?;
    }
    for commit in &record.commits {
        writeln!(
            writer,
            "  commit {} {} {}",
            commit.sha,
            commit.date.as_deref().unwrap_or(""),
            commit.message
        )?;
    }
    for error in &record.evidence_errors {
        writeln!(writer, "  evidence error: {error}")?;
    }
    Ok(())
}

pub async fn run(
    cli: &Cli,
    args: &PublishAuditArgs,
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
    let pool = open_write_storage(&loaded).await?;
    let ctx = build_publish_deps(&loaded, &pool, false)?;
    let flow = PublishFlow::new(ctx);

    let confirmation = match (args.found, args.absent) {
        (Some(id), _) => Some((
            "found",
            id,
            flow.audit_confirm_found(id, args.path.as_deref(), &path_templates)
                .await?,
        )),
        (None, Some(id)) => Some((
            "absent",
            id,
            flow.audit_confirm_absent(id, &path_templates).await?,
        )),
        (None, None) => None,
    };
    let Some((action, id, confirmation)) = confirmation else {
        let records = flow
            .audit(cli.category.as_deref(), &path_templates)
            .await?
            .into_iter()
            .map(AuditEntry::from)
            .collect();
        return Ok(PublishAuditCommandSummary {
            records,
            action: None,
        });
    };
    Ok(match confirmation {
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
        },
        AuditConfirm::Refused { record, refusal } => PublishAuditCommandSummary {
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
                refusal: Some(refusal.describe()),
            }),
        },
    })
}
