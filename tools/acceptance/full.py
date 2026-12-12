"""Run the repository's full gate with an isolated PG16 and retain the plan and receipt."""
import argparse
from contextlib import contextmanager
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[2]
LANES = ["static", "workspace", "sqlite", "postgres", "docker", "release"]
INPUTS = [".cargo", ".ci", ".github", "src", "crates", "migrations", "docker", "tests",
          "tools/acceptance", "tools/perf", "configs", "docs/acceptance-cases", "docs/operations",
          "docs/reports/releases", "docs/plan", "docs/adr", ".dockerignore", "README.md",
          "Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]


def fingerprint():
    names = subprocess.check_output(["git", "ls-files", "--cached", "--others", "--exclude-standard",
                                     "-z", "--", *INPUTS], cwd=ROOT).split(b"\0")
    digest = sha256()
    count = 0
    for name in sorted(set(names) - {b"", b"configs/categories/ai4edu.toml.example"}):
        path = ROOT / os.fsdecode(name)
        if path.is_file():
            digest.update(name + b"\0" + sha256(path.read_bytes()).digest())
            count += 1
    return {"files": count, "sha256": digest.hexdigest()}


def docker(*args, env, timeout=30):
    return subprocess.check_output(["docker", *args], cwd=ROOT, env=env, text=True,
                                   timeout=timeout).strip()


@contextmanager
def disposable_postgres(env, result):
    """The caller never supplies a URL. Failure still lets other lanes report."""
    env.pop("DATABASE_URL", None)
    container = None
    try:
        try:
            password = secrets.token_hex(24)
            project = "rss-acceptance-" + secrets.token_hex(12)
            result["compose_project"] = project
            fixture = ROOT / "tools/acceptance/fixtures/postgres.compose.yaml"
            cid = docker("compose", "--env-file", os.devnull, "-p", project, "-f", str(fixture),
                         "run", "--rm", "-d", "--service-ports", "postgres",
                         env=dict(env, POSTGRES_PASSWORD=password), timeout=180)
            if not re.fullmatch(r"[a-f0-9]{64}", cid):
                raise ValueError("docker compose run returned no container ID")
            container = cid
            binding = docker("port", container, "5432/tcp", env=env)
            if not re.fullmatch(r"127\.0\.0\.1:[0-9]+", binding):
                raise ValueError("expected one local PostgreSQL port")
            for _ in range(60):
                # The image initializes using a temporary Unix-socket-only server.
                ready = subprocess.run(["docker", "exec", container, "pg_isready", "-h", "127.0.0.1",
                                        "-U", "postgres"], env=env, capture_output=True, timeout=10)
                if ready.returncode == 0:
                    break
                time.sleep(1)
            else:
                raise TimeoutError("PG16 TCP readiness")
            env["DATABASE_URL"] = f"postgres://postgres:{password}@{binding}/postgres"
            result["postgres"] = "ready"
        except (OSError, subprocess.SubprocessError, ValueError) as error:
            result["postgres"] = f"unavailable ({type(error).__name__})"
            print(f"PG16 fixture unavailable: {error}. Running full with no DATABASE_URL.", file=sys.stderr)
        yield
    finally:
        env.pop("DATABASE_URL", None)
        if container:
            try:
                docker("rm", "-f", container, env=env)
                result["postgres_cleanup"] = "removed"
            except (OSError, subprocess.SubprocessError) as error:
                result["postgres_cleanup"] = f"failed ({type(error).__name__})"
                result["retained_container"] = container
                print(f"PG16 cleanup failed. Check container {container}.", file=sys.stderr)


def breakdown(plan, receipt):
    """Diagnostic inventory only. A complete pass still requires the independent verifier."""
    def index(rows, key):
        result = {row[key]: row for row in rows}
        if len(result) != len(rows):
            raise ValueError(f"duplicate {key}")
        return result

    planned = index(plan["lanes"], "lane")
    observed = index(receipt["lanes"], "lane")
    if observed.keys() - planned.keys():
        raise ValueError("unexpected lane")
    summary = {}
    for name, lane in planned.items():
        expected = index(lane["steps"], "id")
        actual = index(observed.get(name, {"steps": []})["steps"], "id")
        if actual.keys() - expected.keys():
            raise ValueError(f"{name}: unexpected steps")
        counts = dict(planned=len(expected), passed=0, failed=[], skipped=[], unreported=[])
        for step in expected:
            status = actual[step]["status"] if step in actual else "unreported"
            if status == "passed":
                counts["passed"] += 1
            elif status in ("failed", "skipped", "unreported"):
                counts[status].append(step)
            else:
                raise ValueError(f"{name}: unexpected step status")
        summary[name] = counts
    return summary


def passed(result):
    return (result["unchanged"] and result.get("postgres") == "ready"
            and result.get("postgres_cleanup") == "removed"
            and result["exit_codes"] == {"plan": 0, "receipt": 0, "verify": 0}
            and "inventory_error" not in result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="New directory for JSON receipts, outside the repository")
    out = parser.parse_args().output.resolve()
    if out.is_relative_to(ROOT):
        parser.error("choose an output directory outside the build context")
    out.mkdir(parents=True, exist_ok=False)
    env = os.environ.copy()
    for name in ("DATABASE_URL", "OPENAI_BASE_URL", "OPENAI_API_KEY", "GITHUB_TOKEN",
                 "RSSHUB_BASE_URL", "RSSHUB_ACCESS_KEY"):
        env.pop(name, None)
    if sys.platform == "darwin":
        env.setdefault("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_STRIP", "none")
        if env.get("CARGO_PROFILE_DEV_DEBUG") == "0":
            env.setdefault("CARGO_PROFILE_DEV_BUILD_OVERRIDE_STRIP", "none")
    env.setdefault("CARGO_BUILD_JOBS", "4")
    result = {"head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
              "before": fingerprint(), "exit_codes": {}}

    def run(name, command):
        output = out / f"{name}.json"
        with output.open("wb") as stream:
            process = subprocess.run(command, cwd=ROOT, env=env, stdout=stream)
        result["exit_codes"][name] = process.returncode
        result[name + "_sha256"] = sha256(output.read_bytes()).hexdigest()
        return process.returncode

    base = ["cargo", "acceptance", "--format", "json", "run", "--profile", "full"]
    try:
        if run("plan", [*base, "--dry-run"]):
            return 1
        with disposable_postgres(env, result):
            run("receipt", base)
        check = [sys.executable, "-B", ".ci/check_acceptance_receipt.py",
                 out / "receipt.json", out / "plan.json", *LANES]
        result["exit_codes"]["verify"] = subprocess.run(check, cwd=ROOT, env=env).returncode
        try:
            result["lanes"] = breakdown(*(json.loads((out / filename).read_text(encoding="utf-8"))
                                          for filename in ("plan.json", "receipt.json")))
        except (KeyError, OSError, TypeError, ValueError) as error:
            result["inventory_error"] = type(error).__name__
    finally:
        result["after"] = fingerprint()
        result["unchanged"] = result["before"] == result["after"]
        (out / "run.json").write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    return int(not passed(result))


if __name__ == "__main__":
    sys.exit(main())
