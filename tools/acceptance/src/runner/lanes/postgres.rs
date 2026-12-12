use std::env;

use serde_json::Value;

use super::super::{
    checks::parse_command_envelope,
    executor::LaneExecutor,
    resources::prepare_smoke_workspace,
    util::{program_exists, release_binary, strings},
};
use super::journeys::{self, Suite};

pub(super) fn run(executor: &mut LaneExecutor<'_>) {
    let docker_present = program_exists("docker");
    executor.prerequisite("postgres-docker-cli", "docker CLI in PATH", docker_present);
    let database_url = env::var("DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty());
    executor.prerequisite(
        "postgres-url",
        "non-empty DATABASE_URL pointing to a disposable PostgreSQL database",
        database_url.is_some(),
    );
    if !executor.dry_run() && (!docker_present || database_url.is_none()) {
        return;
    }

    if !super::docker_ready(executor, "postgres-docker-info") {
        return;
    }
    // Only the ignored (PostgreSQL / Docker) storage tests: the normal ones
    // already run in the workspace lane, and none of them reads DATABASE_URL
    // or any other variable this lane sets, so re-running them here would
    // only repeat the same result. The PG fixtures start their own
    // testcontainers instance.
    journeys::run(
        executor,
        Suite::PostgresStorage,
        strings([
            "test",
            "-p",
            "rss-ai-news-storage",
            "--locked",
            "--",
            "--ignored",
            "--test-threads=1",
            "--format",
            "pretty",
            "--color",
            "never",
        ]),
    );
    journeys::run(
        executor,
        Suite::Postgres,
        strings([
            "test",
            "-p",
            "rss-ai-news",
            "--locked",
            "--test",
            "user_journeys",
            "--",
            "--ignored",
            "--format",
            "pretty",
            "--color",
            "never",
        ]),
    );
    executor.command(
        "postgres-release-build",
        "cargo",
        &strings(["build", "--release", "--locked", "--bin", "rss-ai-news"]),
        &[],
        0,
    );
    let Some(smoke) = prepare_smoke_workspace(
        executor,
        "postgres",
        "postgres-workspace",
        "create isolated PostgreSQL smoke config",
        true,
    ) else {
        return;
    };

    let binary = release_binary(executor.target_dir());
    let mut args = vec![
        "--config-dir".to_string(),
        smoke.path().join("configs").display().to_string(),
        "migrate".to_string(),
        "run".to_string(),
    ];
    let url = database_url.as_deref().unwrap_or("$DATABASE_URL");
    executor.product_command(
        "postgres-migrate-run",
        &binary,
        &args,
        smoke.path(),
        &[("DATABASE_URL", url)],
        0,
    );
    *args.last_mut().expect("migrate action") = "check".to_string();
    executor.product_command(
        "postgres-migrate-check",
        &binary,
        &args,
        smoke.path(),
        &[("DATABASE_URL", url)],
        0,
    );

    let args = vec![
        "--config-dir".into(),
        smoke.path().join("configs").display().to_string(),
        "--output-format".into(),
        "json".into(),
        "doctor".into(),
        "--deep".into(),
    ];
    let output = executor.product_command(
        "postgres-doctor-deep",
        &binary,
        &args,
        smoke.path(),
        &[("DATABASE_URL", url)],
        0,
    );
    super::check_output(
        executor,
        "postgres-doctor-deep-contract",
        "validate deep doctor JSON output and operator feedback",
        output,
        |output| {
            let receipt = parse_command_envelope(&output.stdout, output.stdout_truncated, 0)?;
            verify_deep_scan(&receipt)
        },
    );
}

fn verify_deep_scan(receipt: &Value) -> Result<(), String> {
    if receipt["command"] != "doctor"
        || receipt["status"] != "warn"
        || receipt["errors"]
            .as_array()
            .is_none_or(|errors| !errors.is_empty())
    {
        return Err("expected doctor warning with no errors in the credential-free fixture".into());
    }
    let shallow = receipt
        .pointer("/summary/shallow_checks")
        .and_then(Value::as_array)
        .ok_or("missing shallow checks")?;
    for (check, outcome) in [
        ("Database connection", "ok"),
        ("Migration version", "ok"),
        ("OpenAI API key", "info"),
        ("RSSHub base URL", "info"),
        ("GitHub token", "warn"),
    ] {
        if !shallow
            .iter()
            .any(|row| row["name"] == check && row["outcome"] == outcome)
        {
            return Err(format!("expected {check} to report {outcome}"));
        }
    }
    if !shallow
        .iter()
        .any(|row| row["name"] == "Database connection" && row["message"] == "PostgreSQL reachable")
    {
        return Err("doctor did not confirm a PostgreSQL connection".into());
    }
    let deep = receipt
        .pointer("/summary/deep_scan")
        .and_then(Value::as_array)
        .ok_or("missing deep scan")?;
    let expected = [
        "I1",
        "I2",
        "I3",
        "I4",
        "I4'.a",
        "I4'.b",
        "I5",
        "I6",
        "I8",
        "I9.feed",
        "I9.ai",
        "I9.publish",
        "I10",
    ];
    if deep.len() != expected.len() {
        return Err(format!(
            "expected {} deep checks, got {}",
            expected.len(),
            deep.len()
        ));
    }
    for id in expected {
        if !deep.iter().any(|row| {
            row["id"] == id
                && row["violations"].as_u64() == Some(0)
                && row["examples"].as_array().is_some_and(Vec::is_empty)
        }) {
            return Err(format!(
                "expected {id} with zero violations and no examples"
            ));
        }
    }
    Ok(())
}
