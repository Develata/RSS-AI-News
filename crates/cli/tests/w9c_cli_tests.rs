use clap::Parser;
use rss_ai_news_cli::{
    args::{Cli, Command},
    commands::{
        ai_run::AiRunCommandSummary,
        backfill::{BackfillCommandSummary, parse_date_start, parse_date_to, sha256_hex},
        migrate::MigrateCommandSummary,
        publish::{PublishCommandSummary, PublishStageOutcome, StageVerdict},
        publish_all::{PublishAllCategorySummary, PublishAllCommandSummary},
        rebuild_report::RebuildReportCommandSummary,
        recent_entries::{
            RecentEntriesCommandSummary, RecentEntrySummary, RecentSourceHealthSummary,
        },
        reindex::{ReindexAbortReport, ReindexCommandSummary, ReindexMode, ReindexTargetOutcome},
        replay::ReplayCommandSummary,
        run::RunCommandSummary,
    },
    error::CliError,
    exit_code::ExitCode,
    output::{CommandSummary, failure_envelope, success_envelope},
};
use serde_json::json;

#[test]
fn ai_run_summary_pretty_renders() {
    assert_pretty_contains(&ai_summary(), "AI run completed");
}

#[test]
fn ai_run_summary_serializes_json_fields() {
    assert_eq!(json_value(&ai_summary(), "process_succeeded"), 2);
}

#[test]
fn publish_summary_pretty_renders() {
    assert_pretty_contains(&publish_summary(), "Publish completed");
}

#[test]
fn publish_summary_with_failed_stage_exits_nonzero() {
    let mut summary = publish_summary();
    summary.stages.push(PublishStageOutcome {
        stage: "store_local".to_string(),
        status: "Failed { error_kind: \"local_io\" }".to_string(),
        verdict: StageVerdict::Failed,
    });

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError);
    let envelope = success_envelope("publish", &summary);
    assert_eq!(envelope["status"], "fail");
    assert_eq!(envelope["errors"][0]["kind"], "publish_store_local");
    assert_pretty_contains(&summary, "Publish failed");
}

#[test]
fn publish_summary_with_skipped_stage_still_succeeds() {
    let mut summary = publish_summary();
    summary.stages.push(PublishStageOutcome {
        stage: "freeze".to_string(),
        status: "SnapshotEmpty".to_string(),
        verdict: StageVerdict::Skipped,
    });

    assert_eq!(summary.exit_code(), ExitCode::Success);
    assert_eq!(success_envelope("publish", &summary)["status"], "success");
}

#[test]
fn ai_run_summary_with_claim_error_exits_nonzero() {
    let mut summary = ai_summary();
    summary.process_claim_error = Some("storage_unavailable".to_string());

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError);
    assert_eq!(success_envelope("ai-run", &summary)["status"], "fail");
    assert_pretty_contains(&summary, "AI run failed");
}

#[test]
fn ai_run_summary_with_release_failures_exits_nonzero() {
    let mut summary = ai_summary();
    summary.process_release_failed = 2;

    assert_eq!(summary.exit_code(), ExitCode::RuntimeError);
    assert_eq!(success_envelope("ai-run", &summary)["status"], "fail");
    assert_pretty_contains(&summary, "2 AI result releases failed");
}

#[test]
fn ai_run_summary_with_lost_leases_still_succeeds() {
    let mut summary = ai_summary();
    summary.process_lease_lost = 1;

    assert_eq!(summary.exit_code(), ExitCode::Success);
    assert_pretty_contains(&summary, "Lease lost:            1");
}

#[test]
fn publish_summary_serializes_stages() {
    let value = serde_json::to_value(publish_summary()).unwrap();
    assert_eq!(value["stages"][0]["stage"], "init");
}

#[test]
fn rebuild_report_summary_pretty_renders() {
    assert_pretty_contains(&rebuild_summary(), "Rebuild report completed");
}

#[test]
fn rebuild_report_to_stdout_prints_only_markdown_or_one_envelope() {
    let mut summary = rebuild_summary();
    summary.markdown = Some("# Report".to_string());

    let mut buf = Vec::new();
    summary.render_pretty(&mut buf).unwrap();
    // Exactly the Markdown bytes, same as `--output` writes.
    assert_eq!(String::from_utf8(buf).unwrap(), "# Report");
    let envelope = success_envelope("rebuild-report", &summary);
    assert_eq!(envelope["summary"]["markdown"], "# Report");
}

#[test]
fn reindex_abort_of_missing_job_exits_nonzero() {
    let summary = |previous_state: Option<&str>| ReindexCommandSummary {
        mode: ReindexMode::Abort,
        per_target: Vec::new(),
        abort: Some(ReindexAbortReport {
            job_id: 42,
            aborted: false,
            target: None,
            previous_state: previous_state.map(str::to_string),
        }),
    };

    let missing = summary(None);
    assert_eq!(missing.exit_code(), ExitCode::RuntimeError);
    assert_eq!(missing.errors()[0].kind, "reindex_job_not_found");
    // Already-terminal job: idempotent no-op, still success.
    assert_eq!(summary(Some("completed")).exit_code(), ExitCode::Success);
}

#[test]
fn rebuild_report_summary_serializes_bytes() {
    assert_eq!(json_value(&rebuild_summary(), "markdown_bytes"), 42);
}

#[test]
fn migrate_summary_pretty_renders() {
    assert_pretty_contains(&migrate_summary(), "Migrate check completed");
}

#[test]
fn migrate_summary_serializes_current_version() {
    assert_eq!(json_value(&migrate_summary(), "current_version"), 2);
}

#[test]
fn recent_entries_summary_pretty_renders() {
    assert_pretty_contains(&recent_entries_summary(), "Recent entries for daily-math");
}

#[test]
fn recent_entries_json_envelope_matches_contract() {
    let envelope = success_envelope("recent-entries", &recent_entries_summary());

    assert_eq!(envelope["command"], "recent-entries");
    assert_eq!(envelope["status"], "success");
    assert_eq!(envelope["errors"], json!([]));
    assert_eq!(envelope["summary"]["schema_version"], 2);
    assert_eq!(envelope["summary"]["category"], "daily-math");
    assert_eq!(envelope["summary"]["published_after"], json!(null));
    assert_eq!(
        envelope["summary"]["discovered_after"],
        "2026-07-14T23:30:00Z"
    );
    assert_eq!(envelope["summary"]["entries"][0]["state"], "pending_fetch");
}

#[test]
fn recent_entries_output_redacts_large_or_sensitive_fields() {
    let value = serde_json::to_value(recent_entries_summary()).expect("serialize summary");
    let source = value["source_health"][0]
        .as_object()
        .expect("source object");
    let entry = value["entries"][0].as_object().expect("entry object");

    assert!(!source.contains_key("last_error"));
    assert!(!entry.contains_key("summary_raw"));
    assert!(!entry.contains_key("last_error"));
}

#[tokio::test]
async fn recent_entries_requires_category() {
    let cli = Cli::try_parse_from([
        "rss-ai-news",
        "recent-entries",
        "--discovered-after",
        "2026-07-14T23:30:00Z",
    ])
    .expect("parse");
    let Command::RecentEntries(args) = &cli.command else {
        panic!("expected recent-entries")
    };

    let error = rss_ai_news_cli::commands::recent_entries::run(&cli, args)
        .await
        .expect_err("missing category should fail before config I/O");

    assert_eq!(error.command_name(), "recent-entries");
    assert_eq!(error.error_kind(), "recent_entries_category_required");
    assert_eq!(error.exit_code().as_i32(), 2);
    let envelope = failure_envelope(error.command_name(), &error);
    assert_eq!(envelope["command"], "recent-entries");
    assert_eq!(envelope["status"], "error");
}

#[test]
fn recent_entries_command_context_preserves_underlying_error_classification() {
    let error = CliError::Runtime(rss_ai_news_runtime::RuntimeError::Config(
        "fixture failure".to_string(),
    ))
    .in_command("recent-entries");

    assert_eq!(error.command_name(), "recent-entries");
    assert_eq!(error.error_kind(), "runtime");
}

#[test]
fn replay_summary_pretty_renders() {
    assert_pretty_contains(&replay_summary(), "Replay completed");
}

#[test]
fn replay_summary_serializes_parsed_payload() {
    let value = serde_json::to_value(replay_summary()).unwrap();
    assert_eq!(value["parsed"]["entry_count"], 1);
}

#[test]
fn backfill_summary_pretty_renders() {
    assert_pretty_contains(&backfill_summary(), "Backfill completed");
}

#[test]
fn backfill_summary_serializes_inserted_count() {
    assert_eq!(json_value(&backfill_summary(), "ai_tasks_inserted"), 3);
}

#[test]
fn reindex_summary_pretty_renders() {
    assert_pretty_contains(&reindex_summary(), "Reindex completed");
}

#[test]
fn reindex_summary_serializes_archived_count() {
    // F5-6: ReindexCommandSummary 改为 `per_target: Vec<...>` 以支持
    // `--target=all`（§4.8 line 297）。`archived` 字段下钻到第 0 项。
    let value = serde_json::to_value(reindex_summary()).expect("serialize");
    assert_eq!(value["per_target"][0]["archived"].as_i64(), Some(1));
}

#[test]
fn run_summary_pretty_renders() {
    assert_pretty_contains(&run_summary(), "Run completed");
}

#[test]
fn run_summary_serializes_nested_publish() {
    let value = serde_json::to_value(run_summary()).unwrap();
    assert_eq!(value["publish"]["categories"][0]["publish_record_id"], 7);
}

#[test]
fn parse_date_start_accepts_yyyy_mm_dd() {
    assert!(parse_date_start(Some("2026-05-01")).unwrap().is_some());
}

#[test]
fn parse_date_to_is_the_next_midnight_so_the_named_day_is_included() {
    // The window is `created_at >= date_from AND created_at < date_to`; the
    // upper bound must therefore be the day after `--date-to` (D-008).
    let next = |day| parse_date_start(Some(day)).unwrap();
    assert_eq!(
        parse_date_to(Some("2026-05-01")).unwrap(),
        next("2026-05-02")
    );
    assert_eq!(
        parse_date_to(Some("2026-02-28")).unwrap(),
        next("2026-03-01")
    );
    assert_eq!(
        parse_date_to(Some("2026-12-31")).unwrap(),
        next("2027-01-01")
    );
    assert!(parse_date_to(None).unwrap().is_none());
    assert!(parse_date_to(Some("2026-13-01")).is_err());
    assert!(parse_date_to(Some("9999-12-31")).is_err());
}

#[test]
fn parse_date_start_accepts_none() {
    assert!(parse_date_start(None).unwrap().is_none());
}

#[test]
fn parse_date_start_rejects_non_canonical_formats() {
    for value in [
        "2026-5-1",
        "2026-05-1",
        "2026-+5-01",
        "+026-05-01",
        " 2026-05-01",
        "2026-05-01 ",
        "2026/05/01",
        "2026-05-01T00:00",
    ] {
        assert!(parse_date_start(Some(value)).is_err(), "{value}");
        assert!(parse_date_to(Some(value)).is_err(), "{value}");
    }
}

#[test]
fn parse_date_start_rejects_bad_month() {
    assert!(parse_date_start(Some("2026-99-01")).is_err());
}

#[test]
fn sha256_hex_is_stable() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn replay_not_found_error_kind_is_specific() {
    let error = CliError::ReplayArtifactNotFound {
        kind: "feed_payload".to_string(),
        key: "missing".to_string(),
    };
    assert_eq!(error.error_kind(), "replay_artifact_not_found");
}

#[test]
fn publish_record_not_found_error_kind_is_specific() {
    let error = CliError::PublishRecordNotFound {
        idempotency_key: "k".to_string(),
    };
    assert_eq!(error.error_kind(), "publish_record_not_found");
}

#[test]
fn publish_conflict_error_kind_is_specific() {
    let error = CliError::PublishConflict {
        state: "failed".to_string(),
    };
    assert_eq!(error.error_kind(), "publish_conflict");
}

#[test]
fn dry_run_on_a_writing_command_is_a_user_error() {
    let error = CliError::DryRunUnsupported { command: "publish" };
    assert_eq!(error.error_kind(), "dry_run_unsupported");
    assert_eq!(error.exit_code(), ExitCode::UserError);
    assert_eq!(error.command_name(), "publish");
    assert!(error.display_user().contains("reindex"));
}

#[tokio::test]
async fn dispatch_rejects_global_dry_run_before_running_publish() {
    let cli = Cli::try_parse_from([
        "rss-ai-news",
        "--config-dir",
        "/nonexistent-config-dir",
        "-n",
        "publish",
        "--local-only",
    ])
    .expect("parses");
    let mut writer =
        rss_ai_news_cli::output::OutputWriter::new(rss_ai_news_cli::output::OutputFormat::Json);
    // The guard fires before config loading, so a missing config dir is never
    // reached and nothing is written.
    let error = rss_ai_news_cli::commands::dispatch(cli, &mut writer)
        .await
        .expect_err("dry-run publish is rejected");
    assert!(matches!(
        error,
        CliError::DryRunUnsupported { command: "publish" }
    ));
}

#[test]
fn dry_run_is_accepted_only_by_reindex_and_read_only_commands() {
    let accepts = |args: &[&str]| {
        let mut full = vec!["rss-ai-news"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).unwrap().command.accepts_dry_run()
    };
    assert!(accepts(&["reindex", "--target", "all"]));
    assert!(accepts(&["validate-config"]));
    assert!(accepts(&["replay", "--kind", "ai", "--id", "1"]));
    // Not side-effect free: real API probes / a file-creating writable pool.
    assert!(!accepts(&["doctor"]));
    assert!(!accepts(&["migrate", "check"]));
    assert!(accepts(&["rebuild-report", "--publish-id", "1"]));
    assert!(!accepts(&[
        "rebuild-report",
        "--publish-id",
        "1",
        "--output",
        "r.md"
    ]));
    assert!(!accepts(&["migrate", "run"]));
    assert!(!accepts(&["publish"]));
    assert!(!accepts(&["publish-all"]));
    assert!(!accepts(&["run"]));
    assert!(!accepts(&["ingest"]));
    assert!(!accepts(&["ai-run"]));
    assert!(!accepts(&["backfill", "--target", "ai"]));
}

#[test]
fn ingest_source_flag_no_longer_exists() {
    assert!(Cli::try_parse_from(["rss-ai-news", "ingest", "--source", "x"]).is_err());
}

fn ai_summary() -> AiRunCommandSummary {
    AiRunCommandSummary {
        categories: vec!["ai".to_string()],
        category_failures: Vec::new(),
        task_gen_scanned: 4,
        task_gen_inserted: 3,
        task_gen_screened_out: 0,
        screening_deferred: 0,
        task_gen_conflict_skipped: 1,
        process_claimed: 3,
        process_succeeded: 2,
        process_filtered: 1,
        process_retryable_failed: 0,
        process_permanent_failed: 0,
        process_tasks_panicked: 0,
        process_lease_lost: 0,
        process_release_failed: 0,
        process_storage_failed: 0,
        process_input_blocked: 0,
        blocked_messages: Vec::new(),
        task_gen_insert_failed: 0,
        task_gen_error: None,
        process_claim_error: None,
        duration_seconds: 1.25,
    }
}

fn publish_summary() -> PublishCommandSummary {
    PublishCommandSummary {
        category: "ai".to_string(),
        date: "2026-05-01".to_string(),
        render_version: 5,
        publish_record_id: 7,
        mode: "local".to_string(),
        items: 2,
        local_path: Some("output/ai.md".to_string()),
        commit_sha: None,
        remote_target: None,
        stages: vec![PublishStageOutcome {
            stage: "init".to_string(),
            status: "created".to_string(),
            verdict: StageVerdict::Ok,
        }],
        forced: false,
        from_record: None,
    }
}

fn publish_all_summary() -> PublishAllCommandSummary {
    PublishAllCommandSummary {
        date: "2026-05-01".to_string(),
        render_version: 5,
        mode: "local".to_string(),
        categories: vec![PublishAllCategorySummary {
            category: "ai".to_string(),
            publish_record_id: 7,
            items: 2,
            local_path: Some("output/ai.md".to_string()),
            commit_sha: None,
            remote_target: None,
            stages: vec![PublishStageOutcome {
                stage: "init".to_string(),
                status: "created".to_string(),
                verdict: StageVerdict::Ok,
            }],
        }],
        commit_sha: None,
        forced: false,
    }
}

fn rebuild_summary() -> RebuildReportCommandSummary {
    RebuildReportCommandSummary {
        publish_record_id: 7,
        category: "ai".to_string(),
        date: "2026-05-01".to_string(),
        output_path: None,
        markdown_bytes: 42,
        items: 2,
        markdown: None,
    }
}

fn migrate_summary() -> MigrateCommandSummary {
    MigrateCommandSummary {
        action: "check".to_string(),
        applied_versions: vec![1, 2],
        current_version: Some(2),
    }
}

fn recent_entries_summary() -> RecentEntriesCommandSummary {
    RecentEntriesCommandSummary {
        schema_version: 2,
        generated_at: "2026-07-17T23:30:00Z".to_string(),
        category: "daily-math".to_string(),
        discovered_after: "2026-07-14T23:30:00Z".to_string(),
        published_after: None,
        limit: 50,
        truncated: false,
        source_health_truncated: false,
        source_health: vec![RecentSourceHealthSummary {
            source_key: "person.terence-tao.whats-new".to_string(),
            priority: 10,
            last_fetched_at: None,
            last_success_at: None,
            consecutive_failures: 0,
            last_error_kind: None,
        }],
        entries: vec![RecentEntrySummary {
            id: 1,
            source_key: "person.terence-tao.whats-new".to_string(),
            source_priority: 10,
            title: "Example".to_string(),
            url: "https://example.com/post".to_string(),
            published_at: None,
            discovered_at: "2026-07-17T22:00:00Z".to_string(),
            state: "pending_fetch".to_string(),
        }],
    }
}

fn replay_summary() -> ReplayCommandSummary {
    ReplayCommandSummary {
        kind: "feed_payload".to_string(),
        artifact_id: 1,
        artifact_key: "k".to_string(),
        byte_size: 10,
        parsed: json!({ "entry_count": 1 }),
        diff: None,
    }
}

fn backfill_summary() -> BackfillCommandSummary {
    BackfillCommandSummary {
        target: "ai".to_string(),
        date_from: None,
        date_to: None,
        feed_entries_examined: 0,
        feed_entries_reset: 0,
        feed_entries_discovered_reset: 0,
        feed_entries_discovered_skipped: 0,
        include_legacy_discovered: false,
        publish_skipped_repair: None,
        new_prompt_version_id: Some(9),
        new_prompt_version_tag: Some("backfill-1700000000".to_string()),
        model_id: Some("gpt-4o-mini".to_string()),
        articles_scanned: 3,
        ai_tasks_inserted: 3,
        screened_out: 0,
        screening_deferred: 0,
        ai_tasks_conflict: 0,
    }
}

fn reindex_summary() -> ReindexCommandSummary {
    ReindexCommandSummary {
        mode: ReindexMode::Run,
        abort: None,
        per_target: vec![ReindexTargetOutcome {
            target: "categories".to_string(),
            new_rule_version_id: 11,
            reindex_job_id: 7,
            scanned: 2,
            updated: 2,
            unchanged: 0,
            conflict_skipped: 0,
            archived: 1,
            errors: 0,
        }],
    }
}

fn run_summary() -> RunCommandSummary {
    RunCommandSummary {
        ingest: Some(rss_ai_news_cli::commands::ingest::IngestCommandSummary {
            sources_attempted: 1,
            sources_succeeded: 1,
            sources_not_modified: 0,
            sources_failed: 0,
            entries_discovered: 1,
            entries_out_of_window: 0,
            entries_inserted: 1,
            articles_persisted: 1,
            articles_fallback: 0,
            fetch_failed: 0,
            tasks_panicked: 0,
            extract_claim_error: None,
            sources_storage_failed: 0,
            extract_storage_failed: 0,
            extract_lease_lost: 0,
            extract_lease_too_short: false,
            extract_work: rss_ai_news_cli::commands::ingest::ExtractWork::Ran {
                batch_size: 1,
                max_batches: 1,
                claimed: 1,
                batches_executed: 1,
                max_batches_reached: true,
                retries_deferred: 0,
                dedup_skipped: 0,
                permanent_failed: 0,
            },
            duration_seconds: 1.0,
        }),
        ai_run: Some(ai_summary()),
        publish: Some(publish_all_summary()),
        stage_failures: Vec::new(),
        ai_run_skip_reason: None,
        overall_duration_seconds: 2.0,
    }
}

fn assert_pretty_contains(summary: &impl CommandSummary, needle: &str) {
    let mut buf = Vec::new();
    summary.render_pretty(&mut buf).unwrap();
    let text = String::from_utf8(buf).unwrap();
    assert!(text.contains(needle));
}

fn json_value(summary: &impl serde::Serialize, key: &str) -> i64 {
    serde_json::to_value(summary).unwrap()[key]
        .as_i64()
        .unwrap()
}
