use super::super::{executor::LaneExecutor, util::strings};

use super::journeys::{self, Suite};

pub(super) fn run(executor: &mut LaneExecutor<'_>) {
    executor.command(
        "workspace-build",
        "cargo",
        &strings(["build", "--workspace", "--locked"]),
        &[],
        0,
    );
    journeys::run(
        executor,
        Suite::Workspace,
        strings([
            "test",
            "--workspace",
            "--locked",
            "--no-fail-fast",
            "--",
            "--format",
            "pretty",
            "--color",
            "never",
        ]),
    );
    // A separate process captures the actual serialized messages at a
    // loopback provider and compares them with the task and version rows.
    let binary = executor
        .target_dir()
        .join("debug")
        .join(format!("rss-ai-news{}", std::env::consts::EXE_SUFFIX));
    for (step, probe) in [
        (
            "ai-backfill-probe",
            "tools/acceptance/probes/ai_backfill.py",
        ),
        (
            "ai-delivery-probe",
            "tools/acceptance/probes/pinned_delivery.py",
        ),
        (
            "jev-screening-probe",
            "tools/acceptance/probes/jev_screening.py",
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
}
