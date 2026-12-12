"""Exercise the operator's rollback snippets in a disposable scheduler service."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap

ROOT = Path(__file__).resolve().parents[1]


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def snippet(document, marker):
    blocks = re.findall(r"^ *```sh\n(.*?)^ *```\s*$", document, re.M | re.S)
    [block] = [textwrap.dedent(block) for block in blocks if marker in block]
    return block


def verify(work, image):
    document = (ROOT / "docs/operations/troubleshooting.md").read_text()
    maintenance = snippet(document, 'publish-maintenance </dev/null >"maintenance-$n.json"')
    hashes = snippet(document, '<paths.hex >"sums-$v.txt"')
    for name in ("data", "output", "configs/categories"):
        (work / name).mkdir(parents=True)
    (work / "data").chmod(0o777)
    shutil.copy(ROOT / "configs/app.toml.example", work / "configs/app.toml")
    shutil.copy(ROOT / "configs/categories/ai.toml.example", work / "configs/categories/ai.toml")
    # A change to the progress environment would select another real database.
    (work / ".env").write_text("DATABASE_URL=sqlite:///app/data/fixture-${COMPOSE_STATUS_STDOUT}.db\n")
    (work / "docker-compose.scheduler.yml").write_text("""services:
  rss-ai-news-scheduler:
    image: ${RSS_TEST_IMAGE:?}
    pull_policy: never
    network_mode: none
    environment:
      DATABASE_URL: ${DATABASE_URL:?}
    volumes:
      - ./data:/app/data
      - ./configs:/app/configs:ro
      - ./output:/app/output:ro
""")
    env = {**os.environ, "RSS_TEST_IMAGE": image, "COMPOSE_STATUS_STDOUT": "1",
           "COMPOSE_PROJECT_NAME": work.name}
    env.pop("DATABASE_URL", None)
    env.pop("COMPOSE_ENV_FILES", None)
    env.pop("COMPOSE_DISABLE_ENV_FILE", None)

    def run(*args):
        return subprocess.run(args, cwd=work, env=env, check=True, stdout=subprocess.PIPE).stdout

    cli = ["docker", "compose", "--progress", "quiet", "-f", "docker-compose.scheduler.yml",
           "run", "--rm", "--no-deps", "-T", "--entrypoint", "/usr/local/bin/rss-ai-news",
           "rss-ai-news-scheduler", "--config-dir", "/app/configs"]
    run(*cli, "migrate", "run")
    identity = run(*cli, "database-identity").strip()
    require(identity.startswith(b"sqlite|"), f"unexpected database identity: {identity!r}")
    for iteration in (1, 2):
        run("sh", "-eu", "-c", maintenance)
        status = (work / f"maintenance-{iteration}.exit").read_text().strip()
        require(status == "0", f"maintenance #{iteration} exited {status}")
        receipt = json.loads((work / f"maintenance-{iteration}.json").read_bytes())
        require(receipt["command"] == "publish-maintenance" and receipt["status"] == "success", receipt)
        require(receipt["summary"]["pending_renames_left"] == [], receipt)
    databases = {p.name for p in (work / "data").glob("*.db")}
    require(databases == {"fixture-1.db"}, f"maintenance selected another database: {databases}")
    require(run(*cli, "database-identity").strip() == identity, "database identity changed")

    name = "日报 with spaces.md"
    content = "original report\n".encode()
    (work / "output" / name).write_bytes(content)
    path = f"/app/output/{name}"
    (work / "paths.hex").write_text(path.encode().hex() + "\n")
    expected = f"{hashlib.sha256(content).hexdigest()}  {path}\n".encode()
    for version in ("before", "after"):
        run("sh", "-eu", "-c", hashes.replace("v=before ", f"v={version} ", 1))
        status = (work / f"sums-{version}.exit").read_text().strip()
        require(status == "0", f"{version} checksum exited {status}")
        require((work / f"sums-{version}.txt").read_bytes() == expected, f"incorrect {version} checksum receipt")
    (work / "paths.hex").write_text(b"/app/output/missing".hex() + "\n")
    run("sh", "-eu", "-c", hashes)
    require((work / "sums-before.exit").read_text().strip() == "1", "missing report must fail the checksum")


if __name__ == "__main__":
    [image] = sys.argv[1:]
    with tempfile.TemporaryDirectory(prefix="rss-runbook-") as directory:
        verify(Path(directory), image)
