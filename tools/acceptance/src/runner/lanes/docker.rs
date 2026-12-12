use std::{
    io,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use super::super::{
    executor::LaneExecutor,
    process::{Finished, run_bounded},
    resources::{DockerCleanup, SmokeWorkspace, prepare_smoke_workspace},
    util::{program_exists, strings},
};

pub(super) fn run(executor: &mut LaneExecutor<'_>) {
    let docker_present = program_exists("docker");
    executor.prerequisite("docker-cli", "docker CLI in PATH", docker_present);
    if !executor.dry_run() && !docker_present {
        return;
    }
    if !super::docker_ready(executor, "docker-info") {
        return;
    }

    let suffix = std::process::id();
    let runtime_tag = format!("rss-ai-news-acceptance:{suffix}-runtime");
    let debug_tag = format!("rss-ai-news-acceptance:{suffix}-debug");
    let scheduler_tag = format!("rss-ai-news-acceptance:{suffix}-scheduler");
    let container = format!("rss-ai-news-acceptance-{suffix}");
    let cleanup = DockerCleanup::new(
        executor.repo_root(),
        container.clone(),
        vec![
            runtime_tag.clone(),
            debug_tag.clone(),
            scheduler_tag.clone(),
        ],
        executor.dry_run(),
    );

    for (target, tag) in [
        ("runtime", runtime_tag.as_str()),
        ("debug", debug_tag.as_str()),
        ("scheduler", scheduler_tag.as_str()),
    ] {
        executor.command(
            &format!("docker-build-{target}"),
            "docker",
            &strings([
                "build",
                "--target",
                target,
                "-t",
                tag,
                "-f",
                "docker/Dockerfile",
                ".",
            ]),
            &[],
            0,
        );
    }
    executor.command(
        "docker-runtime-help",
        "docker",
        &strings(["run", "--rm", &runtime_tag, "--help"]),
        &[],
        0,
    );
    executor.command(
        "docker-debug-help",
        "docker",
        &strings(["run", "--rm", &debug_tag, "--help"]),
        &[],
        0,
    );
    let started = executor.command(
        "docker-scheduler-start",
        "docker",
        &strings([
            "run",
            "-d",
            "--name",
            &container,
            "-e",
            SCHEDULER_SMOKE_SCHEDULE,
            "-e",
            SCHEDULER_SMOKE_COMMAND,
            &scheduler_tag,
        ]),
        &[],
        0,
    );
    // Never poll or accept logs from a name we did not successfully start.
    if started.is_some() || executor.dry_run() {
        verify_scheduler(executor, &container);
    } else if executor.can_continue() {
        for id in [
            "docker-scheduler-running",
            "docker-scheduler-running-contract",
            "docker-scheduler-job-contract",
        ] {
            executor.skip(id, "scheduler smoke", "docker-scheduler-start failed");
        }
    }
    scheduler_compose(executor, &scheduler_tag);
    executor.command(
        "docker-rollback-runbook",
        "python3",
        &strings(["-B", "docker/runbook-compose-test.py", &scheduler_tag]),
        &[],
        0,
    );
    let Some(smoke) = prepare_smoke_workspace(
        executor,
        "docker",
        "docker-workspace",
        "create isolated Docker smoke config",
        false,
    ) else {
        cleanup.finish(executor);
        return;
    };
    let mount = format!("{}:/app/configs:ro", smoke.path().join("configs").display());
    executor.command(
        "docker-validate-config-exit",
        "docker",
        &strings([
            "run",
            "--rm",
            "-v",
            &mount,
            &runtime_tag,
            "--config-dir",
            "/app/configs",
            "validate-config",
        ]),
        &[],
        78,
    );

    cleanup.finish(executor);
}

fn verify_scheduler(executor: &mut LaneExecutor<'_>, container: &str) {
    let job_seen = (!executor.dry_run() && executor.can_continue())
        .then(|| wait_for_scheduler_job(container, executor.step_timeout()));
    let inspect = executor.command(
        "docker-scheduler-running",
        "docker",
        &strings(["inspect", "--format", "{{.State.Running}}", container]),
        &[],
        0,
    );
    super::check_output(
        executor,
        "docker-scheduler-running-contract",
        "scheduler container remains running after boot",
        inspect,
        |output| {
            (output.stdout.trim() == "true")
                .then_some(())
                .ok_or_else(|| format!("docker inspect returned {:?}", output.stdout.trim()))
        },
    );
    // The verdict is whether the marker was seen before the 75 s deadline
    // (R3G-S15); a later log read only adds bounded diagnostics to a failure.
    let step_timeout = executor.step_timeout();
    executor.check(
        "docker-scheduler-job-contract",
        "scheduler ran one job with its spaced argument intact",
        scheduler_job_verdict(job_seen.unwrap_or(true), || {
            scheduler_log_tail(container, step_timeout)
        }),
    );
}

fn scheduler_compose(executor: &mut LaneExecutor<'_>, image: &str) {
    if !executor.can_continue() {
        return;
    }
    let workspace = match SmokeWorkspace::create("compose", executor.dry_run()) {
        Ok(workspace) => workspace,
        Err(error) => {
            executor.check(
                "docker-compose-workspace",
                "create isolated Compose directory",
                Err(error.to_string()),
            );
            return;
        }
    };
    let path = workspace.path().to_string_lossy();
    let args = |mode| strings(["docker/scheduler-compose-test.sh", image, mode, &path]);
    executor.command("docker-scheduler-compose", "sh", &args("--run"), &[], 0);
    // The first shell may have been killed. Start a new one with the same
    // project and files, even if fail-fast is already active.
    let down = executor.cleanup_command("docker-scheduler-compose-down", "sh", &args("--down"), 0);
    if down.is_none() && !executor.dry_run() {
        // The cleanup step records the full retry command and workspace.
        workspace.retain();
    }
}

/// Seven fields (seconds first): fire every 2 s, so one job runs promptly.
const SCHEDULER_SMOKE_SCHEDULE: &str = "RSS_CRON_SCHEDULE=*/2 * * * * * *";
/// Side-effect free (clap rejects the extra positional before any config or
/// database access); the space proves the generated crontab line keeps a
/// quoted argument as one argv element.
const SCHEDULER_SMOKE_COMMAND: &str = "RSS_CRON_COMMAND=validate-config 'spaced arg'";
const SCHEDULER_SMOKE_MARKER: &str = "unexpected argument 'spaced arg'";
const SCHEDULER_SMOKE_TIMEOUT: Duration = Duration::from_secs(75);

/// Log lines read per poll; the smoke job's error is among the first lines.
const SCHEDULER_SMOKE_LOG_TAIL: &str = "200";
/// Log lines and time spent on the diagnostic read after a failed wait.
const SCHEDULER_DIAGNOSTIC_LOG_TAIL: &str = "50";
const SCHEDULER_DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(10);

/// The job contract from the wait's result alone: `seen` is whether the
/// marker appeared before the deadline. `diagnostic_logs` is read only on
/// failure and only for the error text, so logs read after the deadline can
/// never turn a missed deadline into a pass (R3G-S15).
fn scheduler_job_verdict(
    seen: bool,
    diagnostic_logs: impl FnOnce() -> String,
) -> Result<(), String> {
    if seen {
        return Ok(());
    }
    Err(format!(
        "scheduler logs lack {SCHEDULER_SMOKE_MARKER:?} within {}s; last log lines: {}",
        SCHEDULER_SMOKE_TIMEOUT.as_secs(),
        diagnostic_logs()
    ))
}

/// The container's last log lines for a failure message, bounded in lines
/// and time; a failed read is described, not propagated.
fn scheduler_log_tail(container: &str, step_timeout: Duration) -> String {
    let mut command = Command::new("docker");
    command.args(["logs", "--tail", SCHEDULER_DIAGNOSTIC_LOG_TAIL, container]);
    match run_bounded(command, SCHEDULER_DIAGNOSTIC_TIMEOUT.min(step_timeout)) {
        // supercronic logs to stderr.
        Ok(finished) => format!("{}{}", finished.stdout.text, finished.stderr.text),
        Err(error) => format!("(docker logs failed: {error})"),
    }
}

/// Polls the container's logs until the smoke job has run or the timeout
/// passes; returns whether the marker was seen in time.
fn wait_for_scheduler_job(container: &str, step_timeout: Duration) -> bool {
    wait_for_marker(
        || {
            let mut command = Command::new("docker");
            command.args(["logs", "--tail", SCHEDULER_SMOKE_LOG_TAIL, container]);
            command
        },
        SCHEDULER_SMOKE_MARKER,
        SCHEDULER_SMOKE_TIMEOUT,
        step_timeout,
    )
}

/// Runs `poll` until its output contains `marker` or `total` has passed.
/// Every poll goes through [`run_bounded`] (capped output, killed process
/// tree) with the smaller of the remaining time and `step_timeout`, so one
/// hanging poll cannot outlive the deadline (R3-15). Returns whether the
/// marker was seen by a poll that completed before the deadline
/// ([`poll_saw_marker`], R4-8).
fn wait_for_marker(
    poll: impl Fn() -> Command,
    marker: &str,
    total: Duration,
    step_timeout: Duration,
) -> bool {
    let deadline = Instant::now() + total;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let polled = run_bounded(poll(), remaining.min(step_timeout));
        if poll_saw_marker(&polled, marker, Instant::now(), deadline) {
            return true;
        }
        thread::sleep(
            Duration::from_secs(1).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// Whether one poll saw the marker in time: it must have run to completion
/// (not killed at its timeout) and returned by `deadline`. `run_bounded`
/// checks for exit before its timeout every 50 ms, so a child that prints the
/// marker and exits just past the deadline still returns `timed_out: false`;
/// the return instant rules that out (R4-8). Conservative: a marker printed
/// before the deadline by a poll that returns after it does not count.
fn poll_saw_marker(
    polled: &io::Result<Finished>,
    marker: &str,
    returned_at: Instant,
    deadline: Instant,
) -> bool {
    returned_at <= deadline
        && polled.as_ref().is_ok_and(|finished| {
            finished.exit_code == Some(0)
                && !finished.timed_out
                && !finished.pipes_held
                && (finished.stdout.text.contains(marker) || finished.stderr.text.contains(marker))
        })
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        process::Command,
        time::{Duration, Instant},
    };

    use super::{
        super::super::process::{Captured, Finished},
        SCHEDULER_SMOKE_MARKER, poll_saw_marker, scheduler_job_verdict, wait_for_marker,
    };

    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn timed_out_compose_is_removed_even_with_fail_fast() {
        use crate::{
            Status,
            runner::{
                executor::{ExecOptions, LaneExecutor},
                resources::SmokeWorkspace,
            },
        };
        use std::{
            fs,
            os::unix::fs::{PermissionsExt, symlink},
            path::Path,
        };

        let repo = SmokeWorkspace::create("compose-test", false).unwrap();
        let root = repo.path();
        fs::create_dir(root.join("docker")).unwrap();
        fs::create_dir(root.join("bin")).unwrap();
        let product = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        symlink(product, root.join("product")).unwrap();
        fs::write(
            root.join("docker/scheduler-compose-test.sh"),
            "PATH=\"$PWD/bin:$PATH\"; export PATH\nexec sh product/docker/scheduler-compose-test.sh \"$@\"\n",
        ).unwrap();
        // The Compose daemon's state outlives the "up" process. Only "down"
        // with that same workspace and project can remove the marker.
        let docker = root.join("bin/docker");
        fs::write(
            &docker,
            r#"#!/bin/sh
set -eu
test "$1" = compose
test "$2" = --env-file
work=$(dirname "$3")
case " $* " in
  *" up -d "*)
    printf '%s\n' "$work" "$RSS_ACCEPTANCE_CONTAINER" > expected
    touch live
    if test -f fail-up; then exit 1; fi
    exec sleep 30;;
  *" down --timeout "*)
    printf '%s\n' "$work" "$RSS_ACCEPTANCE_CONTAINER" > observed
    cmp expected observed
    if ! test -f fail-up; then sleep 6; fi
    rm live;;
  *) exit 3;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(docker, fs::Permissions::from_mode(0o755)).unwrap();
        let mut executor = LaneExecutor::new(
            root,
            root,
            "test",
            ExecOptions {
                fail_fast: true,
                // Leave time for the real shell's setup on a busy host. The
                // fake down still exceeds this limit, exercising the cleanup grace.
                step_timeout: Duration::from_secs(5),
                ..ExecOptions::default()
            },
        );
        super::scheduler_compose(&mut executor, "fixture-image");
        let steps = executor.into_steps();
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0].status, Status::Failed);
        assert!(steps[0].error.as_ref().unwrap().contains("timed out"));
        assert_eq!(steps[1].status, Status::Passed, "{steps:?}");
        assert!(!root.join("live").exists());
        let receipt = fs::read_to_string(root.join("observed")).unwrap_or_else(|error| {
            panic!("expected Compose up before timeout and down afterwards: {error}, {steps:?}")
        });
        assert!(!Path::new(receipt.lines().next().unwrap()).exists());

        // CI invokes the script directly; on failure its own trap cleans up.
        fs::write(root.join("fail-up"), "").unwrap();
        let result = Command::new("sh")
            .args(["docker/scheduler-compose-test.sh", "fixture-image"])
            .current_dir(root)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(!root.join("live").exists());
        let standalone = fs::read_to_string(root.join("observed")).unwrap();
        assert_ne!(standalone, receipt);
        assert!(!Path::new(standalone.lines().next().unwrap()).exists());
    }

    #[test]
    fn marker_in_either_stream_ends_the_wait() {
        assert!(wait_for_marker(
            || sh("echo ran: marker >&2"),
            "marker",
            Duration::from_secs(10),
            Duration::from_secs(10),
        ));
    }

    /// A marker that only shows up after the deadline is a missed deadline.
    #[test]
    fn a_marker_after_the_deadline_is_not_seen() {
        let dir =
            std::env::temp_dir().join(format!("acceptance-late-marker-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let log = dir.join("log");
        let writer = {
            let log = log.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                std::fs::write(&log, "late marker\n").expect("write late marker");
            })
        };
        let script = format!("cat {} 2>/dev/null || true", log.display());
        assert!(!wait_for_marker(
            || sh(&script),
            "marker",
            Duration::from_secs(1),
            Duration::from_secs(10),
        ));
        writer.join().expect("writer thread");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The verdict comes from the wait alone: logs that contain the marker
    /// after the deadline do not pass, and a pass reads no logs.
    #[test]
    fn job_verdict_ignores_logs_read_after_the_deadline() {
        let err = scheduler_job_verdict(false, || format!("ran: {SCHEDULER_SMOKE_MARKER}"))
            .expect_err("a missed deadline fails");
        assert!(err.contains("within 75s"), "{err}");
        scheduler_job_verdict(true, || panic!("logs are not read on success"))
            .expect("the marker was seen in time");
    }

    /// A poll that never returns is killed at the overall deadline.
    #[test]
    fn a_hanging_poll_does_not_outlive_the_deadline() {
        let started = Instant::now();
        assert!(!wait_for_marker(
            || sh("sleep 30"),
            "marker",
            Duration::from_secs(1),
            Duration::from_secs(60),
        ));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// A poll killed at the deadline does not count, even when it printed
    /// the marker before it was killed (R4-8).
    #[test]
    fn a_timed_out_poll_with_the_marker_is_not_seen() {
        assert!(!wait_for_marker(
            || sh("echo marker; sleep 30"),
            "marker",
            Duration::from_secs(1),
            Duration::from_secs(60),
        ));
    }

    fn finished(timed_out: bool, stdout: &str) -> io::Result<Finished> {
        Ok(Finished {
            exit_code: Some(0),
            timed_out,
            pipes_held: false,
            stdout: Captured {
                text: stdout.to_owned(),
                truncated: false,
            },
            stderr: Captured::default(),
        })
    }

    #[test]
    fn scheduler_rejects_a_marker_from_a_failed_or_incomplete_log_read() {
        let deadline = Instant::now();
        for (exit, held) in [(Some(1), false), (None, false), (Some(0), true)] {
            let mut poll = finished(false, "ran: marker").unwrap();
            poll.exit_code = exit;
            poll.pipes_held = held;
            assert!(!poll_saw_marker(&Ok(poll), "marker", deadline, deadline));
        }
    }

    /// `run_bounded` checks for exit before its timeout every 50 ms, so a
    /// poll that prints the marker and exits just past the deadline returns
    /// with `timed_out: false`; it is accepted only when it returned by the
    /// deadline (R4-8).
    #[test]
    fn a_poll_returning_after_the_deadline_is_not_seen() {
        let deadline = Instant::now();
        let late = deadline + Duration::from_millis(20);
        let early = deadline - Duration::from_millis(20);
        let in_time = finished(false, "ran: marker");
        assert!(!poll_saw_marker(&in_time, "marker", late, deadline));
        assert!(poll_saw_marker(&in_time, "marker", early, deadline));
        assert!(poll_saw_marker(&in_time, "marker", deadline, deadline));
        assert!(!poll_saw_marker(
            &finished(true, "ran: marker"),
            "marker",
            early,
            deadline
        ));
        assert!(!poll_saw_marker(
            &finished(false, "no job yet"),
            "marker",
            early,
            deadline
        ));
        assert!(!poll_saw_marker(
            &Err(io::Error::other("spawn failed")),
            "marker",
            early,
            deadline
        ));
    }
}
