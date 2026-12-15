use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig};
use rss_ai_news_runtime::flows::backfill::BackfillInputOptions;
use rss_ai_news_runtime::{
    BackfillAiOptions, BackfillExtractOptions, BackfillFlow, RepairPublishSkippedOptions,
    RuntimeError,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

use crate::{
    args::{BackfillArgs, BackfillTarget, Cli},
    context_factory::{build_backfill_deps, open_write_storage},
    error::CliError,
    output::CommandSummary,
};

#[derive(Debug, Clone, Serialize)]
pub struct BackfillCommandSummary {
    pub target: String,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub feed_entries_examined: u32,
    /// Entries moved back to `pending_fetch` (`failed` ones plus the
    /// recovered legacy `discovered` ones).
    pub feed_entries_reset: u32,
    /// DR-S4: legacy `discovered` entries recovered (included in
    /// `feed_entries_reset`).
    pub feed_entries_discovered_reset: u32,
    /// DR-S4: legacy `discovered` entries left in place (all of them without
    /// `--include-legacy-discovered`, else those the guard held back).
    pub feed_entries_discovered_skipped: u32,
    /// Whether `--include-legacy-discovered` was given (`--target extract`).
    pub include_legacy_discovered: bool,
    /// DR-S6b: set by `--target ai --repair-publish-skipped` (no tasks are
    /// inserted then).
    pub publish_skipped_repair: Option<PublishSkippedRepairSummary>,
    /// 仅 `--target ai` 填充：runtime 写入的新 prompt_version 行 id。
    pub new_prompt_version_id: Option<i64>,
    /// 仅 `--target ai` 填充：用户给定的 `--prompt-version-tag`，或
    /// 回落 `backfill-<unix-ts>`。让 JSON 消费者无需查 DB 即可知道这次
    /// 实验落到了哪个版本标签。
    pub new_prompt_version_tag: Option<String>,
    /// 仅 `--target ai` 填充：实际生效的 model id（args.model 或 config 默认）。
    pub model_id: Option<String>,
    pub articles_scanned: u32,
    pub ai_tasks_inserted: u32,
    #[serde(skip_serializing_if = "zero_screened")]
    pub screened_out: u32,
    #[serde(skip_serializing_if = "zero_screened")]
    pub screening_deferred: u32,
    pub ai_tasks_conflict: u32,
}

/// DR-S6b: what `--repair-publish-skipped` found and changed.
#[derive(Debug, Clone, Serialize)]
pub struct PublishSkippedRepairSummary {
    pub category: String,
    pub min_importance_score: i32,
    pub examined: u32,
    pub to_ready_for_publish: u32,
    pub to_ai_done: u32,
}

fn zero_screened(n: &u32) -> bool {
    *n == 0
}
impl CommandSummary for BackfillCommandSummary {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        writeln!(writer, "Backfill completed:")?;
        writeln!(writer, "  Target:               {}", self.target)?;
        writeln!(
            writer,
            "  Feed entries examined: {}",
            self.feed_entries_examined
        )?;
        writeln!(
            writer,
            "  Feed entries reset:    {}",
            self.feed_entries_reset
        )?;
        if self.feed_entries_discovered_reset > 0 || self.feed_entries_discovered_skipped > 0 {
            writeln!(
                writer,
                "  Legacy discovered:     {} recovered, {} left",
                self.feed_entries_discovered_reset, self.feed_entries_discovered_skipped
            )?;
            if !self.include_legacy_discovered && self.feed_entries_discovered_skipped > 0 {
                writeln!(
                    writer,
                    "                         (left untouched; --include-legacy-discovered recovers the eligible ones)"
                )?;
            }
        }
        if let Some(id) = self.new_prompt_version_id {
            writeln!(writer, "  New prompt version:    {id}")?;
        }
        if let Some(tag) = &self.new_prompt_version_tag {
            writeln!(writer, "  Prompt version tag:    {tag}")?;
        }
        if let Some(model) = &self.model_id {
            writeln!(writer, "  Model:                 {model}")?;
        }
        if let Some(repair) = &self.publish_skipped_repair {
            writeln!(
                writer,
                "  Repaired publish_skipped ({}, threshold {}): {} examined, {} -> ready_for_publish, {} -> ai_done",
                repair.category,
                repair.min_importance_score,
                repair.examined,
                repair.to_ready_for_publish,
                repair.to_ai_done
            )?;
        }
        if self.screening_deferred > 0 {
            writeln!(
                writer,
                "  Screening deferred:    {}",
                self.screening_deferred
            )?;
        }
        if self.screened_out > 0 {
            writeln!(writer, "  Screened out:          {}", self.screened_out)?;
        }
        writeln!(writer, "  Articles scanned:      {}", self.articles_scanned)?;
        writeln!(
            writer,
            "  AI tasks inserted:     {}",
            self.ai_tasks_inserted
        )?;
        writeln!(
            writer,
            "  AI task conflicts:     {}",
            self.ai_tasks_conflict
        )
    }
}

/// DR-R8-2: the target-specific flags are checked first, before the
/// configuration is loaded or the database opened (exit 2, nothing written).
/// Before, `--target extract --repair-publish-skipped` silently ran an
/// extract backfill and `--target ai --include-legacy-discovered` seeded AI
/// tasks, each after migrating the database.
pub fn validate_target_flags(args: &BackfillArgs) -> Result<(), CliError> {
    let mismatch = match args.target {
        BackfillTarget::Extract if args.rescreened_only => {
            Some(("--rescreened-only", "ai", "extract"))
        }
        BackfillTarget::Extract if args.repair_publish_skipped => {
            Some(("--repair-publish-skipped", "ai", "extract"))
        }
        BackfillTarget::Ai if args.include_legacy_discovered => {
            Some(("--include-legacy-discovered", "extract", "ai"))
        }
        BackfillTarget::Extract | BackfillTarget::Ai => None,
    };
    match mismatch {
        Some((flag, applies_to, target)) => Err(CliError::BackfillFlagRequiresTarget {
            flag,
            applies_to,
            target,
        }),
        None => Ok(()),
    }
}

pub async fn run(cli: &Cli, args: &BackfillArgs) -> Result<BackfillCommandSummary, CliError> {
    validate_target_flags(args)?;
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let categories: Vec<CategoryConfig> = loaded.categories_filtered().cloned().collect();
    let date_from = parse_date_start(args.date_from.as_deref())?;
    let date_to = parse_date_to(args.date_to.as_deref())?;
    // W14-B：backfill 只播种 pending AI 行（冻结分类有效模型和模板），
    // 不调用 AI client——凭证由后续 ai-run 按板块解析，此处无需传入。
    // Opening a writer can migrate the database and rotate its configuration.
    // Each target first resolves the category on which it is allowed to act.
    let open_deps = async {
        let pool = open_write_storage(&loaded).await?;
        build_backfill_deps(&loaded, &pool)
    };

    match args.target {
        BackfillTarget::Extract => {
            // DR-S7b: with --category only that (configured) category's
            // entries; without it every category, as before.
            let category_key = match &cli.category {
                Some(_) => Some(
                    super::ai_run::select_category(cli, &categories)?
                        .key()
                        .to_string(),
                ),
                None => None,
            };
            let summary = BackfillFlow::new(open_deps.await?)
                .extract(BackfillExtractOptions {
                    date_from,
                    date_to,
                    include_legacy_discovered: args.include_legacy_discovered,
                    category_key,
                })
                .await?;
            Ok(BackfillCommandSummary {
                target: "extract".to_string(),
                date_from: args.date_from.clone(),
                date_to: args.date_to.clone(),
                feed_entries_examined: summary.examined,
                feed_entries_reset: summary.reset,
                feed_entries_discovered_reset: summary.discovered_reset,
                feed_entries_discovered_skipped: summary.discovered_skipped,
                include_legacy_discovered: args.include_legacy_discovered,
                publish_skipped_repair: None,
                new_prompt_version_id: None,
                new_prompt_version_tag: None,
                model_id: None,
                articles_scanned: 0,
                ai_tasks_inserted: 0,
                screened_out: 0,
                screening_deferred: 0,
                ai_tasks_conflict: 0,
            })
        }
        BackfillTarget::Ai => {
            let category = super::ai_run::select_category(cli, &categories)?;
            let effective = loaded
                .effective_for_category(category.key())
                .ok_or_else(|| {
                    CliError::Runtime(RuntimeError::Config(format!(
                        "category {} not found in loaded config",
                        category.key()
                    )))
                })?;
            if args.repair_publish_skipped {
                let flow = BackfillFlow::new(open_deps.await?);
                // DR-S6b: repair only; the threshold is the category's
                // effective one, as in ai-run's success release.
                let min_importance_score = i32::from(effective.min_importance_score.get());
                let outcome = flow
                    .repair_publish_skipped(RepairPublishSkippedOptions {
                        category_key: category.key().to_string(),
                        date_from,
                        date_to,
                        min_importance_score,
                    })
                    .await?;
                return Ok(BackfillCommandSummary {
                    target: "ai".to_string(),
                    date_from: args.date_from.clone(),
                    date_to: args.date_to.clone(),
                    feed_entries_examined: 0,
                    feed_entries_reset: 0,
                    feed_entries_discovered_reset: 0,
                    feed_entries_discovered_skipped: 0,
                    include_legacy_discovered: false,
                    publish_skipped_repair: Some(PublishSkippedRepairSummary {
                        category: category.key().to_string(),
                        min_importance_score,
                        examined: outcome.examined,
                        to_ready_for_publish: outcome.to_ready_for_publish,
                        to_ai_done: outcome.to_ai_done,
                    }),
                    new_prompt_version_id: None,
                    new_prompt_version_tag: None,
                    model_id: None,
                    articles_scanned: 0,
                    ai_tasks_inserted: 0,
                    screened_out: 0,
                    screening_deferred: 0,
                    ai_tasks_conflict: 0,
                });
            }
            // 与 ai-run 同源：省略 / 空串 = 内置默认模板，sha 由生效模板派生。
            if let Some(tag) = args.prompt_version_tag.as_deref() {
                BackfillAiOptions::validate_prompt_tag(tag)?;
            }
            let base = loaded.ai_base_url_for_category(category).ok_or_else(|| {
                RuntimeError::Config(
                    "AI 回填需先确定模型服务地址，请配置分类 base_url 或 OPENAI_BASE_URL。入队无需 API 密钥。".into()
                )
            })?;
            let endpoint_sha256 = BackfillInputOptions::endpoint_digest(base)?;
            let prompt_template = effective.prompt_template;
            let screening = if args.rescreened_only {
                None
            } else {
                super::screening::offline(&loaded, category)?
            };
            let pool = open_write_storage(&loaded).await?;
            let ctx = build_backfill_deps(&loaded, &pool)?;
            let flow = BackfillFlow::new(ctx.clone())
                .with_screening(screening.map(|s| s.build(&pool)), args.rescreened_only);
            // F15-3: 同 ai_run，走 active_rule_or_register 读路径
            let output_schema_version = ctx
                .rule_version_repo
                .active_rule_or_register("ai_output_schema", "v1", "AI v1 schema", "v1")
                .await?;
            let mut options = build_backfill_ai_options(
                args,
                category.key(),
                &effective.model,
                &prompt_template,
                output_schema_version,
                date_from,
                date_to,
                OffsetDateTime::now_utc(),
            );
            options.input.endpoint_sha256 = Some(endpoint_sha256);
            options.input.fallback_models = effective.fallback_models;
            options.input.max_input_chars = effective.max_input_chars;
            options.input.max_tokens = loaded.app.ai.max_tokens;
            options.input.temperature = loaded.app.ai.temperature;
            options.input.reasoning_effort = effective.reasoning_effort;
            let tag = options.new_prompt_version_tag.clone();
            let model_id = options.model_id.clone();
            let summary = flow.ai(options).await?;
            Ok(BackfillCommandSummary {
                target: "ai".to_string(),
                date_from: args.date_from.clone(),
                date_to: args.date_to.clone(),
                feed_entries_examined: 0,
                feed_entries_reset: 0,
                feed_entries_discovered_reset: 0,
                feed_entries_discovered_skipped: 0,
                include_legacy_discovered: false,
                publish_skipped_repair: None,
                new_prompt_version_id: Some(summary.new_prompt_version_id),
                new_prompt_version_tag: Some(tag),
                model_id: Some(model_id),
                articles_scanned: summary.articles_scanned,
                ai_tasks_inserted: summary.ai_tasks_inserted,
                screened_out: summary.screened_out,
                screening_deferred: summary.screening_deferred,
                ai_tasks_conflict: summary.ai_tasks_conflict,
            })
        }
    }
}

/// 把 `BackfillAiOptions` 构造抽成纯函数，方便单测覆盖 override 字段的
/// 回落路径（避免在 cargo test 里启 DB / runtime）。
///
/// 回落规则（参考 W2-A-6 audit）：
///   - tag    : `args.prompt_version_tag.unwrap_or("backfill-<unix-ts>")`
///   - desc   : args.prompt_version_description.unwrap_or("manual backfill via CLI")
///   - model  : args.model.unwrap_or(loaded_model)
///   - sha256 : 永远从 prompt_template 派生（同一 prompt 内容 → 同一 sha；
///     在不同 tag 下创建新版本但 sha 一致，保留 W3 后续做内容
///     指纹对比的能力）
pub fn build_backfill_ai_options(
    args: &BackfillArgs,
    category_key: &str,
    loaded_model: &str,
    prompt_template: &str,
    output_schema_version: i64,
    date_from: Option<OffsetDateTime>,
    date_to: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> BackfillAiOptions {
    let tag = args
        .prompt_version_tag
        .clone()
        .unwrap_or_else(|| format!("backfill-{}", now.unix_timestamp()));
    let description = args
        .prompt_version_description
        .clone()
        .unwrap_or_else(|| "manual backfill via CLI".to_string());
    let model_id = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(loaded_model)
        .to_string();
    BackfillAiOptions {
        // DR-S7: candidates are this category's articles only.
        category_key: category_key.to_string(),
        date_from,
        date_to,
        batch_size: args.batch_size,
        new_prompt_version_tag: tag,
        input: BackfillInputOptions {
            template: prompt_template.into(),
            ..Default::default()
        },
        new_prompt_version_description: description,
        model_id,
        output_schema_version,
    }
}

pub fn parse_date_start(value: Option<&str>) -> Result<Option<OffsetDateTime>, CliError> {
    let Some(value) = value else {
        return Ok(None);
    };
    // Exactly `YYYY-MM-DD`: integer parsing alone would also take `2026-5-1`
    // or `2026-+05-01`.
    let bytes = value.as_bytes();
    let well_formed = bytes.len() == 10
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            4 | 7 => *byte == b'-',
            _ => byte.is_ascii_digit(),
        });
    if !well_formed {
        return Err(invalid_date(value));
    }
    let mut parts = value.split('-');
    let year = parts.next().and_then(|v| v.parse::<i32>().ok());
    let month = parts.next().and_then(|v| v.parse::<u8>().ok());
    let day = parts.next().and_then(|v| v.parse::<u8>().ok());
    if parts.next().is_some() {
        return Err(invalid_date(value));
    }
    let (Some(year), Some(month), Some(day)) = (year, month, day) else {
        return Err(invalid_date(value));
    };
    let month = Month::try_from(month).map_err(|_| invalid_date(value))?;
    let date = Date::from_calendar_date(year, month, day).map_err(|_| invalid_date(value))?;
    Ok(Some(
        PrimitiveDateTime::new(date, Time::MIDNIGHT).assume_utc(),
    ))
}

/// `--date-to` is inclusive: the window's exclusive upper bound is 00:00 UTC
/// of the following day, so the whole named day is covered.
pub fn parse_date_to(value: Option<&str>) -> Result<Option<OffsetDateTime>, CliError> {
    let Some(start) = parse_date_start(value)? else {
        return Ok(None);
    };
    let next_day = start.date().next_day().ok_or_else(|| {
        invalid_date(value.expect("parse_date_start returned Some only for Some input"))
    })?;
    Ok(Some(
        PrimitiveDateTime::new(next_day, Time::MIDNIGHT).assume_utc(),
    ))
}

fn invalid_date(value: &str) -> CliError {
    CliError::Runtime(RuntimeError::Config(format!(
        "invalid date {value:?}; expected YYYY-MM-DD"
    )))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn args_with_target(target: BackfillTarget) -> BackfillArgs {
        BackfillArgs {
            target,
            date_from: None,
            date_to: None,
            batch_size: 50,
            prompt_version_tag: None,
            prompt_version_description: None,
            model: None,
            include_legacy_discovered: false,
            repair_publish_skipped: false,
            rescreened_only: false,
        }
    }

    #[test]
    fn ai_options_fall_back_to_generated_tag_when_args_omit_it() {
        // 缺省路径：tag = "backfill-<unix-ts>"（与历史行为一致）。
        let args = args_with_target(BackfillTarget::Ai);
        let now = datetime!(2026-05-11 0:00 UTC);
        let options = build_backfill_ai_options(
            &args,
            "ai",
            "config-model",
            "prompt template body",
            42,
            None,
            None,
            now,
        );
        assert_eq!(
            options.new_prompt_version_tag,
            format!("backfill-{}", now.unix_timestamp())
        );
        assert_eq!(
            options.new_prompt_version_description,
            "manual backfill via CLI"
        );
        assert_eq!(options.model_id, "config-model");
    }

    #[test]
    fn ai_options_use_args_overrides_when_present() {
        // F5-7 主路径：三个 override 字段全部由 CLI 提供，应原样落到
        // BackfillAiOptions（state-machine §4.4 line 262 多版本并存的入口）。
        let args = BackfillArgs {
            target: BackfillTarget::Ai,
            date_from: None,
            date_to: None,
            batch_size: 50,
            prompt_version_tag: Some("exp-A".to_string()),
            prompt_version_description: Some("prompt v2 rerun".to_string()),
            model: Some("gpt-4o".to_string()),
            include_legacy_discovered: false,
            repair_publish_skipped: false,
            rescreened_only: false,
        };
        let options = build_backfill_ai_options(
            &args,
            "ai",
            "config-model",
            "template",
            42,
            None,
            None,
            datetime!(2026-05-11 0:00 UTC),
        );
        assert_eq!(options.new_prompt_version_tag, "exp-A");
        assert_eq!(options.new_prompt_version_description, "prompt v2 rerun");
        assert_eq!(options.model_id, "gpt-4o");
    }

    #[test]
    fn ai_options_sha256_derived_from_prompt_template_regardless_of_tag_override() {
        // 同一 prompt body → 同一 sha256，即使 tag 不同。保留 W3 后续做
        // 「同内容不同标签」对比的能力。
        let body = "stable prompt body";
        let now = datetime!(2026-05-11 0:00 UTC);
        let with_tag = BackfillArgs {
            prompt_version_tag: Some("custom-tag".to_string()),
            ..args_with_target(BackfillTarget::Ai)
        };
        let without_tag = args_with_target(BackfillTarget::Ai);
        let a = build_backfill_ai_options(&with_tag, "ai", "m", body, 1, None, None, now);
        let b = build_backfill_ai_options(&without_tag, "ai", "m", body, 1, None, None, now);
        assert_eq!(a.input.template_sha256(), b.input.template_sha256());
        assert_ne!(a.new_prompt_version_tag, b.new_prompt_version_tag);
    }

    #[test]
    fn summary_pretty_shows_tag_and_model_when_present() {
        // pretty 输出应让 operator 一眼看到这次实验落到了哪个 tag、哪个 model。
        let summary = BackfillCommandSummary {
            target: "ai".to_string(),
            date_from: None,
            date_to: None,
            feed_entries_examined: 0,
            feed_entries_reset: 0,
            feed_entries_discovered_reset: 0,
            feed_entries_discovered_skipped: 0,
            include_legacy_discovered: false,
            publish_skipped_repair: None,
            new_prompt_version_id: Some(7),
            new_prompt_version_tag: Some("exp-A".to_string()),
            model_id: Some("gpt-4o".to_string()),
            articles_scanned: 5,
            ai_tasks_inserted: 5,
            screened_out: 0,
            screening_deferred: 0,
            ai_tasks_conflict: 0,
        };
        let mut buf = Vec::new();
        summary.render_pretty(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Prompt version tag:    exp-A"));
        assert!(text.contains("Model:                 gpt-4o"));
    }

    #[test]
    fn summary_pretty_omits_tag_and_model_for_extract_target() {
        // --target extract 不创建新版本；这两行不应出现。
        let summary = BackfillCommandSummary {
            target: "extract".to_string(),
            date_from: None,
            date_to: None,
            feed_entries_examined: 3,
            feed_entries_reset: 2,
            feed_entries_discovered_reset: 0,
            feed_entries_discovered_skipped: 0,
            include_legacy_discovered: false,
            publish_skipped_repair: None,
            new_prompt_version_id: None,
            new_prompt_version_tag: None,
            model_id: None,
            articles_scanned: 0,
            ai_tasks_inserted: 0,
            screened_out: 0,
            screening_deferred: 0,
            ai_tasks_conflict: 0,
        };
        let mut buf = Vec::new();
        summary.render_pretty(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains("Prompt version tag"));
        assert!(!text.contains("Model:"));
        assert!(
            !text.contains("Legacy discovered"),
            "no legacy rows → no line"
        );
    }

    #[test]
    fn summary_pretty_reports_legacy_discovered_rows() {
        // DR-S4: recovered and held-back legacy rows are visible to the operator.
        let summary = BackfillCommandSummary {
            target: "extract".to_string(),
            date_from: None,
            date_to: None,
            feed_entries_examined: 5,
            feed_entries_reset: 3,
            feed_entries_discovered_reset: 2,
            feed_entries_discovered_skipped: 1,
            include_legacy_discovered: true,
            publish_skipped_repair: None,
            new_prompt_version_id: None,
            new_prompt_version_tag: None,
            model_id: None,
            articles_scanned: 0,
            ai_tasks_inserted: 0,
            screened_out: 0,
            screening_deferred: 0,
            ai_tasks_conflict: 0,
        };
        let mut buf = Vec::new();
        summary.render_pretty(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Legacy discovered:     2 recovered, 1 left"));
        assert!(!text.contains("--include-legacy-discovered"));
    }

    #[test]
    fn summary_pretty_points_at_the_flag_when_legacy_rows_were_left_alone() {
        // DR-S4: without the flag the rows are only counted; say how to recover them.
        let summary = BackfillCommandSummary {
            target: "extract".to_string(),
            date_from: None,
            date_to: None,
            feed_entries_examined: 5,
            feed_entries_reset: 1,
            feed_entries_discovered_reset: 0,
            feed_entries_discovered_skipped: 3,
            include_legacy_discovered: false,
            publish_skipped_repair: None,
            new_prompt_version_id: None,
            new_prompt_version_tag: None,
            model_id: None,
            articles_scanned: 0,
            ai_tasks_inserted: 0,
            screened_out: 0,
            screening_deferred: 0,
            ai_tasks_conflict: 0,
        };
        let mut buf = Vec::new();
        summary.render_pretty(&mut buf).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("Legacy discovered:     0 recovered, 3 left"));
        assert!(text.contains("--include-legacy-discovered recovers the eligible ones"));
    }
}
