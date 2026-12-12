use std::path::Path;

use serde_json::{Value, json};

use super::{
    super::{
        checks::{assert_published_after, parse_command_envelope},
        executor::LaneExecutor,
        resources::prepare_smoke_workspace,
        util::{release_binary, strings},
    },
    check_output,
    journeys::{self, Suite},
    release::verify_binary_identity,
};

const EXPLICIT_CUTOFF: &str = "2000-01-01T00:00:00Z";

/// JSON pointers describe the observable outcome in the empty SQLite fixture.
struct JsonCase {
    id: &'static str,
    args: &'static [&'static str],
    exit: i32,
    expected: Value,
}

fn command_cases() -> [JsonCase; 8] {
    [
        JsonCase {
            id: "json-contract-publish-empty",
            args: &["--category", "ai", "publish", "--local-only"],
            exit: 0,
            expected: json!({"/command":"publish", "/summary/category":"ai", "/summary/items":0,
                "/summary/local_path":null, "/summary/stages/1/status":"SnapshotEmpty", "/summary/stages/1/verdict":"skipped"}),
        },
        JsonCase {
            id: "json-contract-reindex-abort-missing",
            args: &["reindex", "--abort", "999999"],
            exit: 1,
            expected: json!({"/command":"reindex", "/status":"fail", "/summary/abort/job_id":999999,
                "/summary/abort/aborted":false, "/errors/0/kind":"reindex_job_not_found"}),
        },
        JsonCase {
            id: "json-contract-rebuild-report-missing",
            args: &[
                "--category",
                "ai",
                "rebuild-report",
                "--publish-id",
                "999999",
            ],
            exit: 1,
            expected: json!({"/command":"rebuild-report", "/status":"error", "/summary":null, "/errors/0/kind":"publish_record_not_found"}),
        },
        JsonCase {
            id: "publish-audit-empty",
            args: &["publish-audit"],
            exit: 0,
            expected: json!({"/command":"publish-audit", "/summary/records":[]}),
        },
        JsonCase {
            id: "publish-audit-refused",
            args: &["publish-audit", "--absent", "999999"],
            exit: 1,
            expected: json!({"/command":"publish-audit", "/status":"fail", "/errors/0/kind":"publish_audit_refused",
                "/summary/action/action":"absent", "/summary/action/publish_record_id":999999, "/summary/action/result":"refused"}),
        },
        JsonCase {
            id: "publish-maintenance-clean",
            args: &["publish-maintenance"],
            exit: 0,
            expected: json!({"/command":"publish-maintenance", "/summary/pending_renames_left":[]}),
        },
        JsonCase {
            id: "backfill-extract-empty",
            args: &["backfill", "--target", "extract"],
            exit: 0,
            expected: json!({"/command":"backfill", "/summary/target":"extract", "/summary/feed_entries_reset":0, "/summary/feed_entries_examined":0}),
        },
        JsonCase {
            id: "replay-missing-artifact",
            args: &["replay", "--kind", "feed", "--id", "999999"],
            exit: 1,
            expected: json!({"/command":"replay", "/summary":null, "/errors/0/kind":"replay_artifact_not_found"}),
        },
    ]
}

pub(super) fn run(executor: &mut LaneExecutor<'_>) {
    executor.command(
        "release-build",
        "cargo",
        &strings(["build", "--release", "--locked", "--bin", "rss-ai-news"]),
        &[],
        0,
    );
    journeys::run(
        executor,
        Suite::Sqlite,
        strings([
            "test",
            "--workspace",
            "--locked",
            "--no-fail-fast",
            "--test",
            "user_journeys",
            "--test",
            "ai_pinned_tests",
            "--test",
            "ai_backfill_migration_tests",
            "--test",
            "storage_w4a",
            "--test",
            "doctor_deep_scan_tests",
            "--",
            "--format",
            "pretty",
            "--color",
            "never",
        ]),
    );
    let Some(workspace) = prepare_smoke_workspace(
        executor,
        "sqlite",
        "sqlite-workspace",
        "create isolated SQLite smoke workspace",
        false,
    ) else {
        return;
    };
    let smoke = workspace.path();
    let binary = release_binary(executor.target_dir());
    let base = smoke_base(smoke);
    for (id, action) in [
        ("sqlite-migrate-run", "run"),
        ("sqlite-migrate-check", "check"),
    ] {
        let mut args = base.clone();
        args.extend(strings(["migrate", action]));
        executor.product_command(id, &binary, &args, smoke, &[], 0);
    }
    verify_binary_identity(executor, &binary);
    for (step, probe) in [
        (
            "ai-backfill-blocked",
            "tools/acceptance/probes/ai_backfill_blocked.py",
        ),
        (
            "jev-observe-query",
            "tools/acceptance/probes/jev_observe.py",
        ),
        (
            "stale-snapshot-batch",
            "tools/acceptance/probes/stale_snapshots.py",
        ),
    ] {
        executor.command(
            step,
            "python3",
            &strings(["-B", probe, &binary.to_string_lossy()]),
            &[],
            0,
        );
    }

    for (id, contract_id, cutoff) in [
        (
            "recent-entries-default",
            "recent-entries-default-contract",
            None,
        ),
        (
            "recent-entries-explicit-cutoff",
            "recent-entries-explicit-contract",
            Some(EXPLICIT_CUTOFF),
        ),
    ] {
        let args = recent_entries_args(&base, cutoff);
        let output = executor.product_command(id, &binary, &args, smoke, &[], 0);
        check_output(
            executor,
            contract_id,
            "validate published-after cutoff in JSON output",
            output,
            |output| {
                let document = parse_command_envelope(&output.stdout, output.stdout_truncated, 0)?;
                assert_published_after(&document, cutoff)
            },
        );
    }

    for case in command_cases() {
        let mut args = base.clone();
        args.extend(strings(["--output-format", "json"]));
        args.extend(case.args.iter().map(|arg| arg.to_string()));
        let output = executor.product_command(case.id, &binary, &args, smoke, &[], case.exit);
        check_output(
            executor,
            &format!("{}-contract", case.id),
            "validate JSON output and operator feedback",
            output,
            |output| {
                let document =
                    parse_command_envelope(&output.stdout, output.stdout_truncated, case.exit)?;
                check_feedback(&document, &case)
            },
        );
    }
}

fn check_feedback(envelope: &Value, case: &JsonCase) -> Result<(), String> {
    for (field, expected) in case
        .expected
        .as_object()
        .expect("expected JSON pointer map")
    {
        let actual = envelope.pointer(field);
        if actual != Some(expected) {
            return Err(format!("{field}: expected {expected}, got {actual:?}"));
        }
    }
    if case.exit == 0 {
        if envelope["status"] != "success" || envelope["errors"] != json!([]) {
            return Err("successful command should report success with an empty error list".into());
        }
    } else if envelope
        .pointer("/errors/0/message")
        .and_then(Value::as_str)
        .is_none_or(|message| message.trim().is_empty())
    {
        return Err("failure did not explain the problem in errors[0].message".into());
    }
    Ok(())
}

fn smoke_base(smoke: &Path) -> Vec<String> {
    vec![
        "--config-dir".to_string(),
        smoke.join("configs").display().to_string(),
        "--db-path".to_string(),
        smoke.join("data/smoke.db").display().to_string(),
    ]
}

fn recent_entries_args(base: &[String], published_after: Option<&str>) -> Vec<String> {
    let mut args = base.to_vec();
    args.extend(strings([
        "--category",
        "ai",
        "--output-format",
        "json",
        "recent-entries",
        "--discovered-after",
        "1970-01-01T00:00:00Z",
    ]));
    if let Some(cutoff) = published_after {
        args.extend(strings(["--published-after", cutoff]));
    }
    args.extend(strings(["--limit", "5"]));
    args
}

#[cfg(test)]
mod tests {
    use super::{EXPLICIT_CUTOFF, check_feedback, command_cases, recent_entries_args};

    #[test]
    fn publication_cutoff_is_absent_by_default_and_explicit_when_requested() {
        let default = recent_entries_args(&[], None);
        assert!(!default.iter().any(|arg| arg == "--published-after"));
        let explicit = recent_entries_args(&[], Some(EXPLICIT_CUTOFF));
        let index = explicit
            .iter()
            .position(|arg| arg == "--published-after")
            .unwrap();
        assert_eq!(explicit[index + 1], EXPLICIT_CUTOFF);
    }

    #[test]
    fn audit_refusal_requires_the_correct_record_and_a_reason() {
        let case = command_cases()
            .into_iter()
            .find(|case| case.id == "publish-audit-refused")
            .unwrap();
        let mut receipt = serde_json::json!({
            "command": "publish-audit", "status": "fail",
            "errors": [{"kind": "publish_audit_refused", "message": "no unsettled write"}],
            "summary": {"action": {"action": "absent", "publish_record_id": 999999, "result": "refused"}}
        });
        assert!(check_feedback(&receipt, &case).is_ok());
        receipt["summary"]["action"]["publish_record_id"] = 1.into();
        assert!(check_feedback(&receipt, &case).is_err());
        receipt["summary"]["action"]["publish_record_id"] = 999999.into();
        receipt["errors"][0]["message"] = "".into();
        assert!(check_feedback(&receipt, &case).is_err());
    }
}
