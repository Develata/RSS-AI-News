mod docker;
mod journeys;
mod postgres;
mod release;
mod sqlite;
mod static_checks;
mod workspace;

use crate::Lane;

use super::executor::{LaneExecutor, ProcessOutput};

pub(crate) fn run(lane: Lane, executor: &mut LaneExecutor<'_>) {
    match lane {
        Lane::Static => static_checks::run(executor),
        Lane::Workspace => workspace::run(executor),
        Lane::Sqlite => sqlite::run(executor),
        Lane::Postgres => postgres::run(executor),
        Lane::Docker => docker::run(executor),
        Lane::Release => release::run(executor),
    }
}

/// Never build, start or clean up resources when the daemon check failed.
/// A dry run must still inventory every dependent step without probing Docker.
fn docker_ready(executor: &mut LaneExecutor<'_>, id: &str) -> bool {
    let info = executor.command(id, "docker", &["info".to_string()], &[], 0);
    executor.dry_run() || info.is_some()
}

/// A planned command has no output yet. A failed command already has its own failed step.
fn check_output(
    executor: &mut LaneExecutor<'_>,
    id: &str,
    description: &str,
    output: Option<ProcessOutput>,
    verify: impl FnOnce(ProcessOutput) -> Result<(), String>,
) {
    let result = match output {
        Some(output) => verify(output),
        None if executor.dry_run() => Ok(()),
        None => return,
    };
    executor.check(id, description, result);
}
