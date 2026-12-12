"""Run with python3 -B tools/acceptance/test_full.py PATH_TO_ACCEPTANCE_BINARY."""
from contextlib import redirect_stderr
import io
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import full


class ProvisioningTests(unittest.TestCase):
    def test_run_failure_removes_only_our_container_and_drops_the_url(self):
        container = "a" * 64
        env, result = {}, {}
        with patch.object(full, "docker", side_effect=[container, "127.0.0.1:5555", ""]) as docker, \
             patch.object(full.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)):
            with self.assertRaisesRegex(RuntimeError, "aborted"):
                with full.disposable_postgres(env, result):
                    self.assertTrue(env["DATABASE_URL"].endswith("@127.0.0.1:5555/postgres"))
                    self.assertEqual(result["postgres"], "ready")
                    raise RuntimeError("aborted")
            start = docker.call_args_list[0]
            self.assertEqual(start.args[:3], ("compose", "--env-file", os.devnull))
            self.assertRegex(start.args[start.args.index("-p") + 1], r"^rss-acceptance-[0-9a-f]{24}$")
            self.assertEqual(start.args[-5:], ("run", "--rm", "-d", "--service-ports", "postgres"))
            self.assertNotIn(start.kwargs["env"]["POSTGRES_PASSWORD"], str(start.args))
            self.assertEqual(docker.call_args.args, ("rm", "-f", container))
            self.assertEqual(result["postgres_cleanup"], "removed")
            self.assertNotIn("DATABASE_URL", env)

    def test_failed_cleanup_is_reported_without_losing_the_verifier_or_process_error(self):
        env, result = {}, {}
        container = "b" * 64
        with patch.object(full, "docker", side_effect=[container, "127.0.0.1:5555", OSError()]), \
             patch.object(full.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)):
            with self.assertRaisesRegex(RuntimeError, "aborted"):
                with redirect_stderr(io.StringIO()), full.disposable_postgres(env, result):
                    raise RuntimeError("aborted")
        self.assertNotIn("DATABASE_URL", env)
        self.assertEqual(result["postgres_cleanup"], "failed (OSError)")
        self.assertEqual(result["retained_container"], container)
        self.assertFalse(full.passed(dict(result, unchanged=True, exit_codes={"verify": 0})))

    def test_failure_summary_distinguishes_skips_and_absent_steps_by_lane(self):
        def lane(name, steps):
            return {"lane": name, "steps": [{"id": key, "status": status} for key, status in steps]}

        def plan(name, ids):
            return lane(name, [(key, "planned") for key in ids])

        planned = {"lanes": [plan("workspace", ["test", "J-01"]), plan("postgres", ["info", "test"]),
                             plan("release", ["test"]), plan("docker", ["info"])]}
        report = {"lanes": [lane("workspace", [("test", "failed"), ("J-01", "skipped")]),
                            lane("postgres", [("info", "failed")]), lane("release", [("test", "passed")])]}
        result = full.breakdown(planned, report)
        self.assertEqual(result["workspace"], {"planned": 2, "passed": 0, "failed": ["test"],
                                               "skipped": ["J-01"], "unreported": []})
        self.assertEqual(result["release"]["passed"], 1)
        self.assertEqual(result["postgres"]["unreported"], ["test"])
        self.assertEqual(result["docker"]["unreported"], ["info"])
        for malformed in (["test", "test"], ["unknown"]):
            report["lanes"][0] = lane("workspace", [(key, "passed") for key in malformed])
            with self.assertRaises(ValueError):
                full.breakdown(planned, report)

    def test_bad_binding_is_never_used_and_invalid_id_is_never_removed(self):
        container = "b" * 64
        for output in (["unknown"], [container, "0.0.0.0:4444", ""]):
            with self.subTest(output=output), patch.object(full, "docker", side_effect=output) as docker:
                env, result = {}, {}
                with redirect_stderr(io.StringIO()), full.disposable_postgres(env, result):
                    self.assertNotIn("DATABASE_URL", env)
                    self.assertIn("unavailable", result["postgres"])
                self.assertEqual(docker.call_count, len(output))
                if len(output) > 1:
                    self.assertEqual(docker.call_args.args, ("rm", "-f", container))

    @unittest.skipUnless(os.name == "posix", "Unix command fixtures")
    def test_unavailable_daemon_stops_before_builds_tests_or_cleanup(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            log = root / "commands"
            for name in ("docker", "cargo"):
                fake = root / name
                fake.write_text(f'#!/bin/sh\necho "{name} $1" >> "$TRACE"\nexit 1\n')
                fake.chmod(0o700)
            env = dict(PATH=tmp, TRACE=str(log), DATABASE_URL="postgres://localhost/unused")
            for lane in ("docker", "postgres"):
                for mode in ([], ["--fail-fast"]):
                    with self.subTest(lane=lane, mode=mode):
                        log.write_text("")
                        run = subprocess.run([RUNNER, "--format", "json", "run", "--lane", lane, *mode],
                                             cwd=full.ROOT, env=env, text=True, capture_output=True, timeout=20)
                        self.assertEqual(run.returncode, 1, run.stderr)
                        steps = json.loads(run.stdout)["lanes"][0]["steps"]
                        self.assertEqual(log.read_text().splitlines(), ["docker info"])
                        self.assertEqual(steps[-1]["id"], "docker-info" if lane == "docker" else "postgres-docker-info")
                        self.assertEqual(steps[-1]["status"], "failed")


if __name__ == "__main__":
    RUNNER = Path(sys.argv.pop(1)).resolve(strict=True)
    unittest.main()
