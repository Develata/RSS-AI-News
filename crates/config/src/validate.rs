mod checks;
mod warnings;

pub use checks::{PathCollision, parse_target_timezone, report_path_collisions};

pub use warnings::{
    ConfigWarning, config_warnings, inert_config_warnings, prompt_template_warnings,
};

use checks::{
    collect_effective_feed_url_checks, collect_env_checks, collect_general_checks,
    collect_publish_checks, collect_source_env_checks,
};

use crate::{AppConfig, CategoryConfig, ConfigError, DiagnosticReport, EnvConfig, LoadedConfig};

pub const SUPPORTED_SCHEMA_VERSION: &str = "1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandKind {
    Ingest,
    Publish,
    AiRun,
    Doctor,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommandFlags {
    pub local_only: bool,
}

/// `category_filter`（W14-B）：`--category` 选定的板块；全局凭证 gate 只在
/// filtered 范围内判定继承关系（见 docs/plan/14-ai-fallback.md §B.4）。
pub fn run_general_checks(
    app: &AppConfig,
    categories: &[CategoryConfig],
    env: &EnvConfig,
    category_filter: Option<&str>,
) -> Result<(), ConfigError> {
    let mut report = DiagnosticReport::new(Vec::new());
    collect_general_checks(&mut report, app, categories);
    collect_env_checks(&mut report, app, categories, env, category_filter);
    fail_if_needed(report)
}

/// Structural checks only: schema_version, category/source uniqueness, URL
/// well-formedness (literal URLs; RSSHub placeholder URLs only need to be
/// non-empty, R3G-B5), app value ranges.
/// Independent of the environment, so infrastructure commands (migrate) and
/// `run` load without OPENAI_* / RSSHUB_BASE_URL, and a set-but-invalid
/// RSSHUB_BASE_URL fails only the ingest preflight (R3-5). `_env` is kept so
/// the signature stays stable for existing callers; it is not read.
pub fn run_structural_checks(
    app: &AppConfig,
    categories: &[CategoryConfig],
    _env: &EnvConfig,
) -> Result<(), ConfigError> {
    let mut report = DiagnosticReport::new(Vec::new());
    collect_general_checks(&mut report, app, categories);
    fail_if_needed(report)
}

pub fn run_env_checks(
    app: &AppConfig,
    categories: &[CategoryConfig],
    env: &EnvConfig,
    category_filter: Option<&str>,
) -> Result<(), ConfigError> {
    let mut report = DiagnosticReport::new(Vec::new());
    collect_env_checks(&mut report, app, categories, env, category_filter);
    fail_if_needed(report)
}

pub fn run_command_checks(
    config: &LoadedConfig,
    command: CommandKind,
    flags: &CommandFlags,
) -> Result<(), ConfigError> {
    match command {
        CommandKind::Ingest => {
            let mut report = DiagnosticReport::new(Vec::new());
            let category_filter = config.cli_overrides.category_filter.as_deref();
            collect_source_env_checks(
                &mut report,
                &config.categories,
                &config.env,
                category_filter,
            );
            collect_effective_feed_url_checks(
                &mut report,
                &config.categories,
                &config.source_secrets,
                category_filter,
            );
            fail_if_needed(report)
        }
        CommandKind::Publish => {
            let mut report = DiagnosticReport::new(Vec::new());
            collect_publish_checks(&mut report, config, flags);
            fail_if_needed(report)
        }
        CommandKind::AiRun => {
            if !config.app.ai.enabled {
                return Err(ConfigError::AiRunWhileDisabled);
            }
            run_env_checks(
                &config.app,
                &config.categories,
                &config.env,
                config.cli_overrides.category_filter.as_deref(),
            )
        }
        CommandKind::Doctor => {
            // doctor 只校验"配置本身是否有效"，不把"某命令与当前配置不兼容"
            // 视为错误。ai.enabled=false 是合法状态，是否允许 ai-run 由 AiRun
            // 分支在调用时单独判断，不应让 doctor 整体失败。
            let mut report = DiagnosticReport::new(Vec::new());
            collect_general_checks(&mut report, &config.app, &config.categories);
            collect_env_checks(
                &mut report,
                &config.app,
                &config.categories,
                &config.env,
                config.cli_overrides.category_filter.as_deref(),
            );
            collect_publish_checks(&mut report, config, flags);
            fail_if_needed(report)
        }
        CommandKind::Other => Ok(()),
    }
}

fn fail_if_needed(report: DiagnosticReport) -> Result<(), ConfigError> {
    if report.is_empty() {
        Ok(())
    } else {
        Err(ConfigError::ValidationFailed { report })
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::{
        app::*,
        category::{CategoryMeta, PublishOverride, SourceConfig},
    };
    use rss_ai_news_domain::Score0To100;
    use rss_ai_news_domain::state::FeedKind;

    fn app(ai_enabled: bool) -> AppConfig {
        AppConfig {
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
                enabled: ai_enabled,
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
                include_unscored: false,
                max_items_per_report: NonZeroU32::new(30).expect("test default non-zero"),
                min_importance_score: Score0To100::try_new(30).expect("test default in range"),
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
        }
    }

    fn category(key: &str, feed_url: &str) -> CategoryConfig {
        CategoryConfig {
            schema_version: "1".to_string(),
            category: CategoryMeta {
                key: key.to_string(),
                display_name: key.to_string(),
                priority: 10,
            },
            ai_override: None,
            publish_override: None,
            sources: vec![SourceConfig {
                key: "source".to_string(),
                display_name: "Source".to_string(),
                feed_url: feed_url.to_string(),
                feed_kind: FeedKind::Rss,
                priority: 10,
                enabled: true,
            }],
        }
    }

    fn env_with_ai() -> EnvConfig {
        // W14-B：EnvConfig 含私有 file_values 字段后，模块外不能再用
        // 函数式更新语法（FRU 要求全部字段可见），改为逐字段赋值。
        let mut env = EnvConfig::default();
        env.openai_api_key = Some(rss_ai_news_domain::SecretString::new("sk-test"));
        env.openai_base_url = Some("https://api.example.test/v1".to_string());
        env
    }

    fn loaded(app: AppConfig, categories: Vec<CategoryConfig>, env: EnvConfig) -> LoadedConfig {
        LoadedConfig {
            env,
            app,
            categories,
            source_secrets: crate::SourceSecrets::default(),
            config_sha256: String::new(),
            cli_overrides: crate::CliOverrides::default(),
            decision: Default::default(),
        }
    }

    #[test]
    fn invalid_urls_do_not_echo_secrets_in_diagnostics() {
        let mut category = category("ai", "not a URL?key=private-url-secret");
        category.ai_override = Some(crate::AiOverride {
            base_url: Some("bad URL private-base-secret".into()),
            ..Default::default()
        });
        let error =
            run_structural_checks(&app(false), &[category], &EnvConfig::default()).unwrap_err();
        assert!(!error.to_string().contains("private-url-secret"));
        assert!(!error.to_string().contains("private-base-secret"));
    }

    #[test]
    fn extraction_strategies_reject_unknown_duplicate_and_empty() {
        for names in [vec![], vec!["unknown"], vec!["readability", "readability"]] {
            let mut app = app(false);
            app.extractor.strategy_order = names.into_iter().map(str::to_string).collect();
            assert!(
                run_structural_checks(
                    &app,
                    &[category("ai", "https://example.test/feed")],
                    &EnvConfig::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn missing_openai_key_with_ai_enabled_fails() {
        let err = run_general_checks(
            &app(true),
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("missing OpenAI env fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn missing_openai_key_with_ai_disabled_is_ok() {
        run_general_checks(
            &app(false),
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect("OpenAI env is optional when AI disabled");
    }

    #[test]
    fn missing_github_token_for_remote_publish_fails() {
        let mut app = app(false);
        app.publish.github_owner = "owner".to_string();
        app.publish.github_repo = "repo".to_string();
        let config = loaded(app, vec![], EnvConfig::default());

        let err = run_command_checks(&config, CommandKind::Publish, &CommandFlags::default())
            .expect_err("missing token fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn missing_github_token_with_local_only_is_ok() {
        let mut app = app(false);
        app.publish.github_owner = "owner".to_string();
        app.publish.github_repo = "repo".to_string();
        let config = loaded(app, vec![], EnvConfig::default());

        run_command_checks(
            &config,
            CommandKind::Publish,
            &CommandFlags { local_only: true },
        )
        .expect("local-only skips GitHub token");
    }

    #[test]
    fn ai_run_with_ai_disabled_returns_specific_error() {
        let config = loaded(app(false), vec![], EnvConfig::default());
        let err = run_command_checks(&config, CommandKind::AiRun, &CommandFlags::default())
            .expect_err("ai-run disabled fails");
        assert!(matches!(err, ConfigError::AiRunWhileDisabled));
    }

    #[test]
    fn rsshub_placeholder_without_base_url_fails() {
        let err = run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB}/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("missing RSSHub base fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn rsshub_base_url_placeholder_alias_without_base_url_fails() {
        let err = run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB_BASE_URL}/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("missing RSSHub base for alias fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
        assert!(
            err.to_string().contains("RSSHub base URL placeholder"),
            "diagnostic should describe both supported placeholders: {err}"
        );
    }

    #[test]
    fn rsshub_base_url_placeholder_alias_with_base_url_is_valid() {
        run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB_BASE_URL}/feed")],
            &{
                let mut env = EnvConfig::default();
                env.rsshub_base_url = Some("http://rsshub:1200/".to_string());
                env
            },
            None,
        )
        .expect("RSSHUB_BASE_URL placeholder alias expands before URL validation");
    }

    #[test]
    fn duplicate_category_key_fails() {
        let categories = vec![
            category("ai", "https://example.test/1"),
            category("ai", "https://example.test/2"),
        ];
        let err = run_general_checks(&app(false), &categories, &EnvConfig::default(), None)
            .expect_err("duplicate category fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn category_key_with_parent_dir_traversal_fails() {
        // codex P2-2：key 含 `..` 会被代入 {category_key} 与 categories/<key>.toml，
        // 渲染出逃出发布根的路径；必须在 validate 阶段（而非 publish 阶段）拦下。
        let err = run_general_checks(
            &app(false),
            &[category("../evil", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("traversal category key must fail validation");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
        assert!(
            err.to_string().contains("single safe path component"),
            "diagnostic should explain the path-safety requirement: {err}"
        );
    }

    #[test]
    fn category_key_with_path_separator_fails() {
        let err = run_general_checks(
            &app(false),
            &[category("a/b", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("category key with '/' must fail validation");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn category_key_with_trailing_separator_fails() {
        // codex P2 复审：尾随 `/` 会被 Path::components 规约掉、只剩单 Normal 组件，
        // 但 "ai/" 在文件系统归一到与 "ai" 同一发布路径；必须按原始分隔符直接拒。
        for bad in ["ai/", "ai/.", "ai\\"] {
            let result = run_general_checks(
                &app(false),
                &[category(bad, "https://example.test/feed")],
                &EnvConfig::default(),
                None,
            );
            assert!(
                matches!(result, Err(ConfigError::ValidationFailed { .. })),
                "trailing-separator key {bad:?} must fail validation, got {result:?}"
            );
        }
    }

    #[test]
    fn safe_slug_category_key_is_accepted() {
        // 下划线 / 连字符 / 点的普通 slug 是合法单段路径组件，不应被路径安全检查误伤。
        run_general_checks(
            &app(false),
            &[category("ai-ml_v2.x", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect("safe slug category key should pass validation");
    }

    #[test]
    fn invalid_feed_url_fails() {
        let err = run_general_checks(
            &app(false),
            &[category("ai", "not a url")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("invalid URL fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn unsupported_schema_version_fails() {
        let mut app = app(false);
        app.schema_version = "2".to_string();
        let err = run_general_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
            None,
        )
        .expect_err("unsupported schema fails");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn structural_checks_ignore_missing_openai_env_when_ai_enabled() {
        run_structural_checks(
            &app(true),
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect("structural checks ignore missing OPENAI_* when ai enabled");
    }

    #[test]
    fn structural_checks_ignore_missing_rsshub_env_when_placeholder_used() {
        run_structural_checks(
            &app(false),
            &[category("ai", "{RSSHUB}/feed")],
            &EnvConfig::default(),
        )
        .expect("structural checks ignore missing RSSHUB_BASE_URL placeholder");
    }

    fn env_with_rsshub(base_url: &str) -> EnvConfig {
        let mut env = EnvConfig::default();
        env.rsshub_base_url = Some(base_url.to_string());
        env
    }

    /// R3-5: an RSSHub base URL that is set but invalid is an environment
    /// problem of ingest, not a structural config error, so `run` (which only
    /// runs structural checks at load) still reaches ai-run and publish.
    #[test]
    fn structural_checks_ignore_invalid_rsshub_base_url_expansion() {
        run_structural_checks(
            &app(false),
            &[category("ai", "{RSSHUB}/feed.xml")],
            &env_with_rsshub("feeds.internal"),
        )
        .expect("structural checks validate the template, not the env expansion");
    }

    /// R3G-B5: whether a template is a valid URL depends on the base it is
    /// expanded with (`:notaport` is a port after a bare host but a path
    /// segment after `https://hub.example/prefix`), so the structural layer,
    /// which has no base, does not judge it.
    #[test]
    fn structural_checks_accept_a_template_whose_validity_depends_on_the_base() {
        run_structural_checks(
            &app(false),
            &[category("ai", "{RSSHUB}:notaport/feed.xml")],
            &EnvConfig::default(),
        )
        .expect("a template is only checked against the real base URL");
    }

    #[test]
    fn structural_checks_still_reject_an_empty_feed_url() {
        let err = run_structural_checks(&app(false), &[category("ai", " ")], &EnvConfig::default())
            .expect_err("an empty feed_url fails whatever the base");
        assert!(err.to_string().contains("sources[0].feed_url"), "{err}");
    }

    #[test]
    fn general_checks_accept_a_port_like_suffix_after_a_path_prefixed_base() {
        run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB}:notaport/feed.xml")],
            &env_with_rsshub("https://hub.example/prefix"),
            None,
        )
        .expect("https://hub.example/prefix:notaport/feed.xml is a valid URL");
    }

    #[test]
    fn general_checks_reject_a_port_like_suffix_after_a_bare_base() {
        let err = run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB}:notaport/feed.xml")],
            &env_with_rsshub("https://hub.example"),
            None,
        )
        .expect_err("https://hub.example:notaport/feed.xml has an invalid port");
        let text = err.to_string();
        assert!(text.contains("sources[0].feed_url"), "{text}");
        assert!(text.contains("RSSHUB_BASE_URL"), "{text}");
    }

    /// R3G-B5: `feeds.internal:1200/feed.xml` parses as a URL with the custom
    /// scheme `feeds.internal` and no host, which the HTTP fetcher cannot
    /// request.
    #[test]
    fn general_checks_reject_an_expansion_without_an_http_scheme() {
        let categories = [category("ai", "{RSSHUB}/feed.xml")];
        let env = env_with_rsshub("feeds.internal:1200");
        run_structural_checks(&app(false), &categories, &env)
            .expect("structural checks do not depend on the base URL");
        let err = run_general_checks(&app(false), &categories, &env, None)
            .expect_err("the expansion is not an http(s) URL");
        let text = err.to_string();
        assert!(text.contains("sources[0].feed_url"), "{text}");
        assert!(text.contains("RSSHUB_BASE_URL"), "{text}");
        assert!(!text.contains("feeds.internal"), "URL echoed: {text}");
    }

    #[test]
    fn general_checks_reject_an_invalid_rsshub_base_url_expansion() {
        let err = run_general_checks(
            &app(false),
            &[category("ai", "{RSSHUB}/feed.xml")],
            &env_with_rsshub("feeds.internal"),
            None,
        )
        .expect_err("the expanded URL is invalid");
        let text = err.to_string();
        assert!(text.contains("sources[0].feed_url"), "{text}");
        assert!(text.contains("RSSHUB_BASE_URL"), "{text}");
    }

    /// After loading, placeholders are already expanded (with whatever
    /// RSSHUB_BASE_URL held), so the ingest preflight checks the effective
    /// URL of every enabled source.
    #[test]
    fn ingest_command_checks_reject_a_feed_url_broken_by_expansion() {
        let config = loaded(
            app(false),
            vec![category("ai", "feeds.internal/feed.xml")],
            env_with_rsshub("feeds.internal"),
        );
        let err = run_command_checks(&config, CommandKind::Ingest, &CommandFlags::default())
            .expect_err("ingest preflight rejects the effective URL");
        let text = err.to_string();
        assert!(text.contains("sources[0].feed_url"), "{text}");
        assert!(text.contains("RSSHUB_BASE_URL"), "{text}");
    }

    /// After loading, only the loader knows which URLs came from a
    /// placeholder; those must be http(s) URLs with a host.
    #[test]
    fn ingest_command_checks_reject_an_expansion_without_an_http_scheme() {
        let mut config = loaded(
            app(false),
            vec![category("ai", "feeds.internal:1200/feed.xml")],
            env_with_rsshub("feeds.internal:1200"),
        );
        config.source_secrets.mark_rsshub_expanded("ai", "source");
        let err = run_command_checks(&config, CommandKind::Ingest, &CommandFlags::default())
            .expect_err("ingest preflight rejects a custom-scheme expansion");
        let text = err.to_string();
        assert!(text.contains("sources[0].feed_url"), "{text}");
        assert!(text.contains("RSSHUB_BASE_URL"), "{text}");
    }

    #[test]
    fn ingest_command_checks_accept_a_valid_effective_feed_url() {
        let mut config = loaded(
            app(false),
            vec![category("ai", "https://rsshub.example.test/feed.xml")],
            env_with_rsshub("https://rsshub.example.test"),
        );
        config.source_secrets.mark_rsshub_expanded("ai", "source");
        run_command_checks(&config, CommandKind::Ingest, &CommandFlags::default())
            .expect("valid effective URL passes");
    }

    #[test]
    fn structural_checks_still_fail_on_unsupported_schema() {
        let mut app = app(false);
        app.schema_version = "2".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("structural checks still enforce schema_version");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn path_template_parent_dir_fails() {
        let mut app = app(false);
        app.publish.template.path_template = "../{YYYYMMDD}.md".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("path template must stay inside publish root");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn path_template_backslash_fails() {
        let mut app = app(false);
        app.publish.template.path_template = r"{CATEGORY_KEY}\{YYYYMMDD}.md".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("path template must use slash separators");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn path_template_without_date_fails() {
        let mut app = app(false);
        app.publish.template.path_template = "{CATEGORY_KEY}/latest.md".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("path template must distinguish report dates");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn path_template_accepts_split_date_tokens() {
        let mut app = app(false);
        app.publish.template.path_template = "{CATEGORY_KEY}/{YYYY}/{MM}/{DD}.md".to_string();
        run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect("split date path tokens distinguish report dates");
    }

    /// The control-character diagnostics a structural check reports.
    fn control_character_errors(app: &AppConfig, categories: &[CategoryConfig]) -> Vec<String> {
        match run_structural_checks(app, categories, &EnvConfig::default()) {
            Ok(()) => Vec::new(),
            Err(error) => error
                .errors()
                .into_iter()
                .filter(|message| message.contains("must not contain control characters"))
                .collect(),
        }
    }

    /// R20-1 (T2): a report path template with a control character (Unicode
    /// Cc: tab, newline, carriage return, ...) is rejected, in app.toml and in
    /// a category's override, naming the character.
    #[test]
    fn path_templates_with_control_characters_are_rejected() {
        for (control, shown) in [('\t', "'\\t'"), ('\n', "'\\n'"), ('\r', "'\\r'")] {
            let mut app = app(false);
            app.publish.template.path_template = format!("{{category_key}}/{{date}}{control}.md");
            let found =
                control_character_errors(&app, &[category("ai", "https://example.test/feed")]);
            assert_eq!(found.len(), 1, "{control:?}: {found:?}");
            assert_eq!(
                found[0],
                format!(
                    "must not contain control characters (tab, newline, carriage return, ...): \
                     found {shown}"
                )
            );

            let app = self::app(false);
            let mut category = category("ai", "https://example.test/feed");
            category.publish_override = Some(PublishOverride {
                max_items_per_report: None,
                min_importance_score: None,
                include_unscored: None,
                path_template: Some(format!("custom/ai{control}/{{YYYYMMDD}}.md")),
            });
            let found = control_character_errors(&app, &[category]);
            assert_eq!(found.len(), 1, "override {control:?}: {found:?}");
        }
    }

    /// R20-1 (T2): the other two parts of a registered report path, the
    /// category key (substituted for `{category_key}`) and the output root,
    /// are held to the same rule.
    #[test]
    fn category_keys_and_the_output_root_with_control_characters_are_rejected() {
        let found = control_character_errors(
            &app(false),
            &[category("ai\tml", "https://example.test/feed")],
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("category key \"ai\\tml\""),
            "{}",
            found[0]
        );

        let mut app = app(false);
        app.publish.local_output_dir = "out\nput".into();
        let found = control_character_errors(&app, &[category("ai", "https://example.test/feed")]);
        assert_eq!(
            found,
            vec![
                "must not contain control characters (tab, newline, carriage return, ...): found \
                 '\\n'"
                    .to_string()
            ]
        );
    }

    /// R20-4: a category key with a control character is reported without
    /// printing one: the diagnostic's source is `categories/<key>.toml` with
    /// the key escaped, and every field and message is free of control
    /// characters too (here also an unknown placeholder name holding one).
    /// The `\n` between the lines of the rendered report is the only one.
    #[test]
    fn diagnostics_never_print_a_control_character() {
        let mut category = category("c\tat", "https://example.test/feed");
        category.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("custom/{a\tb}/{YYYYMMDD}.md".to_string()),
        });

        let error = run_structural_checks(&app(false), &[category], &EnvConfig::default())
            .expect_err("a key with a tab is rejected");

        let shown = error.to_string();
        assert!(
            !shown.chars().any(|ch| ch != '\n' && ch.is_control()),
            "{shown:?}"
        );
        let ConfigError::ValidationFailed { report } = error else {
            panic!("{error:?}");
        };
        assert!(
            report
                .diagnostics
                .iter()
                .all(|diagnostic| diagnostic.source_file == "categories/c\\tat.toml"),
            "{report:?}"
        );
    }

    /// R20-1 (T2): printable non-ASCII is not a control character: a path
    /// template, category key and output root with `L'équipe` pass.
    #[test]
    fn printable_non_ascii_in_report_paths_is_accepted() {
        let mut app = app(false);
        app.publish.template.path_template = "L'équipe/{category_key}/{date}.md".to_string();
        app.publish.local_output_dir = "sortie/L'équipe".into();

        run_structural_checks(
            &app,
            &[category("équipe", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect("printable non-ASCII is allowed");
    }

    #[test]
    fn category_path_template_can_omit_category_token() {
        let app = app(false);
        let mut category = category("ai", "https://example.test/feed");
        category.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("custom/ai/{YYYY}/{YYYYMMDD}.md".to_string()),
        });

        run_structural_checks(&app, &[category], &EnvConfig::default())
            .expect("category-specific path already separates categories");
    }

    #[test]
    fn category_path_template_still_requires_date_token() {
        let app = app(false);
        let mut category = category("ai", "https://example.test/feed");
        category.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("custom/ai/latest.md".to_string()),
        });

        let err = run_structural_checks(&app, &[category], &EnvConfig::default())
            .expect_err("category path template must distinguish report dates");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn cross_category_path_collision_fails_when_overrides_collapse_to_same_path() {
        // 两个分类用相同的硬编码 path_template（合法形式：含日期 token，不含 category token），
        // 渲染出的样本路径完全相同 → 必须被 validate 拦下，否则运行时会互相覆盖。
        let app = app(false);
        let mut a = category("ai", "https://example.test/a");
        a.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("shared/{YYYYMMDD}.md".to_string()),
        });
        let mut b = category("ml", "https://example.test/b");
        b.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("shared/{YYYYMMDD}.md".to_string()),
        });

        let err = run_structural_checks(&app, &[a, b], &EnvConfig::default())
            .expect_err("path collision across categories must be a validate-time error");
        match err {
            ConfigError::ValidationFailed { report } => {
                let rendered = format!("{report:?}");
                assert!(
                    rendered.contains("collides across categories")
                        && rendered.contains("ai")
                        && rendered.contains("ml"),
                    "diagnostic should name both colliding categories: {rendered}"
                );
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
    }

    #[test]
    fn cross_category_path_with_category_token_does_not_collide() {
        // 即使两个分类都启用了 override，只要 path_template 含 {category_key}/{CATEGORY_KEY}
        // 占位符，渲染出的路径会因 key 不同而自然分离，不应触发 collision。
        let app = app(false);
        let mut a = category("ai", "https://example.test/a");
        a.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("custom/{category_key}/{YYYYMMDD}.md".to_string()),
        });
        let mut b = category("ml", "https://example.test/b");
        b.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("custom/{category_key}/{YYYYMMDD}.md".to_string()),
        });

        run_structural_checks(&app, &[a, b], &EnvConfig::default())
            .expect("{category_key} token must keep distinct categories on distinct paths");
    }

    #[test]
    fn cross_category_collision_detected_when_only_one_category_has_override() {
        // 边界场景：一个分类继承全局模板（含 {CATEGORY_KEY}，渲染出 "AI/.../..." 大写），
        // 另一个分类用 override 写死成与之同形的路径。collision 检查必须能跨"全局 vs 覆盖"
        // 路径来源比对。
        let app = app(false);
        // 全局默认 path_template = "{CATEGORY_KEY}/{YYYY}/{YYYYMMDD}.md"
        // ai 继承 → 渲染为 "AI/2026/20260103.md"
        let a = category("ai", "https://example.test/a");
        let mut b = category("ml", "https://example.test/b");
        b.publish_override = Some(PublishOverride {
            max_items_per_report: None,
            min_importance_score: None,
            include_unscored: None,
            path_template: Some("AI/{YYYY}/{YYYYMMDD}.md".to_string()),
        });

        let err = run_structural_checks(&app, &[a, b], &EnvConfig::default())
            .expect_err("collision across global-fallback vs override paths must be caught");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn report_template_without_items_fails() {
        let mut app = app(false);
        app.publish.template.report_template = "{frontmatter}\n# {title_md}\n".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("report template must include items");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn template_unknown_placeholder_fails() {
        let mut app = app(false);
        app.publish.template.report_template = "{frontmatter}\n# {titel_md}\n{items}".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("unknown template placeholder must fail fast");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn template_unmatched_brace_fails() {
        let mut app = app(false);
        app.publish.template.item_template =
            "## {item_title_md}\n\n{summary_blockquote".to_string();
        let err = run_structural_checks(
            &app,
            &[category("ai", "https://example.test/feed")],
            &EnvConfig::default(),
        )
        .expect_err("unmatched template brace must fail fast");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn tokens_per_minute_zero_is_valid() {
        let mut env = env_with_ai();
        env.rsshub_base_url = Some("https://rsshub.example.test".to_string());
        run_general_checks(
            &app(true),
            &[category("ai", "https://example.test/feed")],
            &env,
            None,
        )
        .expect("tokens_per_minute=0 is valid");
    }

    // ── W14-B：全局凭证 gate 按继承关系放宽 + filter 范围判定 ──────────────

    /// 板块自带凭证：把 `category()` fixture 加上 base_url + api_key_env 覆盖。
    fn self_credentialed(mut category: CategoryConfig) -> CategoryConfig {
        category.ai_override = Some(crate::AiOverride {
            base_url: Some("https://api.example.test/v1".to_string()),
            api_key_env: Some("CATEGORY_KEY_ENV".to_string()),
            ..crate::AiOverride::default()
        });
        category
    }

    #[test]
    fn global_openai_env_not_required_when_all_categories_self_credentialed() {
        run_general_checks(
            &app(true),
            &[self_credentialed(category(
                "ai",
                "https://example.test/feed",
            ))],
            &EnvConfig::default(),
            None,
        )
        .expect("self-credentialed categories do not require global OPENAI_*");
    }

    #[test]
    fn global_openai_env_required_when_any_category_inherits() {
        let err = run_general_checks(
            &app(true),
            &[
                self_credentialed(category("ai", "https://example.test/feed")),
                category("ml", "https://example.test/ml"),
            ],
            &EnvConfig::default(),
            None,
        )
        .expect_err("inheriting category requires global OPENAI_*");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn category_filter_scopes_global_gate_to_selected_category() {
        let categories = [
            self_credentialed(category("ai", "https://example.test/feed")),
            category("ml", "https://example.test/ml"),
        ];
        // 选中自带凭证的板块：继承板块不在范围内，全局可空。
        run_general_checks(&app(true), &categories, &EnvConfig::default(), Some("ai"))
            .expect("filter to self-credentialed category skips global gate");
        // 选中继承板块：仍要求全局。
        run_general_checks(&app(true), &categories, &EnvConfig::default(), Some("ml"))
            .expect_err("filter to inheriting category requires global OPENAI_*");
    }

    #[test]
    fn global_openai_env_still_required_with_zero_categories() {
        // 保守兜底：零板块（或 filter 未命中）保持旧语义要求全局凭证
        // （backfill 等跨板块路径固定用全局）。
        let err = run_general_checks(&app(true), &[], &EnvConfig::default(), None)
            .expect_err("zero categories keeps legacy global requirement");
        assert!(matches!(err, ConfigError::ValidationFailed { .. }));
    }

    #[test]
    fn category_base_url_must_be_valid_url() {
        let mut invalid = category("ai", "https://example.test/feed");
        invalid.ai_override = Some(crate::AiOverride {
            base_url: Some("not a url".to_string()),
            ..crate::AiOverride::default()
        });
        let err = run_structural_checks(&app(false), &[invalid], &EnvConfig::default())
            .expect_err("invalid category base_url fails structurally");
        assert!(
            err.to_string().contains("base_url"),
            "diagnostic should point at base_url: {err}"
        );
    }
}
