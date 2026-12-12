"""Run with python3 -B .ci/test_acceptance_receipt.py."""

import json
import subprocess
import sys
import unittest
from copy import deepcopy
from pathlib import Path
from tempfile import TemporaryDirectory

from check_acceptance_receipt import check

CHECK = Path(__file__).with_name("check_acceptance_receipt.py")


def fixture(lane, steps, *, planned=False):
    journeys = {"J-01": "libtest: first", "J-02": "libtest: second", "J-03": "libtest: pg",
                "J-04": "libtest: local", "sqlite-journey-tests": "cargo test -- --exact local"}
    status = "planned" if planned else "passed"
    return {
        "schema_version": 1, "dry_run": planned, "status": status, "expected_version": "1.0",
        "lanes": [{"lane": lane, "status": status, "steps": [
            {"id": key, "status": status, "command": journeys.get(key, key),
             "expected_exit_code": exit_code, "exit_code": None if planned else exit_code}
            for key, exit_code in steps
        ]}],
    }


class ReceiptTests(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.matrix = Path(temp.name) / "journeys.md"
        self.matrix.write_text("| J-01 | ingest | 全部 | run | ok | `first` |\n"
                               "| J-02 | publish | Unix | run | ok | `second` |\n"
                               "| J-03 | ingest | PostgreSQL | run | ok | `pg` |\n"
                               "| J-04 | migrate run | SQLite | run | ok | `local` |\n", encoding="utf-8")
        ids = [("workspace-test", 0), ("J-01", None), ("J-02", None)]
        self.report = fixture("workspace", ids)
        self.plan = fixture("workspace", ids, planned=True)
        self.steps = self.report["lanes"][0]["steps"]

    def check_workspace(self):
        check(self.report, self.plan, ["workspace"], self.matrix)

    def test_complete_receipt_and_incomplete_evidence(self):
        self.check_workspace()
        for status in ("skipped", "failed", "planned"):
            with self.subTest(status=status), self.assertRaisesRegex(ValueError, "J-02"):
                self.steps[-1]["status"] = status
                self.check_workspace()
        self.steps.pop()
        with self.assertRaisesRegex(ValueError, "missing.*J-02"):
            self.check_workspace()
        self.plan["lanes"][0]["steps"].pop()
        with self.assertRaisesRegex(ValueError, "workspace journeys.*J-02"):
            self.check_workspace()
        self.steps.append(self.steps[-1])
        with self.assertRaisesRegex(ValueError, "duplicate step"):
            self.check_workspace()

    def test_every_lane_rejects_a_missing_planned_step_and_an_unplanned_substitute(self):
        for lane in ("static", "sqlite", "postgres", "docker", "release"):
            with self.subTest(lane=lane):
                # Matching a nonzero expected CLI exit code is a passing step.
                ids = [("normal", 0), ("expected-refusal", 1)]
                if lane == "sqlite":
                    ids = [("sqlite-journey-tests", 0), ("J-04", None), *ids]
                if lane == "postgres":
                    ids = [("postgres-journey-tests", 0), ("J-03", None), *ids]
                report = fixture(lane, ids)
                plan = fixture(lane, ids, planned=True)
                check(report, plan, [lane], self.matrix)
                steps = report["lanes"][0]["steps"]
                removed = steps.pop()
                with self.assertRaisesRegex(ValueError, f"{lane}: missing.*expected-refusal"):
                    check(report, plan, [lane], self.matrix)
                steps.append(dict(removed, id="other-check"))
                with self.assertRaisesRegex(ValueError, "missing.*expected-refusal.*unexpected.*other-check"):
                    check(report, plan, [lane], self.matrix)

    def test_postgres_cannot_borrow_a_workspace_journey_or_pass_without_its_suite(self):
        for ids, message in [
            ([("postgres-journey-tests", 0), ("J-01", None)], "missing.*J-03.*unexpected.*J-01"),
            ([("postgres-journey-tests", 1), ("J-03", None)], "cargo test"),
            ([("J-03", None)], "cargo test"),
        ]:
            with self.subTest(ids=ids), self.assertRaisesRegex(ValueError, message):
                check(fixture("postgres", ids), fixture("postgres", ids, planned=True), ["postgres"], self.matrix)

    def test_rejects_wrong_lanes_dry_run_and_failed_test_process(self):
        with self.assertRaisesRegex(ValueError, "lanes"):
            check(self.report, self.plan, ["static", "workspace"], self.matrix)
        self.steps[0]["exit_code"] = 1
        with self.assertRaisesRegex(ValueError, "workspace-test.*exit code"):
            self.check_workspace()
        self.report["dry_run"] = True
        with self.assertRaisesRegex(ValueError, "dry run"):
            self.check_workspace()

    def test_each_journey_must_come_from_its_own_suite(self):
        for lane, platform, suite in [
            ("sqlite", "SQLite", "sqlite-journey-tests"),
            ("postgres", "PostgreSQL 存储", "postgres-storage-tests"),
        ]:
            with self.subTest(lane=lane):
                self.matrix.write_text(
                    f"| J-03 | migrate run | {platform} | migrate | ok | `pg` |\n",
                    encoding="utf-8",
                )
                ids = [(suite, 0), ("J-03", None)]
                report = fixture(lane, ids)
                plan = fixture(lane, ids, planned=True)
                if lane == "sqlite":
                    for data in (plan, report):
                        data["lanes"][0]["steps"][0]["command"] = "cargo test -- --exact pg"
                check(report, plan, [lane], self.matrix)
                for other in ("postgres-journey-tests", "workspace-test"):
                    for data in (plan, report):
                        data["lanes"][0]["steps"][0]["id"] = other
                    with self.assertRaisesRegex(ValueError, suite):
                        check(report, plan, [lane], self.matrix)

    def test_sqlite_filter_must_include_every_named_test_even_if_both_documents_agree(self):
        ids = [("sqlite-journey-tests", 0), ("J-04", None)]
        for filters in ("", "--exact", "--exact other", "--exact local other"):
            report = fixture("sqlite", ids)
            plan = fixture("sqlite", ids, planned=True)
            for data in (report, plan):
                data["lanes"][0]["steps"][0]["command"] = f"cargo test -- {filters}"
            with self.subTest(filters=filters), self.assertRaisesRegex(ValueError, "filters"):
                check(report, plan, ["sqlite"], self.matrix)

    def test_cannot_reorder_steps_or_turn_an_internal_check_into_a_process(self):
        self.steps.reverse()
        with self.assertRaisesRegex(ValueError, "order"):
            self.check_workspace()
        self.steps.reverse()
        for data in (self.plan, self.report):
            data["lanes"][0]["steps"][1].update(expected_exit_code=0)
        self.steps[1]["exit_code"] = 0
        with self.assertRaisesRegex(ValueError, "J-01"):
            self.check_workspace()

    def test_requires_matching_candidate_and_a_complete_plan(self):
        for field, wrong in (("dry_run", False), ("status", "passed"), ("expected_version", "2.0")):
            invalid = dict(self.plan, **{field: wrong})
            with self.subTest(field=field), self.assertRaises(ValueError):
                check(self.report, invalid, ["workspace"], self.matrix)
        for change in ("wrong lane", "duplicate step", "executed step"):
            invalid = deepcopy(self.plan)
            lane = invalid["lanes"][0]
            if change == "wrong lane":
                lane["lane"] = "docker"
            elif change == "duplicate step":
                lane["steps"].append(lane["steps"][0])
            else:
                lane["steps"][0]["status"] = "passed"
            with self.subTest(change=change), self.assertRaises(ValueError):
                check(self.report, invalid, ["workspace"], self.matrix)

    def test_same_id_cannot_mask_a_changed_or_omitted_named_test(self):
        for which in ("plan", "report", "both"):
            with self.subTest(which=which), self.assertRaisesRegex(ValueError, "J-01"):
                plan, report = deepcopy(self.plan), deepcopy(self.report)
                if which != "report":
                    plan["lanes"][0]["steps"][1]["command"] = "libtest: unrelated"
                if which != "plan":
                    report["lanes"][0]["steps"][1]["command"] = "libtest: unrelated"
                check(report, plan, ["workspace"], self.matrix)
        self.matrix.write_text(self.matrix.read_text().replace("`first`", "`first`, `new::second`"))
        with self.assertRaisesRegex(ValueError, "J-01"):
            self.check_workspace()

    def test_pass_label_cannot_override_planned_exit_or_reported_failure(self):
        ids = [("migrate", 0), ("expected-refusal", 78), ("internal-check", None),
               ("sqlite-journey-tests", 0), ("J-04", None)]
        original = fixture("sqlite", ids)
        dry = fixture("sqlite", ids, planned=True)
        check(original, dry, ["sqlite"], self.matrix)
        for side, index, change in (
            ("result", 0, {"exit_code": 1}), ("result", 0, {"exit_code": False}),
            ("result", 0, {"error": "failed"}), ("result", 0, {"exit_code": None}),
            ("result", 1, {"expected_exit_code": 0, "exit_code": 0}),
            ("result", 2, {"exit_code": 0}), ("plan", 1, {"exit_code": 78}),
            ("plan", 0, {"expected_exit_code": False}),
        ):
            with self.subTest(side=side, index=index, change=change), self.assertRaises(ValueError):
                report, plan = deepcopy(original), deepcopy(dry)
                target = report if side == "result" else plan
                target["lanes"][0]["steps"][index].update(change)
                check(report, plan, ["sqlite"], self.matrix)

    def test_step_id_and_exit_zero_cannot_substitute_another_command(self):
        for change in ("true", "", None, "workspace-test --ignored"):
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "workspace-test.*command"):
                report = deepcopy(self.report)
                step = report["lanes"][0]["steps"][0]
                if change is None:
                    del step["command"]
                else:
                    step["command"] = change
                check(report, self.plan, ["workspace"], self.matrix)
        self.report["schema_version"] = True
        with self.assertRaisesRegex(ValueError, "schema"):
            self.check_workspace()

    def test_resource_ids_can_change_between_runs_but_not_within_one_run(self):
        def docker_run(pid, nonce, planned):
            receipt = fixture("docker", [("start", 0), ("remove", 0)], planned=planned)
            start, remove = receipt["lanes"][0]["steps"]
            container = f"rss-ai-news-acceptance-{pid}"
            config = f'"/tmp/tmp dir/rss-ai-news-acceptance-docker-{pid}-{nonce}/configs"'
            start["command"] = f"docker run --name {container} -v {config} rss-ai-news-acceptance:{pid}-runtime"
            remove["command"] = f"docker rm -f {container} {config}"
            return receipt

        plan = docker_run(11, 321, True)
        report = docker_run(21, 432, False)
        check(report, plan, ["docker"], self.matrix)
        for old, new in (("-21 ", "-22 "), ("-432/", "-433/"), ("-docker-", "-sqlite-"), ("rm", "inspect")):
            with self.subTest(old=old), self.assertRaisesRegex(ValueError, "docker/remove.*command"):
                invalid = deepcopy(report)
                step = invalid["lanes"][0]["steps"][1]
                step["command"] = step["command"].replace(old, new)
                check(invalid, plan, ["docker"], self.matrix)

    def test_cli_rejects_missing_empty_or_concatenated_json_at_either_input(self):
        paths = [self.matrix.with_name(name) for name in ("receipt.json", "plan.json")]
        for broken in range(2):
            for content in (None, "", "{}{}"):
                with self.subTest(broken=broken, content=content):
                    for path, data in zip(paths, (self.report, self.plan)):
                        path.write_text(json.dumps(data), encoding="utf-8")
                    if content is None:
                        paths[broken].unlink()
                    else:
                        paths[broken].write_text(content, encoding="utf-8")
                    result = subprocess.run([sys.executable, CHECK, *paths, "workspace"],
                                            capture_output=True, text=True)
                    self.assertEqual(result.returncode, 1)
                    self.assertIn("acceptance receipt rejected", result.stderr)


if __name__ == "__main__":
    unittest.main()
