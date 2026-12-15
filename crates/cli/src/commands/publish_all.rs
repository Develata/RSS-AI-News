use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig, LoadedConfig};
use rss_ai_news_domain::error::ClassifiedError;
use rss_ai_news_runtime::{
    PublishFlow, PublishInitOptions, PublishInitOutcome, PublishRemoteBatchItemOptions,
    PublishRemoteBatchOptions, RuntimeError,
    flows::publish::{
        ForceRenderTrace, PublishRuleVersions, ReportPathSpec, bootstrap_publish_rule_versions,
        check_report_path_collisions, default_report_date,
    },
};
use rss_ai_news_storage::StoragePool;
use serde::Serialize;
use time::OffsetDateTime;

use crate::{
    args::{Cli, PublishArgs},
    commands::{
        backfill::parse_date_start,
        publish::{
            PublishStageOutcome, StageVerdict, run_local_stages, stage, stage_errors, stage_trail,
            stages_exit_code,
        },
    },
    context_factory::{build_publish_deps, open_write_storage},
    error::CliError,
    exit_code::ExitCode,
    output::{CommandSummary, RenderedError},
};

#[derive(Debug, Clone, Serialize)]
pub struct PublishAllCommandSummary {
    pub date: String,
    pub render_version: i64,
    pub mode: String,
    pub categories: Vec<PublishAllCategorySummary>,
    pub commit_sha: Option<String>,
    pub forced: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublishAllCategorySummary {
    pub category: String,
    pub publish_record_id: i64,
    pub items: u32,
    pub local_path: Option<String>,
    pub commit_sha: Option<String>,
    pub remote_target: Option<String>,
    pub stages: Vec<PublishStageOutcome>,
}

impl CommandSummary for PublishAllCommandSummary {
    fn exit_code(&self) -> ExitCode {
        stages_exit_code(self.categories.iter().flat_map(|category| &category.stages))
    }

    fn errors(&self) -> Vec<RenderedError> {
        self.categories
            .iter()
            .flat_map(|category| stage_errors(&category.category, &category.stages))
            .collect()
    }

    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        if self.exit_code() == ExitCode::Success {
            writeln!(writer, "Publish-all completed:")?;
        } else {
            writeln!(writer, "Publish-all failed:")?;
        }
        writeln!(writer, "  Date:       {}", self.date)?;
        writeln!(writer, "  Categories: {}", self.categories.len())?;
        writeln!(
            writer,
            "  Items:      {}",
            self.categories
                .iter()
                .map(|category| category.items)
                .sum::<u32>()
        )?;
        if let Some(commit) = &self.commit_sha {
            writeln!(writer, "  Commit:     {commit}")?;
        }
        for category in &self.categories {
            writeln!(
                writer,
                "  - {:<12} {:>3} items  {}",
                category.category,
                category.items,
                stage_trail(&category.stages)
            )?;
            if let Some(path) = &category.local_path {
                writeln!(writer, "    {path}")?;
            }
        }
        Ok(())
    }
}

pub async fn run(cli: &Cli, args: &PublishArgs) -> Result<PublishAllCommandSummary, CliError> {
    run_with_metrics(cli, args, None).await
}

pub(super) async fn run_with_metrics(
    cli: &Cli,
    args: &PublishArgs,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishAllCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    // Everything that can refuse the run (incl. the real-date path collision
    // check) happens before storage is opened: opening it migrates the
    // database and rotates the active config row (R1-P-S7).
    let date = preflight(&loaded, args)?;
    let pool = open_write_storage(&loaded).await?;
    run_loaded(&loaded, &pool, args, &date, metrics).await
}

/// Config / argument checks for publish-all, run before storage is opened.
/// Returns the run's report date, computed once here and passed to
/// [`run_loaded`]: `--date`, else the date of now in the effective target
/// timezone (B12). The real paths of every selected category are rendered for
/// that date and checked for collisions (validate-config only checks one
/// sample date).
pub(crate) fn preflight(loaded: &LoadedConfig, args: &PublishArgs) -> Result<String, CliError> {
    config::validate::run_command_checks(
        loaded,
        config::validate::CommandKind::Publish,
        &config::validate::CommandFlags {
            local_only: args.local_only,
        },
    )?;
    let categories = loaded
        .categories_filtered()
        .cloned()
        .collect::<Vec<CategoryConfig>>();
    if categories.is_empty() {
        return Err(CliError::Runtime(RuntimeError::Config(
            "no categories selected".to_string(),
        )));
    }
    let date = match &args.date {
        Some(date) => {
            let _ = parse_date_start(Some(date))?;
            date.clone()
        }
        None => default_report_date(
            OffsetDateTime::now_utc(),
            &loaded.app.publish.target_timezone,
        )?,
    };
    let path_templates = categories
        .iter()
        .map(|category| {
            loaded
                .effective_for_category(&category.category.key)
                .map(|effective| {
                    (
                        category.category.key.as_str(),
                        effective.path_template.clone(),
                    )
                })
                .ok_or_else(|| {
                    CliError::Runtime(RuntimeError::Config(format!(
                        "category {} not found in loaded config",
                        category.category.key
                    )))
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let path_specs = path_templates
        .iter()
        .map(|(category_key, path_template)| ReportPathSpec {
            category_key,
            path_template,
        })
        .collect::<Vec<_>>();
    check_report_path_collisions(&path_specs, &date)?;
    Ok(date)
}

/// Publishes every selected category on an already loaded config and opened
/// pool, for the `date` [`preflight`] returned.
pub(crate) async fn run_loaded(
    loaded: &LoadedConfig,
    pool: &StoragePool,
    args: &PublishArgs,
    date: &str,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishAllCommandSummary, CliError> {
    let date = date.to_string();
    let categories = loaded
        .categories_filtered()
        .cloned()
        .collect::<Vec<CategoryConfig>>();
    let ctx = build_publish_deps(loaded, pool, args.local_only)?;
    let rule_version_repo = rss_ai_news_storage::RuleVersionRepo::new_with_storage(pool.clone());
    let flow = PublishFlow::new(ctx.clone()).with_metrics(metrics.clone());
    // R9 Q6: before any category can end early on a terminal record.
    flow.run_maintenance().await;
    let mode = if args.local_only || ctx.publish_target_remote.is_none() {
        "local"
    } else {
        "remote"
    };
    let PublishRuleVersions {
        render_version,
        selection_policy_version,
    } = bootstrap_publish_rule_versions(
        &rule_version_repo,
        args.force.then_some(ForceRenderTrace {
            scope: "all",
            report_date: &date,
            run_id: &ctx.run.run_id,
        }),
    )
    .await?;

    let mut summaries = Vec::with_capacity(categories.len());
    let mut remote_items = Vec::new();
    let generated_at = OffsetDateTime::now_utc();

    // A category-level init failure or conflict is recorded in that category's
    // summary (verdict failed → exit 1) instead of aborting: categories are
    // independent, and results already stored locally must still reach the
    // remote batch below.
    for category in &categories {
        if args.date.is_none() && !args.force {
            super::publish::retire_for_schedule(&flow, loaded, category, &date).await;
        }
        let mut stages = Vec::new();
        let (freeze, render) =
            super::publish::publication_options(loaded, category, &date, generated_at)?;
        let init = match flow
            .init_with_render_options(
                PublishInitOptions {
                    category_key: category.category.key.clone(),
                    report_date: date.clone(),
                    target_timezone: loaded.app.publish.target_timezone.clone(),
                    render_version,
                    selection_policy_version,
                    // The target's own identity (`owner/repo:branch`) is what the
                    // remote stage compares against before sending (target drift guard).
                    remote_target: ctx
                        .publish_target_remote
                        .as_ref()
                        .filter(|_| mode == "remote")
                        .and_then(|target| target.target_identity()),
                },
                &render,
            )
            .await
        {
            Ok(init) => init,
            Err(error) => {
                tracing::error!(
                    category_key = %category.category.key,
                    "publish init failed: {error}"
                );
                stages.push(stage(
                    "init",
                    &format!("error:{}", error.error_kind()),
                    StageVerdict::Failed,
                ));
                summaries.push(category_summary(category, 0, 0, None, None, None, stages));
                continue;
            }
        };
        let (publish_record_id, state) = match init {
            PublishInitOutcome::Created { publish_record_id } => {
                stages.push(stage("init", "created", StageVerdict::Ok));
                (publish_record_id, "pending".to_string())
            }
            PublishInitOutcome::AlreadyExists {
                publish_record_id,
                state,
            } => {
                stages.push(stage(
                    "init",
                    &format!("already_exists:{state}"),
                    StageVerdict::Ok,
                ));
                (publish_record_id, state)
            }
        };
        if state == "failed" {
            // Terminal record for this (category, date); `--force` re-publishes.
            stages.push(stage("conflict", "record_failed", StageVerdict::Failed));
            summaries.push(category_summary(
                category,
                publish_record_id,
                0,
                None,
                None,
                None,
                stages,
            ));
            continue;
        }

        let local = run_local_stages(
            &flow,
            publish_record_id,
            &state,
            freeze,
            render.clone(),
            || super::screening::for_publish(loaded, category, pool),
            &mut stages,
        )
        .await;
        let items = local.items;
        let local_path = local.local_path;
        if !local.completed {
            summaries.push(category_summary(
                category,
                publish_record_id,
                items,
                local_path,
                None,
                None,
                stages,
            ));
            continue;
        }

        if mode == "remote"
            && matches!(
                state.as_str(),
                "pending" | "snapshot_frozen" | "rendered" | "stored_local"
            )
        {
            remote_items.push(PublishRemoteBatchItemOptions {
                publish_record_id,
                category_display_name: render.category_display_name,
                report_title: render.report_title,
                generated_at,
                path_template: render.path_template,
            });
        }
        summaries.push(category_summary(
            category,
            publish_record_id,
            items,
            local_path,
            None,
            None,
            stages,
        ));
    }

    let mut commit_sha = None;
    if mode == "remote" && !remote_items.is_empty() {
        let batch = flow
            .publish_remote_batch(PublishRemoteBatchOptions {
                items: remote_items,
            })
            .await;
        commit_sha = batch.commit_sha;
        for remote in batch.items {
            if let Some(summary) = summaries
                .iter_mut()
                .find(|summary| summary.publish_record_id == remote.publish_record_id)
            {
                summary.stages.push(stage(
                    "publish_remote_batch",
                    &format!("{:?}", remote.status),
                    StageVerdict::of_remote(&remote.status),
                ));
                summary.items = summary.items.max(remote.item_count);
                summary.commit_sha = remote.commit_sha;
                summary.remote_target = remote.remote_target;
            }
            if StageVerdict::of_remote(&remote.status) == StageVerdict::Failed {
                // 结果进 summary（verdict=failed → exit 1）；是否重试由状态机
                // 和下一轮调度决定。
                tracing::warn!(
                    publish_record_id = remote.publish_record_id,
                    status = ?remote.status,
                    "remote batch publish item did not reach published_remote"
                );
            }
        }
    }

    for category in &summaries {
        super::publish::record_category_result(
            metrics.as_deref(),
            &category.category,
            &category.stages,
        );
    }
    Ok(PublishAllCommandSummary {
        date,
        render_version,
        mode: mode.to_string(),
        categories: summaries,
        commit_sha,
        forced: args.force,
    })
}

#[allow(clippy::too_many_arguments)]
fn category_summary(
    category: &CategoryConfig,
    publish_record_id: i64,
    items: u32,
    local_path: Option<String>,
    commit_sha: Option<String>,
    remote_target: Option<String>,
    stages: Vec<PublishStageOutcome>,
) -> PublishAllCategorySummary {
    PublishAllCategorySummary {
        category: category.category.key.clone(),
        publish_record_id,
        items,
        local_path,
        commit_sha,
        remote_target,
        stages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn crossing_midnight_does_not_retire_the_preflight_report_date() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("categories")).unwrap();
        fs::write(
            root.join("app.toml"),
            include_str!("../../../../configs/app.toml.example"),
        )
        .unwrap();
        fs::write(
            root.join("categories/ai.toml"),
            include_str!("../../../../configs/categories/ai.toml.example"),
        )
        .unwrap();
        let mut loaded = config::load_skip_env_checks(root, None, Default::default()).unwrap();
        loaded.app.publish.local_output_dir = root.join("reports");
        loaded.app.publish.stale_snapshot_hours = std::num::NonZeroU32::new(1);
        let timezone = "Asia/Shanghai";
        loaded.app.publish.target_timezone = timezone.into();
        let sqlite = rss_ai_news_storage::build_sqlite_pool(&root.join("test.db"), 1, 5000)
            .await
            .unwrap();
        let pool = StoragePool::Sqlite(sqlite.clone());
        rss_ai_news_storage::run_migrations(&pool).await.unwrap();
        sqlx::raw_sql(include_str!(
            "../../../storage/tests/fixtures/v0.7.1/business.sql"
        ))
        .execute(&sqlite)
        .await
        .unwrap();

        // Preflight selected yesterday before midnight. Maintenance runs after midnight.
        let now = OffsetDateTime::now_utc();
        let earlier = now - time::Duration::days(1);
        let date = default_report_date(earlier, timezone).unwrap();
        sqlx::query(
            "UPDATE publish_records SET target_timezone=?,report_date=?,
                     snapshot_frozen_at=?,updated_at=? WHERE id=100",
        )
        .bind(timezone)
        .bind(&date)
        .bind(earlier)
        .bind(earlier)
        .execute(&sqlite)
        .await
        .unwrap();
        let args = PublishArgs {
            local_only: true,
            ..Default::default()
        };
        let state = || {
            sqlx::query_scalar::<_, String>("SELECT state FROM publish_records WHERE id=100")
                .fetch_one(&sqlite)
        };
        run_loaded(&loaded, &pool, &args, &date, None)
            .await
            .unwrap();
        assert_eq!(state().await.unwrap(), "snapshot_frozen");
        let next = default_report_date(now, timezone).unwrap();
        run_loaded(&loaded, &pool, &args, &next, None)
            .await
            .unwrap();
        assert_eq!(state().await.unwrap(), "failed");
        let reason: String =
            sqlx::query_scalar("SELECT last_error_kind FROM publish_records WHERE id=100")
                .fetch_one(&sqlite)
                .await
                .unwrap();
        assert_eq!(reason, "stale_snapshot");
    }
}
