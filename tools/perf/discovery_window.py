"""Measure first-time historical ingestion with and without the discovery window."""
import argparse
from contextlib import closing
import hashlib
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import sqlite3
import statistics
import tempfile
import threading

from cli_measure import measure
from ingest_dedup import INGEST, LINK, Site, feed, seed_database, write_app


def compare(binary, rows, rounds):
    samples = {"archive_all": [], "seven_days": []}
    env = {"PATH": os.defpath, "LC_ALL": "C", "NO_PROXY": "127.0.0.1"}
    with tempfile.TemporaryDirectory(prefix="rss-window-") as directory, ThreadingHTTPServer(("127.0.0.1", 0), Site) as server:
        root = Path(directory)
        server.payload = feed([("seed", LINK)])
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            flags = ["--config-dir", str(root), "--log-level", "error", "-o", "json", "--db-path"]
            seed = seed_database(str(binary), server.server_port, root, env, flags)
            server.payload = feed((f"old-{n}", f"{LINK}/{n}") for n in range(rows)).replace(
                b"<title>News</title>", b"<title>News</title><pubDate>Sat, 01 Jan 2000 12:00:00 GMT</pubDate>")
            write_app(root, len(server.payload))
            app = root / "app.toml"
            template = app.read_text()
            assert template.count("candidate_window_days = 7") == 1
            for index in range(rounds + 1):
                policies = [(0, "archive_all"), (7, "seven_days")]
                for days, label in (policies if index % 2 == 0 else reversed(policies)):
                    app.write_text(template.replace("candidate_window_days = 7", f"candidate_window_days = {days}"))
                    database = root / f"{label}-{index}.db"
                    with closing(sqlite3.connect(seed)) as src, closing(sqlite3.connect(database)) as dst:
                        src.backup(dst)
                    receipt, sample = measure([binary, *flags, database, *INGEST], root, env, platform.system(), cpu_times=True)
                    expected = rows if days == 0 else 0
                    summary = receipt["summary"]
                    assert (summary["entries_discovered"], summary["entries_inserted"], summary["entries_out_of_window"]) == (rows, expected, rows - expected)
                    with closing(sqlite3.connect(database)) as db:
                        assert db.execute("SELECT count(*) FROM feed_entries WHERE state='pending_fetch'").fetchone() == (expected + 1,)
                        sample["sqlite_bytes"] = db.execute("SELECT page_count * page_size FROM pragma_page_count, pragma_page_size").fetchone()[0]
                    if index:
                        samples[label].append(sample)
        finally:
            server.shutdown()
            worker.join()
    with binary.open("rb") as executable:
        digest = hashlib.file_digest(executable, "sha256").hexdigest()
    return {"binary_sha256": digest, "platform": platform.platform(), "old_entries": rows,
            "warmups_per_policy": 1, "samples": samples, "medians": {
                label: {k: statistics.median(row[k] for row in group) for k in group[0]}
                for label, group in samples.items()}}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--rows", type=int, default=2000)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if not (1 <= args.rows <= 20_000 and args.rounds >= 1):
        parser.error("specify 1–20000 old entries and at least one measured round")
    print(json.dumps(compare(args.binary.resolve(), args.rows, args.rounds), indent=2))
