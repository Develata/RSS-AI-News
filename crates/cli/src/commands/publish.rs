mod resume;

use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig};
use rss_ai_news_runtime::{
    PublishFlow, PublishFreezeOptions, PublishFreezeStatus, PublishInitOptions, PublishInitOutcome,
    PublishRemoteOptions, PublishRemoteStatus, PublishRenderOptions, PublishRenderStatus,
    PublishStoreLocalOptions, PublishStoreLocalStatus, RuntimeError,
    flows::publish::{
        ForceRenderTrace, PublishRuleVersions, bootstrap_publish_rule_versions, default_report_date,
    },
    flows::screening::ScreeningPlan,
};
use serde::Serialize;
use time::OffsetDateTime;

use crate::{
    args::{Cli, PublishOneArgs},
    commands::backfill::parse_date_start,
    context_factory::{build_publish_deps, open_write_storage},
    error::CliError,
    exit_code::ExitCode,
    output::{CommandSummary, RenderedError},
};

#[derive(Debug, Clone, Serialize)]
pub struct PublishCommandSummary {
    pub category: String,
    pub date: String,
    pub render_version: i64,
    pub publish_record_id: i64,
    pub mode: String,
    pub items: u32,
    pub local_path: Option<String>,
    pub commit_sha: Option<String>,
    pub remote_target: Option<String>,
    pub stages: Vec<PublishStageOutcome>,
    pub forced: bool,
    /// R21-1: the publish record `--from-record` took the category and the
    /// date from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_record: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PublishStageOutcome {
    pub stage: String,
    pub status: String,
    pub verdict: StageVerdict,
}

/// How a publish stage outcome affects the command result
/// (docs/plan/11-error-and-recovery.md §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StageVerdict {
    /// The stage reached its success state.
    Ok,
    /// Non-fatal: nothing to publish (`SnapshotEmpty`), or the record is
    /// leased / advanced by another worker (`NothingToClaim`, `Conflicted`).
    /// Exit 0; the next scheduled run picks it up if still pending.
    Skipped,
    /// The stage failed; the command exits 1.
    Failed,
}

impl StageVerdict {
    pub fn of_freeze(status: &PublishFreezeStatus) -> Self {
        match status {
            PublishFreezeStatus::Frozen => Self::Ok,
            PublishFreezeStatus::SnapshotEmpty
            | PublishFreezeStatus::NothingToClaim
            | PublishFreezeStatus::Conflicted => Self::Skipped,
            PublishFreezeStatus::ScreeningPending
            | PublishFreezeStatus::ArticleConflict { .. }
            | PublishFreezeStatus::Failed { .. } => Self::Failed,
        }
    }

    pub fn of_render(status: &PublishRenderStatus) -> Self {
        match status {
            PublishRenderStatus::Rendered => Self::Ok,
            PublishRenderStatus::NothingToClaim | PublishRenderStatus::Conflicted => Self::Skipped,
            PublishRenderStatus::Failed { .. } => Self::Failed,
        }
    }

    pub fn of_store_local(status: &PublishStoreLocalStatus) -> Self {
        match status {
            PublishStoreLocalStatus::StoredLocal | PublishStoreLocalStatus::PublishedLocal => {
                Self::Ok
            }
            PublishStoreLocalStatus::NothingToClaim | PublishStoreLocalStatus::Conflicted => {
                Self::Skipped
            }
            PublishStoreLocalStatus::ArticleConflict { .. }
            | PublishStoreLocalStatus::Failed { .. } => Self::Failed,
        }
    }

    pub fn of_remote(status: &PublishRemoteStatus) -> Self {
        match status {
            PublishRemoteStatus::PublishedRemote => Self::Ok,
            PublishRemoteStatus::NothingToClaim | PublishRemoteStatus::Conflicted => Self::Skipped,
            PublishRemoteStatus::ArticleConflict { .. }
            | PublishRemoteStatus::MissingTarget
            | PublishRemoteStatus::TargetMismatch { .. }
            | PublishRemoteStatus::Failed { .. } => Self::Failed,
        }
    }
}

/// Exit code for a set of stage outcomes: any failed stage → runtime error.
pub(crate) fn stages_exit_code<'a>(
    stages: impl IntoIterator<Item = &'a PublishStageOutcome>,
) -> ExitCode {
    if stages
        .into_iter()
        .any(|stage| stage.verdict == StageVerdict::Failed)
    {
        ExitCode::RuntimeError
    } else {
        ExitCode::Success
    }
}

/// Failed stages rendered for the JSON envelope's `errors` array.
pub(crate) fn stage_errors<'a>(
    category: &str,
    stages: impl IntoIterator<Item = &'a PublishStageOutcome>,
) -> Vec<RenderedError> {
    stages
        .into_iter()
        .filter(|stage| stage.verdict == StageVerdict::Failed)
        .map(|stage| RenderedError {
            kind: format!("publish_{}", stage.stage),
            message: format!("[{category}] {} {}", stage.stage, stage.status),
        })
        .collect()
}

/// `init=created → freeze=Frozen → …`, the stage trail shown in pretty output.
pub(crate) fn stage_trail(stages: &[PublishStageOutcome]) -> String {
    stages
        .iter()
        .map(|stage| format!("{}={}", stage.stage, stage.status))
        .collect::<Vec<_>>()
        .join(" → ")
}

impl CommandSummary for PublishCommandSummary {
    fn exit_code(&self) -> ExitCode {
        stages_exit_code(&self.stages)
    }

    fn errors(&self) -> Vec<RenderedError> {
        stage_errors(&self.category, &self.stages)
    }

    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        if self.exit_code() == ExitCode::Success {
            writeln!(writer, "Publish completed:")?;
        } else {
            writeln!(writer, "Publish failed:")?;
        }
        writeln!(writer, "  Publish record: {}", self.publish_record_id)?;
        writeln!(writer, "  Category: {}", self.category)?;
        writeln!(writer, "  Date:     {}", self.date)?;
        if let Some(id) = self.from_record {
            // Escaped: the operator checks exactly what the record named.
            writeln!(
                writer,
                "  Record:   from publish record {id}: category {:?}, date {:?}",
                self.category, self.date
            )?;
        }
        writeln!(writer, "  Items:    {}", self.items)?;
        if let Some(path) = &self.local_path {
            writeln!(writer, "  Local:    {path}")?;
        }
        if let Some(commit) = &self.commit_sha {
            writeln!(writer, "  Commit:   {commit}")?;
        }
        writeln!(writer, "  Stages:   {}", stage_trail(&self.stages))?;
        Ok(())
    }
}

pub async fn run(cli: &Cli, args: &PublishOneArgs) -> Result<PublishCommandSummary, CliError> {
    run_with_metrics(cli, args, None).await
}

pub(super) async fn run_with_metrics(
    cli: &Cli,
    args: &PublishOneArgs,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishCommandSummary, CliError> {
    let summary = run_one(cli, args, metrics.clone()).await?;
    record_category_result(metrics.as_deref(), &summary.category, &summary.stages);
    Ok(summary)
}

async fn run_one(
    cli: &Cli,
    args: &PublishOneArgs,
    metrics: Option<rss_ai_news_observability::SharedMetrics>,
) -> Result<PublishCommandSummary, CliError> {
    record_flag_conflict(cli, args)?;
    if let Some(id) = args.resume_record {
        return resume::run(cli, id, metrics).await;
    }
    let from_record = &args.from_record;
    let args = &args.shared;
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    config::validate::run_command_checks(
        &loaded,
        config::validate::CommandKind::Publish,
        &config::validate::CommandFlags {
            local_only: args.local_only,
        },
    )?;
    let categories: Vec<CategoryConfig> = loaded.categories_filtered().cloned().collect();
    let target = match *from_record {
        Some(id) => Target::Record(id),
        None => {
            let category = super::ai_run::select_category(cli, &categories)?;
            let date = match &args.date {
                Some(date) => {
                    let _ = parse_date_start(Some(date))?;
                    date.clone()
                }
                // The run's date in the effective target timezone (B12), not UTC.
                None => default_report_date(
                    OffsetDateTime::now_utc(),
                    &loaded.app.publish.target_timezone,
                )?,
            };
            Target::Given(category, date)
        }
    };
    let pool = open_write_storage(&loaded).await?;
    let ctx = build_publish_deps(&loaded, &pool, args.local_only)?;
    // R21-1: read before the maintenance and the `--force` trace, so a
    // refused record leaves nothing run.
    let (category, date) = match target {
        Target::Given(category, date) => (category, date),
        Target::Record(id) => record_target(&ctx, &categories, id).await?,
    };
    let rule_version_repo = rss_ai_news_storage::RuleVersionRepo::new_with_storage(pool.clone());
    let flow = PublishFlow::new(ctx.clone()).with_metrics(metrics);
    // R9 Q6: before anything can end the run early (a record of this date
    // already terminal runs no stage), so a same-day rerun still completes
    // the pending local renames.
    flow.run_maintenance().await;
    if args.date.is_none() && from_record.is_none() && !args.force {
        retire_for_schedule(&flow, &loaded, category, &date).await;
    }
    let mode = if args.local_only || ctx.publish_target_remote.is_none() {
        "local"
    } else {
        "remote"
    };
    // F15-3: --force records a fresh pending render trace; otherwise the
    // active rules are resolved (seeded on first use) in the runtime.
    let PublishRuleVersions {
        render_version,
        selection_policy_version,
    } = bootstrap_publish_rule_versions(
        &rule_version_repo,
        args.force.then_some(ForceRenderTrace {
            scope: &category.category.key,
            report_date: &date,
            run_id: &ctx.run.run_id,
        }),
    )
    .await?;
    let (freeze, render) =
        publication_options(&loaded, category, &date, OffsetDateTime::now_utc())?;
    let init = flow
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
        .await?;

    let mut stages = Vec::new();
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
        return Err(CliError::PublishConflict { state });
    }

    let local = run_local_stages(
        &flow,
        publish_record_id,
        &state,
        freeze,
        render.clone(),
        || super::screening::for_publish(&loaded, category, &pool),
        &mut stages,
    )
    .await;
    let mut items = local.items;
    let local_path = local.local_path;
    let mut commit_sha = None;
    let mut remote_target = None;

    if local.completed
        && mode == "remote"
        && matches!(
            state.as_str(),
            "pending" | "snapshot_frozen" | "rendered" | "stored_local"
        )
    {
        let remote = flow
            .publish_remote_record(
                publish_record_id,
                PublishRemoteOptions {
                    category_display_name: render.category_display_name,
                    report_title: render.report_title,
                    generated_at: render.generated_at,
                    path_template: render.path_template,
                },
            )
            .await;
        stages.push(stage(
            "publish_remote",
            &format!("{:?}", remote.status),
            StageVerdict::of_remote(&remote.status),
        ));
        items = items.max(remote.item_count);
        commit_sha = remote.commit_sha;
        remote_target = remote.remote_target;
    }

    Ok(PublishCommandSummary {
        from_record: *from_record,
        ..summary(
            category,
            date,
            render_version,
            publish_record_id,
            mode,
            items,
            local_path,
            commit_sha,
            remote_target,
            stages,
            args.force,
        )
    })
}

/// R21-1: the record supplies the category and the date, so a given one is
/// refused. `check_invocation` calls this before anything with a side effect
/// (R22-2: the log file's directory included); `run` calls it again for
/// callers that skip `check_invocation`. clap refuses `--date` as well, but
/// cannot see the top-level `--category`.
pub(crate) fn record_flag_conflict(cli: &Cli, args: &PublishOneArgs) -> Result<(), CliError> {
    if args.resume_record.is_some() {
        for (supplied, flag) in [
            (cli.category.is_some(), "--category"),
            (cli.timezone.is_some(), "--timezone"),
            (args.from_record.is_some(), "--from-record"),
            (args.shared.date.is_some(), "--date"),
            (args.shared.force, "--force"),
            (args.shared.local_only, "--local-only"),
        ] {
            if supplied {
                return Err(CliError::PublishResumeConflict { flag });
            }
        }
    }
    if args.from_record.is_none() {
        return Ok(());
    }
    if cli.category.is_some() {
        return Err(CliError::PublishFromRecordConflict { flag: "--category" });
    }
    if args.shared.date.is_some() {
        return Err(CliError::PublishFromRecordConflict { flag: "--date" });
    }
    Ok(())
}

/// Where the category and the date of a `publish` come from.
enum Target<'a> {
    /// `--category` (or the only category) and `--date` (or today).
    Given(&'a CategoryConfig, String),
    /// R21-1: `--from-record <ID>`.
    Record(i64),
}

/// R21-1 (W1): the category and the date publish record `id` names, so that
/// `publish --from-record <ID>` is `--category <its key> publish --date <its
/// date>` without either value passing through a human. Refused, with
/// nothing published, when there is no such record, when the loaded
/// configuration holds no category with exactly its key (never the only
/// configured one instead; a key with a control character or NUL cannot be
/// configured, T2), or when its date is not `YYYY-MM-DD`. The key is shown
/// escaped.
async fn record_target<'a>(
    ctx: &rss_ai_news_runtime::PublishDeps,
    categories: &'a [CategoryConfig],
    id: i64,
) -> Result<(&'a CategoryConfig, String), CliError> {
    let record = ctx
        .publish_record_repo
        .find_by_id(id)
        .await?
        .ok_or_else(|| CliError::PublishRecordNotFound {
            idempotency_key: format!("id:{id}"),
        })?;
    let category = categories
        .iter()
        .find(|category| category.category.key == record.category_key)
        .ok_or_else(|| {
            CliError::Runtime(RuntimeError::Config(format!(
                "publish record {id} has category {:?}, which the loaded configuration does not \
                 hold; nothing was published (stop and hand off)",
                record.category_key
            )))
        })?;
    let _ = parse_date_start(Some(&record.report_date))?;
    Ok((category, record.report_date))
}

pub(super) fn publication_options(
    loaded: &config::LoadedConfig,
    category: &CategoryConfig,
    date: &str,
    generated_at: OffsetDateTime,
) -> Result<(PublishFreezeOptions, PublishRenderOptions), CliError> {
    let key = &category.category.key;
    let effective = loaded.effective_for_category(key).ok_or_else(|| {
        RuntimeError::Config(format!("category {key} not found in loaded config"))
    })?;
    let path_template = Some(effective.path_template);
    let display_name = &category.category.display_name;
    Ok((
        PublishFreezeOptions {
            category_key: key.clone(),
            max_items: effective.max_items_per_report,
            min_importance_score: effective.min_importance_score,
            include_unscored: effective.include_unscored,
            ai_enabled: effective.ai_enabled,
            candidate_window_hours: loaded.app.publish.candidate_window_hours,
            excerpt_max_chars: 240,
            path_template: path_template.clone(),
        },
        PublishRenderOptions {
            category_display_name: display_name.clone(),
            report_title: format!("{display_name} {date}"),
            generated_at,
            path_template,
        },
    ))
}

/// Result of the local publish stages (freeze → render → store_local) for one
/// category.
pub(crate) struct LocalStages {
    pub items: u32,
    pub local_path: Option<String>,
    /// `true` iff every stage required by the starting `state` reached its
    /// success status, so the record may continue to remote publish.
    pub completed: bool,
}

/// Drives the local stages for exactly one `publish_record_id`, starting from
/// the record's persisted `state`. Every claim is bound to that id, so a
/// category run can never claim or advance another category's record.
/// Stage outcomes are appended to `stages`.
pub(crate) async fn run_local_stages(
    flow: &PublishFlow,
    publish_record_id: i64,
    state: &str,
    freeze: PublishFreezeOptions,
    render: PublishRenderOptions,
    screening: impl FnOnce() -> Result<Option<ScreeningPlan>, CliError>,
    stages: &mut Vec<PublishStageOutcome>,
) -> LocalStages {
    let mut outcome = LocalStages {
        items: 0,
        local_path: None,
        completed: false,
    };
    if state == "pending" {
        let plan = if freeze.ai_enabled {
            match screening() {
                Ok(plan) => plan,
                Err(error) => {
                    stages.push(stage(
                        "freeze",
                        &format!("screening: {error}"),
                        StageVerdict::Failed,
                    ));
                    return outcome;
                }
            }
        } else {
            None
        };
        let freeze = match plan {
            Some(plan) => {
                flow.freeze_screened_record(publish_record_id, freeze, &plan)
                    .await
            }
            None => flow.freeze_record(publish_record_id, freeze).await,
        };
        stages.push(stage(
            "freeze",
            &format!("{:?}", freeze.status),
            StageVerdict::of_freeze(&freeze.status),
        ));
        outcome.items = freeze.item_count;
        if StageVerdict::of_freeze(&freeze.status) != StageVerdict::Ok {
            return outcome;
        }
    }
    if matches!(state, "pending" | "snapshot_frozen") {
        let rendered = flow.render_record(publish_record_id, render.clone()).await;
        stages.push(stage(
            "render",
            &format!("{:?}", rendered.status),
            StageVerdict::of_render(&rendered.status),
        ));
        if StageVerdict::of_render(&rendered.status) != StageVerdict::Ok {
            return outcome;
        }
    }
    if matches!(state, "pending" | "snapshot_frozen" | "rendered") {
        let store = flow
            .store_local_record(
                publish_record_id,
                PublishStoreLocalOptions {
                    category_display_name: render.category_display_name,
                    report_title: render.report_title,
                    generated_at: render.generated_at,
                    path_template: render.path_template,
                },
            )
            .await;
        stages.push(stage(
            "store_local",
            &format!("{:?}", store.status),
            StageVerdict::of_store_local(&store.status),
        ));
        outcome.items = outcome.items.max(store.item_count);
        outcome.local_path = store.local_path;
        if StageVerdict::of_store_local(&store.status) != StageVerdict::Ok {
            return outcome;
        }
    }
    outcome.completed = true;
    outcome
}

#[allow(clippy::too_many_arguments)]
fn summary(
    category: &CategoryConfig,
    date: String,
    render_version: i64,
    publish_record_id: i64,
    mode: &str,
    items: u32,
    local_path: Option<String>,
    commit_sha: Option<String>,
    remote_target: Option<String>,
    stages: Vec<PublishStageOutcome>,
    forced: bool,
) -> PublishCommandSummary {
    PublishCommandSummary {
        category: category.category.key.clone(),
        date,
        render_version,
        publish_record_id,
        mode: mode.to_string(),
        items,
        local_path,
        commit_sha,
        remote_target,
        stages,
        forced,
        from_record: None,
    }
}

/// Count each category receipt once, after its local or batched remote stages finish.
pub(super) fn record_category_result(
    metrics: Option<&dyn rss_ai_news_observability::MetricsRecorder>,
    category: &str,
    stages: &[PublishStageOutcome],
) {
    let Some(metrics) = metrics else { return };
    let status = if stages.iter().any(|s| s.verdict == StageVerdict::Failed) {
        "failed"
    } else if stages.iter().any(|s| s.verdict == StageVerdict::Skipped) {
        "skipped"
    } else {
        "ok"
    };
    metrics.counter_inc(
        "rss_publish_total",
        &[("category", category), ("status", status)],
        1,
    );
}

pub(crate) fn stage(stage: &str, status: &str, verdict: StageVerdict) -> PublishStageOutcome {
    PublishStageOutcome {
        stage: stage.to_string(),
        status: status.to_string(),
        verdict,
    }
}

pub(super) async fn retire_for_schedule(
    flow: &PublishFlow,
    loaded: &config::LoadedConfig,
    category: &CategoryConfig,
    report_date: &str,
) {
    let Some(hours) = loaded.app.publish.stale_snapshot_hours else {
        return;
    };
    let key = &category.category.key;
    match flow
        .retire_stale_snapshots(
            key,
            &loaded.app.publish.target_timezone,
            hours,
            Some(report_date),
        )
        .await
    {
        Ok(ids) if !ids.is_empty() => {
            tracing::warn!(category = key, ?ids, "retired stale snapshots")
        }
        Err(error) => tracing::warn!(category = key, %error, "stale snapshot maintenance failed"),
        _ => {}
    }
}
