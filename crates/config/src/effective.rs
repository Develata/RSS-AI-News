use std::num::NonZeroU32;

use rss_ai_news_domain::{Score0To100, dto::ai::ReasoningEffort};

use crate::{CategoryConfig, LoadedConfig};

/// Placeholders substituted by `rss_ai_news_ai::render_prompt`; everything else
/// in a prompt template, including other `{name}` tokens, is sent verbatim.
pub const AI_PROMPT_PLACEHOLDERS: [&str; 3] = ["title", "body_text", "category_key"];

/// Prompt used when a category sets no non-blank `prompt_template`. It names the
/// v1 output fields that `rss_ai_news_ai::parse_response` validates.
pub const DEFAULT_PROMPT_TEMPLATE: &str = "阅读下面的文章，只输出一个 JSON 对象，字段如下：
- keep_decision：布尔值，是否值得收录
- summary：中文摘要；keep_decision 为 true 时必填
- tags：字符串数组
- importance_score：0 到 100 的整数；keep_decision 为 true 时必填
- filter_reason：不收录的原因；keep_decision 为 false 时必填

分类：{category_key}
标题：{title}
正文：
{body_text}
";

pub struct EffectiveConfig<'a> {
    pub category: &'a CategoryConfig,
    pub ai_enabled: bool,
    pub include_unscored: bool,
    pub max_items_per_report: NonZeroU32,
    pub min_importance_score: Score0To100,
    pub path_template: String,
    pub model: String,
    /// 失败回退模型链（W14-A）。已 trim / 去空白 / 与 `model` 去重；空 = 不回退。
    /// 折叠规则见 `resolve_fallback_models`，契约见 docs/plan/14-ai-fallback.md。
    pub fallback_models: Vec<String>,
    pub max_input_chars: u32,
    /// Category `prompt_template`; omitted or blank (trim) inherits
    /// [`DEFAULT_PROMPT_TEMPLATE`], like `model` and `path_template`.
    pub prompt_template: String,
    /// `reasoning_effort` to send: the category override, else `[ai]`; `None`
    /// (unset at both, or `"omit"` at the deciding level) = leave it out.
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl LoadedConfig {
    pub fn effective_for_category(&self, category_key: &str) -> Option<EffectiveConfig<'_>> {
        let category = self
            .categories
            .iter()
            .find(|category| category.category.key == category_key)?;
        let ai_override = category.ai_override.as_ref();
        let publish_override = category.publish_override.as_ref();

        // Per docs-backup/design/config-schema.md §4.5 (lines 221-225), effective values are
        // computed as `category.publish_override.X.unwrap_or(app.publish.X)`. The
        // global defaults live in [publish] section of app.toml; per-category overrides
        // are field-level (a missing override field inherits the global value).
        //
        // W14-A: 主模型先算出（fallback 去重需要它），再折叠 fallback 链。
        let model = ai_override
            .and_then(|override_| override_.model.as_ref())
            .filter(|model| !model.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| self.app.ai.model.clone());
        let fallback_models = resolve_fallback_models(
            ai_override.and_then(|override_| override_.fallback_models.as_deref()),
            &self.app.ai.fallback_models,
            &model,
        );
        Some(EffectiveConfig {
            category,
            ai_enabled: self.app.ai.enabled,
            include_unscored: publish_override
                .and_then(|override_| override_.include_unscored)
                .unwrap_or(self.app.publish.include_unscored),
            max_items_per_report: publish_override
                .and_then(|override_| override_.max_items_per_report)
                .unwrap_or(self.app.publish.max_items_per_report),
            // W2-B-1: PublishOverride.min_importance_score is now
            // Option<Score0To100> (see crates/config/src/category.rs +
            // docs-backup/design/config-schema.md §8 line 378). Out-of-range TOML
            // values are rejected at deserialization, so this fold is a
            // straight `unwrap_or(global_default)` — the previous
            // `Score0To100::try_new(...).ok()` step (which silently masked
            // invalid configs into the default) is gone.
            min_importance_score: publish_override
                .and_then(|override_| override_.min_importance_score)
                .unwrap_or(self.app.publish.min_importance_score),
            path_template: publish_override
                .and_then(|override_| override_.path_template.as_ref())
                .filter(|path_template| !path_template.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| self.app.publish.template.path_template.clone()),
            model,
            fallback_models,
            max_input_chars: ai_override
                .and_then(|override_| override_.max_input_chars)
                .unwrap_or(self.app.ai.max_input_chars),
            prompt_template: ai_override
                .and_then(|override_| override_.prompt_template.as_ref())
                .filter(|template| !template.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| DEFAULT_PROMPT_TEMPLATE.to_string()),
            reasoning_effort: ai_override
                .and_then(|override_| override_.reasoning_effort)
                .or(self.app.ai.reasoning_effort)
                .and_then(|setting| setting.effort()),
        })
    }
}

/// 折叠 fallback 模型链（W14-A）。`override_`：板块覆盖
/// （`None` = 继承全局 / `Some([])` = 禁用 / `Some(非空)` = 覆盖）；
/// `global`：全局 `[ai].fallback_models`；`primary_model`：已折叠的主模型，用于去重。
/// 返回 trim / 去空白 / 去主模型 / 链内去重后的有序链。
fn resolve_fallback_models(
    override_: Option<&[String]>,
    global: &[String],
    primary_model: &str,
) -> Vec<String> {
    let raw = override_.unwrap_or(global);
    let primary = primary_model.trim();
    let mut seen = std::collections::HashSet::new();
    raw.iter()
        .map(|model| model.trim())
        .filter(|model| !model.is_empty())
        .filter(|model| *model != primary)
        .filter(|model| seen.insert(model.to_string()))
        .map(|model| model.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use rss_ai_news_domain::{Score0To100, dto::ai::ReasoningEffort};

    use crate::{
        ReasoningEffortSetting,
        app::{
            AiConfig, AiRateLimitConfig, AppConfig, ArtifactConfig, DatabaseConfig, DatabaseDriver,
            DedupConfig, DoctorConfig, ExtractorConfig, HttpConfig, LeaseConfig,
            ObservabilityConfig, PublishConfig, PublishTemplateConfig, RetentionPolicy,
            RetryConfig, RuntimeConfig,
        },
        category::{AiOverride, CategoryConfig, CategoryMeta, PublishOverride},
        env::EnvConfig,
        loader::LoadedConfig,
        overrides::CliOverrides,
    };

    /// F7-3 W3-5：把 `u8` 转 `Score0To100` 的样板抽出来。让 test 调用方
    /// 写 `score(75)` 而非 `Score0To100::try_new(75).expect(...)`，同时若
    /// 误写 `>100` 的常量，panic 发生在该调用点（locality of error）。
    fn score(v: u8) -> Score0To100 {
        Score0To100::try_new(v).expect("test fixture: value must be 0..=100")
    }

    fn loaded(
        include_unscored: bool,
        category_override: Option<bool>,
        model: Option<&str>,
    ) -> LoadedConfig {
        loaded_with_publish_globals(
            include_unscored,
            category_override,
            model,
            30,
            30,
            None,
            None,
        )
    }

    /// F7-3 W3-5 修复：`override_min_score` 参数从 `Option<u8>` 收紧为
    /// `Option<Score0To100>`，避免历史上"测试传 200 → 在本函数内 expect
    /// panic"的低位错误信号。强类型把"必须 0..=100"的约束推回到调用方
    /// 调用 [`score`] 的位置。生产路径 [`PublishOverride::min_importance_score`]
    /// 早在 F5-4 已经升为 `Option<Score0To100>`（详见 config-schema §8
    /// line 378），本函数的签名漂移是 F5-4 的遗留。
    fn loaded_with_publish_globals(
        include_unscored: bool,
        category_override: Option<bool>,
        model: Option<&str>,
        global_max_items: u32,
        global_min_score: u8,
        override_max_items: Option<u32>,
        override_min_score: Option<Score0To100>,
    ) -> LoadedConfig {
        LoadedConfig {
            env: EnvConfig::default(),
            app: AppConfig {
                schema_version: "1".to_string(),
                database: DatabaseConfig {
                    driver: DatabaseDriver::Sqlite,
                    sqlite_path: "data.db".into(),
                    max_connections: 5,
                    busy_timeout_ms: 5000,
                },
                http: HttpConfig {
                    user_agent: "test".to_string(),
                    timeout_seconds: 30,
                    max_retries: 3,
                    retry_backoff_base_ms: 1000,
                    concurrent_feeds: 10,
                    concurrent_fetches: 5,
                },
                ai: AiConfig {
                    enabled: true,
                    model: "gpt-4o-mini".to_string(),
                    fallback_models: Vec::new(),
                    max_tokens: 4096,
                    temperature: 0.3,
                    reasoning_effort: None,
                    request_timeout_seconds: 60,
                    max_input_chars: 8000,
                    rate_limit: AiRateLimitConfig {
                        requests_per_minute: 60,
                        tokens_per_minute: 0,
                    },
                },
                publish: PublishConfig {
                    target_timezone: "Asia/Shanghai".to_string(),
                    github_owner: String::new(),
                    github_repo: String::new(),
                    github_branch: "main".to_string(),
                    github_path_prefix: "archive".to_string(),
                    local_output_dir: "output".into(),
                    template: PublishTemplateConfig::default(),
                    include_unscored,
                    max_items_per_report: NonZeroU32::new(global_max_items)
                        .expect("test: global_max_items must be non-zero"),
                    min_importance_score: Score0To100::try_new(global_min_score)
                        .expect("test: global_min_score must be 0..=100"),
                    stale_snapshot_hours: None,
                    candidate_window_days: 0,
                    candidate_window_hours: 48,
                },
                dedup: DedupConfig {
                    enable_link_dedup: true,
                    enable_content_dedup: true,
                    link_normalizer_version: "1".to_string(),
                },
                extractor: ExtractorConfig {
                    strategy_order: vec!["readability".to_string()],
                    max_body_bytes: 1024,
                    feed_max_body_bytes: None,
                    min_body_chars: 1,
                },
                lease: LeaseConfig {
                    fetch_duration_seconds: 1,
                    ai_duration_seconds: 1,
                    publish_duration_seconds: 1,
                    reclaim_interval_seconds: 1,
                },
                retry: RetryConfig {
                    feed_entry_max_attempts: 1,
                    ai_max_attempts: 1,
                    publish_max_attempts: 1,
                },
                runtime: RuntimeConfig::default(),
                artifact: ArtifactConfig {
                    retention_policy: RetentionPolicy::OnFailure,
                    sample_rate: 0.1,
                    inline_threshold_bytes: 1024,
                    file_storage_dir: "artifacts".into(),
                    ttl_days: 30,
                },
                observability: ObservabilityConfig {
                    log_level: "info".to_string(),
                    log_format: "pretty".to_string(),
                    log_file: String::new(),
                    enable_metrics: false,
                    metrics_bind: "127.0.0.1:9090".to_string(),
                },
                doctor: DoctorConfig::default(),
            },
            categories: vec![CategoryConfig {
                schema_version: "1".to_string(),
                category: CategoryMeta {
                    key: "ai".to_string(),
                    display_name: "AI".to_string(),
                    priority: 10,
                },
                ai_override: Some(AiOverride {
                    model: model.map(str::to_string),
                    ..AiOverride::default()
                }),
                publish_override: Some(PublishOverride {
                    max_items_per_report: override_max_items
                        .map(|v| NonZeroU32::new(v).expect("test: override_max_items non-zero")),
                    min_importance_score: override_min_score,
                    include_unscored: category_override,
                    path_template: None,
                }),
                sources: vec![],
            }],
            source_secrets: crate::SourceSecrets::default(),
            config_sha256: String::new(),
            cli_overrides: CliOverrides::default(),
            decision: Default::default(),
        }
    }

    #[test]
    fn include_unscored_uses_category_override_when_present() {
        assert!(
            loaded(false, Some(true), None)
                .effective_for_category("ai")
                .unwrap()
                .include_unscored
        );
    }

    #[test]
    fn include_unscored_inherits_global_true() {
        assert!(
            loaded(true, None, None)
                .effective_for_category("ai")
                .unwrap()
                .include_unscored
        );
    }

    #[test]
    fn include_unscored_inherits_global_false() {
        assert!(
            !loaded(false, None, None)
                .effective_for_category("ai")
                .unwrap()
                .include_unscored
        );
    }

    #[test]
    fn empty_model_inherits_global_model() {
        assert_eq!(
            loaded(false, None, Some(""))
                .effective_for_category("ai")
                .unwrap()
                .model,
            "gpt-4o-mini"
        );
    }

    #[test]
    fn non_empty_model_overrides_global_model() {
        assert_eq!(
            loaded(false, None, Some("claude"))
                .effective_for_category("ai")
                .unwrap()
                .model,
            "claude"
        );
    }

    // ── W14-A: fallback 链折叠（resolve_fallback_models 三态 + 规范化）──────

    #[test]
    fn fallback_none_inherits_global() {
        let global = vec!["a".to_string(), "b".to_string()];
        assert_eq!(
            super::resolve_fallback_models(None, &global, "primary"),
            ["a", "b"]
        );
    }

    #[test]
    fn fallback_some_empty_disables() {
        let global = vec!["a".to_string()];
        let empty: Vec<String> = vec![];
        assert!(super::resolve_fallback_models(Some(&empty), &global, "primary").is_empty());
    }

    #[test]
    fn fallback_some_nonempty_overrides_global() {
        let global = vec!["a".to_string()];
        let over = vec!["x".to_string(), "y".to_string()];
        assert_eq!(
            super::resolve_fallback_models(Some(&over), &global, "primary"),
            ["x", "y"]
        );
    }

    #[test]
    fn fallback_trims_dedups_and_drops_primary() {
        let global = vec![
            "  m1  ".to_string(),
            "m1".to_string(),
            String::new(),
            "gpt".to_string(),
            "m2".to_string(),
        ];
        // trim → "m1"/"m1" 去重，空白丢弃，"gpt"==primary 去除 → ["m1","m2"]
        assert_eq!(
            super::resolve_fallback_models(None, &global, "gpt"),
            ["m1", "m2"]
        );
    }

    #[test]
    fn fallback_chain_flows_through_effective_for_category() {
        let mut config = loaded(false, None, None);
        config.app.ai.fallback_models = vec!["g1".to_string(), "g2".to_string()];
        // None override → 继承全局
        assert_eq!(
            config.effective_for_category("ai").unwrap().fallback_models,
            ["g1", "g2"]
        );
        // Some(非空) → 覆盖
        config.categories[0]
            .ai_override
            .as_mut()
            .unwrap()
            .fallback_models = Some(vec!["c1".to_string()]);
        assert_eq!(
            config.effective_for_category("ai").unwrap().fallback_models,
            ["c1"]
        );
        // Some([]) → 禁用
        config.categories[0]
            .ai_override
            .as_mut()
            .unwrap()
            .fallback_models = Some(vec![]);
        assert!(
            config
                .effective_for_category("ai")
                .unwrap()
                .fallback_models
                .is_empty()
        );
    }

    #[test]
    fn ai_enabled_is_always_global_and_include_unscored_remains_effective_setting() {
        let mut config = loaded(true, None, None);
        config.app.ai.enabled = false;
        let effective = config.effective_for_category("ai").unwrap();

        assert!(!effective.ai_enabled);
        assert!(effective.include_unscored);
    }

    #[test]
    fn max_items_inherits_global_when_override_absent() {
        // Per docs-backup/design/config-schema.md §4.5 (lines 221-222):
        // effective.max_items_per_report =
        //   category.publish_override.max_items_per_report.unwrap_or(publish.max_items_per_report)
        let config = loaded_with_publish_globals(false, None, None, 30, 30, None, None);
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.max_items_per_report.get(), 30);
    }

    #[test]
    fn max_items_override_takes_precedence_over_global() {
        let config = loaded_with_publish_globals(false, None, None, 30, 30, Some(7), None);
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.max_items_per_report.get(), 7);
    }

    #[test]
    fn min_score_inherits_global_when_override_absent() {
        // Default global is 30 per the W0 freeze contract; with no override,
        // effective must equal global. Regression guard for the F4 audit
        // finding that ai_run.rs once hardcoded `unwrap_or(50)`.
        let config = loaded_with_publish_globals(false, None, None, 30, 30, None, None);
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.min_importance_score.get(), 30);
    }

    #[test]
    fn min_score_override_takes_precedence_over_global() {
        let config = loaded_with_publish_globals(false, None, None, 30, 30, None, Some(score(75)));
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.min_importance_score.get(), 75);
    }

    #[test]
    fn min_score_override_zero_is_explicit_no_floor_not_default() {
        // Per config-schema.md §4.5: `min_importance_score = 0` is "explicit
        // no floor" and must NOT be reinterpreted as "use global default".
        let config = loaded_with_publish_globals(false, None, None, 30, 30, None, Some(score(0)));
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.min_importance_score.get(), 0);
    }

    #[test]
    fn path_template_override_takes_precedence_over_global() {
        let mut config = loaded(false, None, None);
        config.categories[0]
            .publish_override
            .as_mut()
            .unwrap()
            .path_template = Some("custom/ai/{YYYYMMDD}.md".to_string());

        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.path_template, "custom/ai/{YYYYMMDD}.md");
    }

    #[test]
    fn absent_prompt_template_uses_builtin_default_with_article_placeholders() {
        let config = loaded(false, None, None);
        let effective = config.effective_for_category("ai").unwrap();
        assert!(effective.prompt_template.contains("{title}"));
        assert!(effective.prompt_template.contains("{body_text}"));
    }

    #[test]
    fn blank_prompt_template_override_inherits_builtin_default() {
        let mut config = loaded(false, None, None);
        config.categories[0]
            .ai_override
            .as_mut()
            .unwrap()
            .prompt_template = Some(" \n\t".to_string());
        let blank = config
            .effective_for_category("ai")
            .unwrap()
            .prompt_template
            .clone();
        config.categories[0].ai_override = None;
        let absent = config.effective_for_category("ai").unwrap().prompt_template;
        assert_eq!(blank, absent);
        assert!(blank.contains("{body_text}"));
    }

    #[test]
    fn prompt_template_override_is_used_verbatim() {
        let mut config = loaded(false, None, None);
        let template = "\n标题={title}\n正文={body_text}\n";
        config.categories[0]
            .ai_override
            .as_mut()
            .unwrap()
            .prompt_template = Some(template.to_string());
        let effective = config.effective_for_category("ai").unwrap();
        assert_eq!(effective.prompt_template, template);
    }

    fn effective_reasoning(
        global: Option<ReasoningEffortSetting>,
        category: Option<ReasoningEffortSetting>,
    ) -> Option<ReasoningEffort> {
        let mut config = loaded(false, None, None);
        config.app.ai.reasoning_effort = global;
        config.categories[0]
            .ai_override
            .as_mut()
            .expect("test category has an ai_override")
            .reasoning_effort = category;
        config
            .effective_for_category("ai")
            .unwrap()
            .reasoning_effort
    }

    #[test]
    fn reasoning_effort_is_omitted_unless_configured() {
        use ReasoningEffortSetting::{Omit, Send};
        let low = Some(Send(ReasoningEffort::Low));
        let high = Some(Send(ReasoningEffort::High));
        assert_eq!(effective_reasoning(None, None), None);
        assert_eq!(effective_reasoning(low, None), Some(ReasoningEffort::Low));
        assert_eq!(effective_reasoning(low, high), Some(ReasoningEffort::High));
        assert_eq!(effective_reasoning(None, high), Some(ReasoningEffort::High));
        assert_eq!(effective_reasoning(low, Some(Omit)), None);
        assert_eq!(effective_reasoning(Some(Omit), None), None);
    }
}
