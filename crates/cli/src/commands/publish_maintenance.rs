//! `publish-maintenance` (R10-3, Develata's F2): the publish maintenance
//! alone — reclaim expired publish leases, sweep exhausted records, and
//! complete the pending local renames with the same rename, final mode,
//! fsync and content check as every publish stage entry — on write storage.
//! It then lists every `local_pending_rename` still recorded, at any age;
//! any left makes it exit 1. The rollback runbook runs it, with every
//! writer stopped and one publish lease waited, before the export.

use std::io::{self, Write};

use rss_ai_news_config as config;
use rss_ai_news_runtime::{PendingRenameLeft, PublishFlow};
use serde::Serialize;

use crate::{
    args::Cli,
    context_factory::{build_publish_deps, open_write_storage},
    error::CliError,
    exit_code::ExitCode,
    output::{CommandSummary, RenderedError},
};

/// One pending local rename left after the maintenance.
#[derive(Debug, Clone, Serialize)]
pub struct PendingRenameEntry {
    pub publish_record_id: i64,
    /// The report's path P.
    /// null = the record holds no `local_path` (R11-4).
    pub local_path: Option<String>,
    pub temp_path: String,
    /// `within_lease`, `not_taken`, `report_missing` or `failed`.
    pub reason: &'static str,
    pub detail: String,
    /// `rss-ai-news rebuild-report --publish-id <id> --output <P>` when the
    /// report must be regenerated (`report_missing`).
    pub hint: Option<String>,
}

impl PendingRenameEntry {
    /// P as printed: `(no local_path)` when none is recorded.
    fn shown_path(&self) -> &str {
        self.local_path.as_deref().unwrap_or("(no local_path)")
    }
}

impl From<PendingRenameLeft> for PendingRenameEntry {
    fn from(left: PendingRenameLeft) -> Self {
        Self {
            reason: left.kind(),
            detail: left.describe(),
            hint: left.rebuild_hint(),
            publish_record_id: left.publish_record_id,
            local_path: left.local_path,
            temp_path: left.temp_path,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PublishMaintenanceCommandSummary {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub retired_snapshot_ids: Vec<i64>,
    pub pending_renames_left: Vec<PendingRenameEntry>,
}

impl CommandSummary for PublishMaintenanceCommandSummary {
    fn exit_code(&self) -> ExitCode {
        if self.pending_renames_left.is_empty() {
            ExitCode::Success
        } else {
            ExitCode::RuntimeError
        }
    }

    fn errors(&self) -> Vec<RenderedError> {
        self.pending_renames_left
            .iter()
            .map(|left| RenderedError {
                kind: "publish_local_rename_pending".to_string(),
                message: format!(
                    "publish record {}: {}: {}",
                    left.publish_record_id,
                    left.shown_path(),
                    left.detail
                ),
            })
            .collect()
    }

    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        if !self.retired_snapshot_ids.is_empty() {
            writeln!(
                writer,
                "Retired stale pre-delivery snapshots {:?}",
                self.retired_snapshot_ids
            )?;
        }
        if self.pending_renames_left.is_empty() {
            return writeln!(
                writer,
                "Publish maintenance done: no pending local renames left."
            );
        }
        writeln!(
            writer,
            "Publish maintenance done: {} pending local rename(s) left:",
            self.pending_renames_left.len()
        )?;
        for left in &self.pending_renames_left {
            writeln!(
                writer,
                "  record {} {} ({}): {}",
                left.publish_record_id,
                left.shown_path(),
                left.reason,
                left.detail
            )?;
            if let Some(hint) = &left.hint {
                writeln!(writer, "    hint: {hint}")?;
            }
        }
        Ok(())
    }
}

pub async fn run(cli: &Cli) -> Result<PublishMaintenanceCommandSummary, CliError> {
    run_with_metrics(cli, None).await
}

pub(super) async fn run_with_metrics(
    cli: &Cli,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishMaintenanceCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let pool = open_write_storage(&loaded).await?;
    // Local renames only: no remote target is needed or contacted.
    let ctx = build_publish_deps(&loaded, &pool, true)?;
    let flow = PublishFlow::new(ctx).with_metrics(metrics);
    let left = flow.publish_maintenance().await?;
    let mut retired_snapshot_ids = Vec::new();
    if let Some(hours) = loaded.app.publish.stale_snapshot_hours {
        for category in loaded.categories_filtered() {
            retired_snapshot_ids.extend(
                flow.retire_stale_snapshots(
                    &category.category.key,
                    &loaded.app.publish.target_timezone,
                    hours,
                    None,
                )
                .await?,
            );
        }
    }
    Ok(PublishMaintenanceCommandSummary {
        retired_snapshot_ids,
        pending_renames_left: left.into_iter().map(PendingRenameEntry::from).collect(),
    })
}
