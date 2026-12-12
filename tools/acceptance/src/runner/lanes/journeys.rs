use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
};

use crate::runner::executor::{LaneExecutor, ProcessOutput};

const MATRIX: &str = "docs/operations/user-journeys.md";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Suite {
    Workspace,
    Sqlite,
    Postgres,
    PostgresStorage,
}

impl Suite {
    fn for_platform(platform: &str) -> Option<Self> {
        match platform {
            "全部" | "Unix" => Some(Self::Workspace),
            "SQLite" => Some(Self::Sqlite),
            "PostgreSQL" => Some(Self::Postgres),
            "PostgreSQL 存储" => Some(Self::PostgresStorage),
            _ => None,
        }
    }

    fn step(self) -> &'static str {
        match self {
            Self::Workspace => "workspace-test",
            Self::Sqlite => "sqlite-journey-tests",
            Self::Postgres => "postgres-journey-tests",
            Self::PostgresStorage => "postgres-storage-tests",
        }
    }
}

struct Journey<'a> {
    id: &'a str,
    platform: &'a str,
    tests: Vec<&'a str>,
}

fn rows(document: &str) -> Result<Vec<Journey<'_>>, String> {
    let mut ids = HashSet::new();
    let mut rows = Vec::new();
    for row in document.lines().map(str::trim).filter(|line| {
        line.strip_prefix('|')
            .and_then(|rest| rest.split('|').next())
            .is_some_and(|id| id.trim().starts_with("J-"))
    }) {
        let cells: Vec<_> = row.trim_matches('|').split('|').map(str::trim).collect();
        let [id, command, platform, action, feedback, evidence] = cells.as_slice() else {
            return Err(format!("malformed journey row: {row}"));
        };
        if !id[2..].bytes().all(|b| b.is_ascii_digit())
            || id.len() <= 2
            || !ids.insert(*id)
            || Suite::for_platform(platform).is_none()
            || [command, action, feedback]
                .iter()
                .any(|cell| cell.is_empty())
        {
            return Err(format!("invalid or duplicate journey: {row}"));
        }
        let tests = evidence
            .split(',')
            .map(|entry| {
                entry
                    .trim()
                    .strip_prefix('`')
                    .and_then(|s| s.strip_suffix('`'))
                    .filter(|s| {
                        !s.is_empty()
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
                    })
                    .ok_or_else(|| format!("{id}: invalid libtest name {entry:?}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if tests.iter().collect::<HashSet<_>>().len() != tests.len() {
            return Err(format!("{id}: duplicate test name"));
        }
        rows.push(Journey {
            id,
            platform,
            tests,
        });
    }
    if rows.is_empty() {
        return Err(format!("{MATRIX}: no journey rows"));
    }
    Ok(rows)
}

/// Each evidence name must resolve to one passing invocation. Integration
/// targets share stdout, so an ignored twin must not borrow another's pass.
fn test_results(stdout: &str) -> HashMap<&str, bool> {
    let mut results = HashMap::new();
    for (name, outcome) in stdout
        .lines()
        .filter_map(|line| line.strip_prefix("test ")?.rsplit_once(" ... "))
    {
        results
            .entry(name)
            .and_modify(|ok| *ok = false)
            .or_insert(outcome == "ok");
    }
    results
}

/// A journey is credited only by its own successful test process. The SQLite
/// subset is also runnable on hosts without permission to listen on loopback.
pub(super) fn run(executor: &mut LaneExecutor<'_>, suite: Suite, mut args: Vec<String>) {
    let document = fs::read_to_string(executor.repo_root().join(MATRIX));
    let journeys = document
        .as_ref()
        .map_err(|e| format!("{MATRIX}: {e}"))
        .and_then(|doc| rows(doc));
    let journeys = match journeys {
        Ok(rows) => rows
            .into_iter()
            .filter(|row| Suite::for_platform(row.platform) == Some(suite))
            .collect::<Vec<_>>(),
        Err(error) => {
            executor.check(suite.step(), MATRIX, Err(error));
            return;
        }
    };
    if journeys.is_empty() {
        executor.check(
            suite.step(),
            MATRIX,
            Err("no journeys assigned to suite".into()),
        );
        return;
    }
    if suite == Suite::Sqlite {
        args.push("--exact".into());
        let names: BTreeSet<_> = journeys
            .iter()
            .flat_map(|row| &row.tests)
            .copied()
            .collect();
        args.extend(names.into_iter().map(str::to_owned));
    }
    // Test processes use their own fixtures, never the URL for the later PG smoke.
    let output = executor.command(suite.step(), "cargo", &args, &[("DATABASE_URL", "")], 0);
    record(executor, suite, &journeys, output.as_ref());
}

fn record(
    executor: &mut LaneExecutor<'_>,
    suite: Suite,
    journeys: &[Journey<'_>],
    output: Option<&ProcessOutput>,
) {
    let passed = output.map(|run| test_results(&run.stdout));
    for journey in journeys {
        let description = format!("libtest: {}", journey.tests.join(", "));
        if journey.platform == "Unix" && !cfg!(unix) {
            executor.skip(journey.id, &description, "requires Unix");
        } else if output.is_none() && !executor.dry_run() {
            executor.skip(
                journey.id,
                &description,
                &format!(
                    "{} did not complete successfully; see its failure output",
                    suite.step()
                ),
            );
        } else {
            let result = match (&passed, output) {
                (Some(_), Some(run)) if run.stdout_truncated => {
                    Err(format!("{} stdout truncated", suite.step()))
                }
                (Some(names), _) => {
                    let missing: Vec<_> = journey
                        .tests
                        .iter()
                        .filter(|name| names.get(**name) != Some(&true))
                        .collect();
                    if missing.is_empty() {
                        Ok(())
                    } else {
                        Err(format!(
                            "missing or ambiguous passing test results: {missing:?}"
                        ))
                    }
                }
                _ => Ok(()), // dry run
            };
            executor.check(journey.id, &description, result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_ignored_failed_and_similarly_named_tests_do_not_pass() {
        let names = test_results(
            "test first ... ignored\ntest first_try ... ok\ntest first ... FAILED\ntest nested::first ... ok\ntest twin ... ignored, fixture\ntest twin ... ok\ntest result: ok. 1 passed",
        );
        assert_eq!(names.get("first"), Some(&false));
        assert_eq!(names.get("twin"), Some(&false));
        assert_eq!(names.get("first_try"), Some(&true));
        assert_eq!(names.get("nested::first"), Some(&true));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_suite_cannot_supply_passing_receipts_in_its_diagnostics() {
        use crate::{Status, runner::executor::ExecOptions};
        use std::path::Path;

        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut executor =
            LaneExecutor::new(&root, Path::new("target"), "", ExecOptions::default());
        let output = executor.command(
            "workspace-test",
            "sh",
            &[
                "-c".into(),
                "echo 'test first_run_to_report_and_snapshot_recovery ... ok'; exit 1".into(),
            ],
            &[],
            0,
        );
        let document =
            "| J-01 | run | 全部 | run | ok | `first_run_to_report_and_snapshot_recovery` |";
        record(
            &mut executor,
            Suite::Workspace,
            &rows(document).unwrap(),
            output.as_ref(),
        );
        let reports = executor.into_steps();
        assert_eq!(reports[0].status, Status::Failed);
        assert!(reports.len() > 1);
        assert!(
            reports[1..]
                .iter()
                .all(|step| step.status == Status::Skipped)
        );
    }

    #[test]
    fn successful_process_still_needs_complete_unambiguous_named_evidence() {
        use crate::{Status, runner::executor::ExecOptions};
        use std::path::Path;
        let cases = rows("| J-01 | backfill | SQLite | run | ok | `a::first`, `second` |").unwrap();
        for (last, truncated, status) in [
            ("test second ... ok", false, Status::Passed),
            ("test second ... ok", true, Status::Failed),
            ("test second ... ignored", false, Status::Failed),
            (
                "test second ... ok\ntest second ... ok",
                false,
                Status::Failed,
            ),
            ("test second_longer ... ok", false, Status::Failed),
        ] {
            let mut executor = LaneExecutor::new(
                Path::new("."),
                Path::new("target"),
                "",
                ExecOptions::default(),
            );
            let output = ProcessOutput {
                stdout: format!("test a::first ... ok\n{last}"),
                stdout_truncated: truncated,
            };
            record(&mut executor, Suite::Sqlite, &cases, Some(&output));
            assert_eq!(executor.into_steps()[0].status, status);
        }
    }

    #[test]
    fn malformed_or_duplicate_rows_are_rejected() {
        let row = "| J-01 | doctor | 全部 | run | healthy | `shallow`, `deep` |";
        assert_eq!(rows(row).unwrap()[0].tests, ["shallow", "deep"]);
        assert_eq!(rows(&row.replace("| J-01", "|J-01")).unwrap()[0].id, "J-01");
        assert!(rows(&format!("{row}\n{row}")).is_err());
        assert!(rows(&row.replace("`shallow`", "missing name")).is_err());
        assert!(rows(&row.replace("`shallow`", "`deep`")).is_err());
        assert!(rows(&row.replace(" | healthy", "")).is_err());
        assert!(rows("").is_err());
    }
}
