"""Verify the acceptance evidence a Linux CI job is about to upload."""

import json
import re
import sys
from pathlib import Path

MATRIX = Path(__file__).resolve().parents[1] / "docs/operations/user-journeys.md"


def require(condition, message):
    if not condition:
        raise ValueError(message)


def steps_by_lane(report, expected_lanes, *, planned):
    status = "planned" if planned else "passed"
    require(type(report["schema_version"]) is int and report["schema_version"] == 1, "unknown acceptance report schema")
    require(report["dry_run"] is planned, "expected a dry run plan and a separate execution receipt")
    require(report["status"] == status, f"expected {status} matrix, got {report['status']}")
    lanes = report["lanes"]
    require(sorted(lane["lane"] for lane in lanes) == sorted(expected_lanes),
            f"expected exactly these lanes: {', '.join(expected_lanes)}")
    result = {}
    for lane in lanes:
        name = lane["lane"]
        require(name not in result and lane["status"] == status and lane["steps"],
                f"{name}: expected one nonempty {status} lane")
        steps = {}
        for step in lane["steps"]:
            key = step["id"]
            require(isinstance(key, str) and key and key not in steps, f"{name}: invalid or duplicate step {key!r}")
            require(step["status"] == status, f"{name}/{key}: expected {status}, got {step['status']}")
            expected = step.get("expected_exit_code", "missing")
            observed = step.get("exit_code", "missing")
            require(expected is None or type(expected) is int, f"{name}/{key}: missing or invalid expected exit")
            require(observed is None or type(observed) is int, f"{name}/{key}: missing or invalid observed exit")
            require(observed == (None if planned else expected), f"{name}/{key}: inconsistent exit code")
            require(step.get("error") is None, f"{name}/{key}: unexpected error in {status} step")
            steps[key] = step
        result[name] = steps
    return result


def require_same_ids(label, expected, actual):
    require(expected == actual, f"{label}: missing {sorted(expected - actual)}, unexpected {sorted(actual - expected)}")


SUITES = {
    "全部": ("workspace", "workspace-test"),
    "Unix": ("workspace", "workspace-test"),
    "SQLite": ("sqlite", "sqlite-journey-tests"),
    "PostgreSQL": ("postgres", "postgres-journey-tests"),
    "PostgreSQL 存储": ("postgres", "postgres-storage-tests"),
}


def journey_commands(matrix):
    result = {lane: {} for lane, _ in SUITES.values()}
    seen = set()
    for line in matrix.read_text(encoding="utf-8").splitlines():
        if not re.match(r"^\s*\|\s*J-", line):
            continue
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        require(len(cells) == 6, f"malformed journey: {line}")
        key, _, environment = cells[:3]
        require(re.fullmatch(r"J-[0-9]+", key) and key not in seen, f"invalid or duplicate journey {key}")
        require(environment in SUITES, f"{key}: unknown environment {environment}")
        tests = [item.strip() for item in cells[-1].split(",")]
        require(all(re.fullmatch(r"`[a-zA-Z0-9_:]+`", test) for test in tests), f"{key}: invalid test name")
        require(len(tests) == len(set(tests)), f"{key}: duplicate test name")
        lane, suite = SUITES[environment]
        result[lane][key] = (suite, [test[1:-1] for test in tests])
        seen.add(key)
    return result


# SmokeWorkspace, Docker images and the scheduler container take their names
# from the runner PID. Each temporary directory also has its own timestamp.
RESOURCE = re.compile(
    r"(?<![\w.-])rss-ai-news-acceptance"
    r"(?:(?:-(?P<dir>sqlite|postgres|docker|compose)-(?P<owner>[0-9]+)-(?P<nonce>[0-9]+))"
    r"|(?P<kind>[:-])(?P<pid>[0-9]+)(?P<image>-(?:runtime|debug|scheduler))?)"
    r'(?=$|[\s"/\\])'
)


def command_parts(step, label, resources):
    """Keep arguments literal except for consistent, runner-generated names."""
    command = step.get("command")
    require(isinstance(command, str) and command.strip(), f"{label}: missing command")
    parts, start = [], 0
    for match in RESOURCE.finditer(command):
        directory, owner, nonce, kind, pid, image = match.groups()
        require(resources.setdefault("pid", owner or pid) == (owner or pid),
                f"{label}: command uses a different resource owner")
        if directory:
            require(resources.setdefault(directory, nonce) == nonce,
                    f"{label}: command uses a different smoke directory")
        parts.extend([command[start:match.start()], (directory, kind, image)])
        start = match.end()
    return [*parts, command[start:]]


def check_journeys(lane, steps, expected):
    require(expected, f"{lane}: no documented journeys")
    require_same_ids(f"{lane} journeys", expected.keys(), {key for key in steps if key.startswith("J-")})
    position = {key: i for i, key in enumerate(steps)}
    for key, (suite, tests) in expected.items():
        require(suite in steps and steps[suite]["exit_code"] == 0 and position[suite] < position[key],
                f"{lane}/{key}: missing successful cargo test invocation for {suite}")
        require(steps[key]["exit_code"] is None and steps[key]["command"] == "libtest: " + ", ".join(tests),
                f"{lane}/{key}: named tests differ from the current journey matrix")
    if lane == "sqlite":
        args = steps["sqlite-journey-tests"]["command"].split()
        names = sorted({test for _, tests in expected.values() for test in tests})
        require("--exact" in args and args[args.index("--exact")+1:] == names,
                "sqlite: --exact filters differ from the current journey matrix")


def check(report, plan, expected_lanes, matrix):
    executed = steps_by_lane(report, expected_lanes, planned=False)
    planned = steps_by_lane(plan, expected_lanes, planned=True)
    require(report["expected_version"] == plan["expected_version"], "plan and receipt candidate versions differ")
    require(list(executed) == list(planned), "lane order differs from the dry run")
    journeys = journey_commands(matrix)
    observed_resources, planned_resources = {}, {}
    for name, steps in executed.items():
        require_same_ids(name, planned[name].keys(), steps.keys())
        require(list(steps) == list(planned[name]), f"{name}: step order differs from the dry run")
        for key, step in steps.items():
            label = f"{name}/{key}"
            require(command_parts(step, label, observed_resources)
                    == command_parts(planned[name][key], label, planned_resources),
                    f"{label}: command differs from the dry run")
            require(step["expected_exit_code"] == planned[name][key]["expected_exit_code"],
                    f"{name}/{key}: exit contract differs from the dry run")
        if name in journeys:
            check_journeys(name, steps, journeys[name])


if __name__ == "__main__":
    if len(sys.argv) < 4:
        sys.exit("usage: check_acceptance_receipt.py REPORT PLAN LANE [LANE ...]")
    try:
        receipt, plan = (json.loads(Path(path).read_text(encoding="utf-8")) for path in sys.argv[1:3])
        check(receipt, plan, sys.argv[3:], MATRIX)
    except (OSError, ValueError, KeyError, TypeError) as error:
        sys.exit(f"acceptance receipt rejected: {error}")
