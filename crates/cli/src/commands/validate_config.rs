use std::io::{self, Write};

use rss_ai_news_config as config;
use serde::Serialize;

use crate::{args::Cli, error::CliError, output::CommandSummary};

#[derive(Debug, Clone, Serialize)]
pub struct ValidateConfigSummary {
    pub config_dir: String,
    pub category_count: u32,
    pub source_count: u32,
    pub config_sha256: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<config::validate::ConfigWarning>,
}

impl CommandSummary for ValidateConfigSummary {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        writeln!(writer, "Config valid:")?;
        writeln!(writer, "  Config dir:     {}", self.config_dir)?;
        writeln!(writer, "  Categories:     {}", self.category_count)?;
        writeln!(writer, "  Sources:        {}", self.source_count)?;
        writeln!(writer, "  Config SHA-256: {}", self.config_sha256)?;
        for warning in &self.warnings {
            match &warning.category {
                Some(category) => writeln!(
                    writer,
                    "  Warning [{}] {} (category {}): {}",
                    warning.code, warning.field, category, warning.message
                )?,
                None => writeln!(
                    writer,
                    "  Warning [{}] {}: {}",
                    warning.code, warning.field, warning.message
                )?,
            }
        }
        Ok(())
    }
}

pub async fn run(cli: &Cli) -> Result<ValidateConfigSummary, CliError> {
    let mut overrides = cli.to_cli_overrides();
    // Logging has already been initialized from CLI flags. Inspect the actual
    // TOML values here, before the CLI defaults can hide ineffective settings.
    overrides.log_level = None;
    overrides.log_format = None;
    let loaded = config::load(&cli.config_dir, None, overrides)?;
    // 部署前置门禁要与数据库命令一致：PG 用到 `hostaddr` 时同样 exit 78。
    crate::db_url::check_pg_hostaddr(
        loaded.app.database.driver,
        loaded.env.database_url.as_deref(),
        rss_ai_news_storage::pghostaddr_set(),
    )?;
    // W14-B：诊断命令全量审计每个板块的 AI 凭证可解析性（普通 load 只按
    // filtered 范围做全局 gate + ai-run 选定板块后 fail-fast，不查未选板块）。
    config::audit_ai_credentials(&loaded)?;
    let mut warnings = config::validate::config_warnings(&loaded);
    warnings.extend(decision_warnings(&loaded)?);
    for c in &loaded.categories {
        if let Some(w) = super::screening::prepare(&loaded, c)?.and_then(|p| p.warning()) {
            warnings.push(w);
        }
    }
    Ok(ValidateConfigSummary {
        config_dir: cli.config_dir.display().to_string(),
        category_count: loaded.categories.len() as u32,
        source_count: loaded
            .categories
            .iter()
            .map(|category| category.sources.len() as u32)
            .sum(),
        warnings,
        config_sha256: loaded.config_sha256,
    })
}

/// Typed-decision sections (ADR 0010): only validate-config reads them in
/// Phase A. Issues fail like config errors; warnings join the config ones.
/// The env check only learns whether the key variable is set, never its value.
fn decision_warnings(
    loaded: &config::LoadedConfig,
) -> Result<Vec<config::validate::ConfigWarning>, CliError> {
    let sections = &loaded.decision;
    if sections.app.is_none() && sections.categories.is_empty() {
        return Ok(Vec::new());
    }
    let categories: Vec<_> = sections
        .categories
        .iter()
        .map(|section| rss_ai_news_decision::CategorySection {
            source: &section.source,
            category_key: &section.category_key,
            value: &section.value,
        })
        .collect();
    let has_env = |name: &str| loaded.env.resolve_secret(name).is_some();
    let report =
        rss_ai_news_decision::validate_sections(sections.app.as_ref(), &categories, Some(&has_env));
    if !report.issues.is_empty() {
        let diagnostics = report
            .issues
            .into_iter()
            .map(|issue| config::Diagnostic::new(issue.source, issue.field, issue.message))
            .collect();
        return Err(CliError::Config(config::ConfigError::ValidationFailed {
            report: config::DiagnosticReport::new(diagnostics),
        }));
    }
    Ok(report
        .warnings
        .into_iter()
        .map(|warning| config::validate::ConfigWarning {
            code: warning.code,
            field: warning.field,
            message: warning.message,
            category: warning.category,
        })
        .collect())
}
