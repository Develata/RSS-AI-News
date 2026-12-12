"""Measure the production SQLite link-hash dry-run with unique and colliding URLs."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import sqlite3
import statistics
import subprocess
import tempfile

from cli_measure import measure

ROOT = Path(__file__).resolve().parents[2]
ROWS = 30_000
PATH_PADDING = "x" * 1024


def seed(db_path, unique):
    with sqlite3.connect(db_path) as db:
        db.execute("PRAGMA foreign_keys = ON")
        db.execute("""INSERT INTO rule_versions(kind, version_tag, description, payload_sha256)
                      VALUES ('config', 'bench', 'bench', 'bench')""")
        db.execute("""INSERT INTO feed_sources(category_key, source_key, display_name, feed_url,
                                               feed_kind, config_version)
                      SELECT 'ai','bench','Bench','https://bench.test/feed','rss',id
                      FROM rule_versions WHERE kind='config' AND version_tag='bench'""")
        db.executemany("""INSERT INTO feed_entries(source_id,feed_entry_uid,normalized_link,link_hash,
                                                   title_raw,discovered_at)
                          VALUES (1,?,?,?,'Bench','2026-01-01T00:00:00Z')""",
                       ((str(i), f"https://bench.test/{i % unique}/{PATH_PADDING}",
                         hashlib.sha256(f"legacy-{i}".encode()).hexdigest()) for i in range(ROWS)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", type=Path, nargs="+", help="CLI binaries in the same build profile")
    parser.add_argument("--repeat", type=int, default=3, choices=range(1, 21))
    args = parser.parse_args()
    system = platform.system()
    if system not in ("Darwin", "Linux"):
        parser.error("process peak RSS requires macOS time or Linux GNU time")
    binaries = [str(binary.resolve(strict=True)) for binary in args.binaries]
    digests = {}
    for binary in binaries:
        with open(binary, "rb") as stream:
            digests[binary] = hashlib.file_digest(stream, "sha256").hexdigest()
    env = {"PATH": os.defpath, "LC_ALL": "C"}
    with tempfile.TemporaryDirectory(prefix="rss-reindex-bench-") as name:
        cwd = Path(name)
        (cwd / "categories").mkdir()
        fixture = ROOT / "tools/acceptance/fixtures/offline-category.toml"
        (cwd / "categories/ai.toml").write_bytes(fixture.read_bytes())
        app = (ROOT / "configs/app.toml.example").read_text().replace("enabled = true", "enabled = false", 1)
        (cwd / "app.toml").write_text(app)
        for unique in (ROWS, ROWS // 10):
            db = cwd / f"bench-{unique}.sqlite"
            common = ["--config-dir", str(cwd), "--db-path", str(db), "--log-level", "error", "-o", "json"]
            subprocess.run([binaries[0], *common, "migrate", "run"], cwd=cwd, env=env,
                           stdout=subprocess.DEVNULL, check=True)
            seed(db, unique)
            command = [*common, "reindex", "--target", "link_hash", "--dry-run", "--batch-size", "100"]
            samples = {binary: [] for binary in binaries}
            for i in range(args.repeat + 1):
                ordered = binaries if i % 2 == 0 else reversed(binaries)
                for binary in ordered:
                    receipt, sample = measure([binary, *command], cwd, env, system)
                    totals = receipt["summary"]["per_target"][0]
                    expected = {"scanned": ROWS, "updated": unique, "conflict_skipped": ROWS - unique,
                                "errors": 0, "unchanged": 0, "archived": 0}
                    if receipt["status"] != "success" or any(totals[k] != v for k, v in expected.items()):
                        raise ValueError(f"unexpected dry-run result: {receipt}")
                    if i:
                        samples[binary].append(sample)
            for binary, runs in samples.items():
                medians = {k: statistics.median(row[k] for row in runs) for k in runs[0]}
                print(json.dumps({
                    "binary": binary,
                    "sha256": digests[binary],
                    "platform": platform.platform(),
                    "rows": ROWS,
                    "distinct_urls": unique,
                    "medians": medians,
                    "samples": runs,
                }))


if __name__ == "__main__":
    main()
