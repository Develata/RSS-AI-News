use rss_ai_news_config as config;
use rss_ai_news_runtime::{PublishFlow, RuntimeError};
use rss_ai_news_storage::{PublishRecordRepo, PublishRecordRepository};

use super::{PublishCommandSummary, StageVerdict, stage};
use crate::{
    args::Cli,
    context_factory::{build_publish_deps, build_write_pool, open_read_storage},
    error::CliError,
};

pub(super) async fn run(
    cli: &Cli,
    id: i64,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let db = open_read_storage(&loaded).await?;
    let record = PublishRecordRepo::new_with_storage(db.clone())
        .find_by_id(id)
        .await?
        .ok_or_else(|| RuntimeError::PublishResumeRefused {
            id,
            reason: "record does not exist".into(),
        })?;
    let local_only = record.remote_target.is_none();
    let receipt = if matches!(
        record.state.as_str(),
        "published_local" | "published_remote"
    ) {
        // A historical receipt remains available after credentials or categories change.
        let flow = PublishFlow::new(build_publish_deps(&loaded, &db, true)?);
        flow.resume_record(id).await?
    } else {
        if !loaded
            .categories
            .iter()
            .any(|category| category.category.key == record.category_key)
        {
            return Err(RuntimeError::PublishResumeRefused {
                id,
                reason: format!(
                    "the original category {:?} is absent from the configuration",
                    record.category_key
                ),
            }
            .into());
        }
        drop(db);
        // Recovery concerns this record alone. The read opener has checked
        // migrations. Recheck the writer without rotating the active configuration.
        let writer = build_write_pool(&loaded).await?;
        rss_ai_news_storage::ensure_migration_state_exact(&writer).await?;
        let flow = PublishFlow::new(build_publish_deps(&loaded, &writer, local_only)?)
            .with_metrics(metrics);
        flow.resume_record(id).await?
    };
    let row = receipt.record;
    Ok(PublishCommandSummary {
        category: row.category_key,
        date: row.report_date,
        render_version: row.render_version,
        publish_record_id: row.id,
        mode: if local_only { "local" } else { "remote" }.into(),
        items: receipt.items,
        local_path: row.local_path,
        remote_target: row.remote_target,
        commit_sha: row.commit_sha,
        stages: vec![stage(
            "resume",
            &format!(
                "{} → {} ({})",
                receipt.started_from, row.state, receipt.outcome
            ),
            StageVerdict::Ok,
        )],
        forced: false,
        from_record: None,
    })
}
