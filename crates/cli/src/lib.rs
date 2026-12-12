//! Command interface: clap-based parser + output formatting.

pub mod args;
pub mod commands;
pub mod context_factory;
pub mod db_url;
pub mod error;
pub mod exit_code;
pub mod output;

use clap::Parser;

pub use exit_code::ExitCode;

use rss_ai_news_observability::MetricsEndpoint;

use crate::{
    args::Cli,
    commands::dispatch_checked,
    output::{OutputFormat, OutputWriter},
};

async fn start_metrics_endpoint(raw_bind: &str) -> Option<MetricsEndpoint> {
    let bind = raw_bind.trim();
    if bind.is_empty() {
        return None;
    }
    let addr: std::net::SocketAddr = match bind.parse() {
        Ok(addr) => addr,
        Err(error) => {
            eprintln!(
                "[observability] --metrics-bind {bind:?} 不是合法 SocketAddr: {error}; 跳过 metrics server"
            );
            return None;
        }
    };
    match MetricsEndpoint::bind(addr).await {
        Ok(endpoint) => Some(endpoint),
        Err(error) => {
            eprintln!("[observability] --metrics-bind {addr} 监听失败: {error}");
            None
        }
    }
}

pub async fn run() -> ExitCode {
    run_with(Cli::parse()).await
}

/// [`run`] for a parsed command line: the invocation checks, then logging and
/// metrics, then the command. Public so that a test can drive the startup
/// order with its own arguments (R22-2).
pub async fn run_with(cli: Cli) -> ExitCode {
    let mut writer = OutputWriter::new(OutputFormat::from(cli.output_format));
    // The failure envelope names the command the user invoked; many errors
    // (config, storage, runtime) do not know it themselves.
    let command = cli.command.name();
    let (_guard, result) = match commands::check_invocation(&cli) {
        // Rejected before any side effect (log file, metrics listener).
        Err(error) => (None, Err(error)),
        Ok(()) => {
            // F15-13 W9-F1: 持有 tracing-appender 的 WorkerGuard 到 run() 结束，
            // 让 non-blocking writer 在进程退出前 flush 完所有日志。--log-file 为
            // 空时 init() 返 None（stderr 模式），_guard 是 None 也无副作用。
            let guard = rss_ai_news_observability::tracing_init::init(
                rss_ai_news_observability::tracing_init::InitOptions {
                    log_level: cli.log_level.clone(),
                    log_format: cli.log_format.as_str().to_string(),
                    log_file: cli.log_file.clone(),
                },
            );
            let endpoint = start_metrics_endpoint(&cli.metrics_bind).await;
            let recorder = endpoint.as_ref().map(MetricsEndpoint::shared_recorder);
            let result = dispatch_checked(cli, &mut writer, recorder).await;
            if let Some(endpoint) = endpoint {
                endpoint.shutdown().await;
            }
            (guard, result)
        }
    };
    match result {
        Ok(exit) => exit,
        Err(error) => {
            let exit = error.exit_code();
            // W11-P4-fix2.H2 lint：emit_failure 返 io::Result（写 stderr），
            // 进程即将退出的错误路径，stderr 关闭等故障无救赎；显式 `.ok()`
            // 表达 "尽力 emit + 失败不阻断 exit"，比 `let _ =` 通过 lint。
            writer.emit_failure(command, &error).ok();
            exit
        }
    }
}
