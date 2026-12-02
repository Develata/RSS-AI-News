use rss_ai_news_storage::RuleVersionRepository;
use std::io::{self, Write};

use rss_ai_news_config::{self as config, CategoryConfig};
use rss_ai_news_runtime::{PublishFlow, RebuildReportFlow, RebuildReportOptions, RuntimeError};
use serde::Serialize;

use crate::{
    args::{Cli, RebuildReportArgs},
    commands::backfill::parse_date_start,
    context_factory::{build_rebuild_report_deps, open_read_storage},
    error::CliError,
    output::CommandSummary,
};

#[derive(Debug, Clone, Serialize)]
pub struct RebuildReportCommandSummary {
    pub publish_record_id: i64,
    pub category: String,
    pub date: String,
    pub output_path: Option<String>,
    pub markdown_bytes: u32,
    pub items: u32,
    /// The rendered report when no `--output` file was given. Pretty mode
    /// prints only this (so stdout can be redirected into a `.md` file);
    /// JSON mode carries it inside the single envelope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
}

impl CommandSummary for RebuildReportCommandSummary {
    fn render_pretty(&self, writer: &mut dyn Write) -> io::Result<()> {
        if let Some(markdown) = &self.markdown {
            // Byte-identical to the file `--output` would write.
            return writer.write_all(markdown.as_bytes());
        }
        writeln!(writer, "Rebuild report completed:")?;
        writeln!(writer, "  Publish record: {}", self.publish_record_id)?;
        writeln!(writer, "  Category:       {}", self.category)?;
        writeln!(writer, "  Date:           {}", self.date)?;
        writeln!(writer, "  Markdown bytes: {}", self.markdown_bytes)?;
        if let Some(path) = &self.output_path {
            writeln!(writer, "  Output:         {path}")?;
        }
        Ok(())
    }
}

pub async fn run(
    cli: &Cli,
    args: &RebuildReportArgs,
) -> Result<RebuildReportCommandSummary, CliError> {
    let loaded = config::load_skip_env_checks(&cli.config_dir, None, cli.to_cli_overrides())?;
    let categories: Vec<CategoryConfig> = loaded.categories_filtered().cloned().collect();
    let pool = open_read_storage(&loaded).await?;
    let ctx = build_rebuild_report_deps(&loaded, &pool)?;
    let rule_version_repo = rss_ai_news_storage::RuleVersionRepo::new_with_storage(pool.clone());

    let record = if let Some(id) = args.publish_id {
        ctx.publish_record_repo
            .find_by_id(id)
            .await?
            .ok_or_else(|| CliError::PublishRecordNotFound {
                idempotency_key: format!("id:{id}"),
            })?
    } else {
        let date = args.date.as_deref().ok_or_else(|| {
            CliError::Runtime(RuntimeError::Config(
                "rebuild-report requires --publish-id or --date with --category".to_string(),
            ))
        })?;
        let _ = parse_date_start(Some(date))?;
        let category = super::ai_run::select_category(cli, &categories)?;
        // F15-3: rebuild-report 仅用 render_version 重建 idempotency key，
        // 只读 active_rule；缺失时明确失败，不自动 seed。force 模式由 publish 命令
        // 单独负责，不在 rebuild-report 复制语义。
        let render_version = rule_version_repo
            .active_rule("render")
            .await?
            .ok_or_else(|| CliError::Runtime(RuntimeError::Config("no active render rule".into())))?
            .id;
        let key = PublishFlow::build_idempotency_key(&category.category.key, date, render_version);
        ctx.publish_record_repo
            .find_by_idempotency_key(&key)
            .await?
            .ok_or_else(|| CliError::PublishRecordNotFound {
                idempotency_key: key,
            })?
    };
    // R21-2: checked before anything is rendered.
    let registered = if args.to_registered_path {
        Some(registered_path(&record)?)
    } else {
        None
    };

    let category = categories
        .iter()
        .find(|cat| cat.category.key == record.category_key)
        .ok_or_else(|| {
            CliError::Runtime(RuntimeError::Config(format!(
                "category {:?} not found",
                record.category_key
            )))
        })?;
    let report = RebuildReportFlow::new(ctx.clone())
        .rebuild(RebuildReportOptions {
            publish_record_id: record.id,
            category_display_name: category.category.display_name.clone(),
            report_title: format!("{} {}", category.category.display_name, record.report_date),
            generated_at_override: None,
        })
        .await?;

    let items = ctx
        .publish_item_repo
        .list_by_publish_record(record.id)
        .await?
        .len();
    let markdown_bytes = u32::try_from(report.markdown_content.len()).unwrap_or(u32::MAX);
    let output = match registered {
        Some(path) => Some((path, "--to-registered-path")),
        None => args.output.clone().map(|path| (path, "--output")),
    };
    let (output_path, markdown) = match output {
        Some((path, flag)) => {
            // R11-5: atomic and durable, never through a link or into a
            // FIFO: a path that exists must be a regular file.
            refuse_non_regular_output(&path, flag)?;
            rss_ai_news_publish::replace_file_atomically(&path, report.markdown_content.as_bytes())
                .await
                .map_err(RuntimeError::from)?;
            (Some(path.display().to_string()), None)
        }
        None => (None, Some(report.markdown_content)),
    };
    Ok(RebuildReportCommandSummary {
        publish_record_id: record.id,
        category: record.category_key,
        date: record.report_date,
        output_path,
        markdown_bytes,
        items: u32::try_from(items).unwrap_or(u32::MAX),
        markdown,
    })
}

/// R21-2 (W1): the report path publish record `record` registered, for
/// `--to-registered-path`, so no path is copied by a human. Refused (nothing
/// written; stop and hand off) when it registered none, or when the path
/// holds a control character (registered before T2); shown escaped.
fn registered_path(
    record: &rss_ai_news_storage::PublishRecord,
) -> Result<std::path::PathBuf, CliError> {
    let id = record.id;
    let reason = match record.local_path.as_deref() {
        None | Some("") => format!("publish record {id} has no registered report path"),
        Some(path) if path.chars().any(char::is_control) => format!(
            "the registered report path of publish record {id}, {path:?}, contains a control \
             character (registered before such paths were rejected)"
        ),
        Some(path) => return Ok(std::path::PathBuf::from(path)),
    };
    Err(CliError::RebuildRegisteredPathUnusable { reason })
}

/// R11-5: `--output` names a regular file or nothing: anything else that
/// exists there (a symlink, a FIFO, a socket, a device, a directory) is
/// refused from its `symlink_metadata` alone, without opening it. The same
/// holds for the registered path (R21-2); `flag` names where it came from.
fn refuse_non_regular_output(path: &std::path::Path, flag: &'static str) -> Result<(), CliError> {
    let file_type = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(CliError::Io(error)),
    };
    if file_type.is_file() {
        return Ok(());
    }
    Err(CliError::RebuildOutputNotARegularFile {
        flag,
        path: path.display().to_string(),
        kind: special_file_kind(&file_type),
    })
}

fn special_file_kind(file_type: &std::fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        return "symlink";
    }
    if file_type.is_dir() {
        return "directory";
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if file_type.is_fifo() {
            return "FIFO";
        }
        if file_type.is_socket() {
            return "socket";
        }
        if file_type.is_block_device() || file_type.is_char_device() {
            return "device";
        }
    }
    "special file"
}
