use super::super::{
    checks::{check_acceptance_documents, check_toolchain_pins, check_tooling_dependency_boundary},
    executor::LaneExecutor,
    util::strings,
};

pub(super) fn run(executor: &mut LaneExecutor<'_>) {
    executor.command(
        "fmt",
        "cargo",
        &strings(["fmt", "--all", "--", "--check"]),
        &[],
        0,
    );
    executor.command(
        "clippy",
        "cargo",
        &strings([
            "clippy",
            "--workspace",
            "--all-targets",
            "--locked",
            "--",
            "-D",
            "warnings",
        ]),
        &[],
        0,
    );
    // Intra-doc links and HTML in docs must stay valid. Cargo prefers
    // CARGO_ENCODED_RUSTDOCFLAGS over RUSTDOCFLAGS, so set the former: an
    // inherited value such as `-Awarnings` cannot weaken the gate. Rustdoc
    // flags only affect rustdoc, so build and Clippy caches are untouched.
    executor.command(
        "rustdoc",
        "cargo",
        &strings(["doc", "--workspace", "--no-deps", "--locked"]),
        &[("CARGO_ENCODED_RUSTDOCFLAGS", "-Dwarnings")],
        0,
    );
    executor.command(
        "swallowed-errors",
        "bash",
        &strings([".ci/check_swallowed_errors.sh"]),
        &[],
        0,
    );
    executor.command(
        "dependency-policy",
        "bash",
        &strings([".ci/check_dependency_security_policy.sh"]),
        &[],
        0,
    );
    executor.command(
        "receipt-checker-tests",
        "python3",
        &strings(["-B", ".ci/test_acceptance_receipt.py"]),
        &[],
        0,
    );
    match std::env::current_exe() {
        Ok(runner) => {
            executor.command(
                "full-runner-tests",
                "python3",
                &strings([
                    "-B",
                    "tools/acceptance/test_full.py",
                    &runner.to_string_lossy(),
                ]),
                &[],
                0,
            );
        }
        Err(error) => executor.check(
            "full-runner-tests",
            "locate acceptance runner",
            Err(error.to_string()),
        ),
    }
    // The release workflow's image policy (version-tag reuse and alias
    // reconciliation), against a file-backed fake registry.
    executor.command(
        "release-promotion",
        "sh",
        &strings([".github/scripts/release-promotion-test.sh"]),
        &[],
        0,
    );
    // The release workflow's GitHub Release policy (notes extraction,
    // create / complete, Latest), against a file-backed fake GitHub.
    executor.command(
        "release-github",
        "sh",
        &strings([".github/scripts/release-github-test.sh"]),
        &[],
        0,
    );
    // Crontab selection and input rejection of the scheduler entrypoint, with
    // a stub supercronic (no scheduler is started).
    executor.command(
        "scheduler-entrypoint",
        "sh",
        &strings(["docker/scheduler-entrypoint-test.sh"]),
        &[],
        0,
    );
    executor.check(
        "toolchain-pins",
        "workflow and Dockerfile toolchain pins equal rust-toolchain.toml's channel",
        check_toolchain_pins(executor.repo_root()),
    );
    executor.check(
        "tooling-boundary",
        "acceptance tooling has no product-crate dependency",
        check_tooling_dependency_boundary(executor.repo_root()),
    );
    executor.check(
        "acceptance-docs",
        "all acceptance case documents declare a valid current status",
        check_acceptance_documents(executor.repo_root()),
    );
}
