"""Compare two same-profile CLI binaries on a mixed-latency extraction queue."""
import argparse
from collections import Counter
from contextlib import closing
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import sqlite3
import statistics
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
ITEMS = range(1, 9)
CONCURRENCY = 4


class Site(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        addr = f"http://127.0.0.1:{self.server.server_port}"
        if self.path == "/feed":
            items = "".join(
                f"<item><title>Article {i}</title><link>{addr}/article/{i}</link><guid>{i}</guid></item>"
                for i in ITEMS
            )
            self.reply("application/rss+xml", f'<rss version="2.0"><channel><title>Fixture</title>'
                       f'<link>{addr}/feed</link><description>fixture</description>{items}</channel></rss>')
            return
        if self.path not in {f"/article/{i}" for i in ITEMS}:
            self.send_error(404)
            return
        item = int(self.path.rsplit("/", 1)[1])
        self.server.record(item, "start")
        try:
            time.sleep(1.2 if item in (1, 5) else 0.055)
            body = f"This is a long paragraph providing useful information for article number {item}. " * 12
            self.reply("text/html", f"<html><head><title>Article {item}</title></head>"
                       f"<body><article><h1>Article {item}</h1><p>{body}</p></article></body></html>")
        finally:
            self.server.record(item, "end")

    def reply(self, content_type, text):
        data = text.encode()
        self.send_response(200)
        self.send_header("Content-Type", f"{content_type}; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Fixture(ThreadingHTTPServer):
    def __init__(self):
        super().__init__(("127.0.0.1", 0), Site)
        self.events = []
        self.lock = threading.Lock()

    def record(self, item, event):
        with self.lock:
            self.events.append((item, event, time.monotonic()))


def replace_once(text, old, new):
    if text.count(old) != 1:
        raise ValueError(f"fixture expects exactly one occurrence of {old!r}")
    return text.replace(old, new)


def measure(binary, cwd, server):
    (cwd / "categories").mkdir()
    (cwd / "data").mkdir()
    category = (ROOT / "tools/acceptance/fixtures/offline-category.toml").read_text()
    category = replace_once(category, "https://bench.test/feed", f"http://127.0.0.1:{server.server_port}/feed")
    (cwd / "categories/ai.toml").write_text(category)
    app = (ROOT / "configs/app.toml.example").read_text()
    app = replace_once(app, "[ai]\nenabled = true", "[ai]\nenabled = false")
    app = replace_once(app, "concurrent_fetches = 5", f"concurrent_fetches = {CONCURRENCY}")
    (cwd / "app.toml").write_text(app)

    db_path = cwd / "queue.db"
    with server.lock:
        server.events.clear()
    start = time.monotonic()
    proc = subprocess.run(
        [binary, "--config-dir", cwd, "--db-path", db_path, "-o", "json", "ingest",
         "--batch-size", str(CONCURRENCY), "--max-batches", "0"],
        cwd=cwd, env={"PATH": os.defpath, "NO_PROXY": "127.0.0.1,localhost"},
        capture_output=True, text=True, timeout=120,
    )
    elapsed = time.monotonic() - start
    if proc.returncode != 0:
        raise RuntimeError(f"ingest exited {proc.returncode}: {proc.stdout}\n{proc.stderr}")
    receipt = json.loads(proc.stdout)
    if receipt["status"] != "success" or receipt["summary"]["articles_persisted"] != len(ITEMS):
        raise ValueError(f"unexpected ingest receipt: {receipt}")
    with closing(sqlite3.connect(db_path)) as db:
        states = dict(db.execute("SELECT state, count(*) FROM feed_entries GROUP BY state"))
        attempts = dict(db.execute("SELECT attempt_count, count(*) FROM feed_entries GROUP BY attempt_count"))
    if states != {"persisted": len(ITEMS)} or attempts != {1: len(ITEMS)}:
        raise ValueError(f"unexpected database rows: {states=}, {attempts=}")

    with server.lock:
        events = server.events.copy()
    expected = Counter((item, event) for item in ITEMS for event in ("start", "end"))
    if Counter((item, event) for item, event, _ in events) != expected:
        raise ValueError(f"expected one request per article: {events}")
    active = peak = 0
    timeline = []
    for item, event, timestamp in events:
        active += 1 if event == "start" else -1
        peak = max(peak, active)
        timeline.append([item, event, round(timestamp - start, 3), active])
    if peak != CONCURRENCY or active != 0:
        raise ValueError(f"expected peak {CONCURRENCY} and zero remaining: {timeline}")
    return {"batch": CONCURRENCY, "maxb": 0, "attempts": attempts, "states": states, "peak": peak,
            "elapsed": round(elapsed, 3), "http_span_s": round(events[-1][2] - events[0][2], 3),
            "timeline": timeline, "receipt": receipt}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--repeat", default=3, type=int, choices=range(1, 21), help="paired rounds")
    args = parser.parse_args()
    binaries = {key: path.resolve(strict=True) for key, path in
                (("baseline", args.baseline), ("candidate", args.candidate))}
    digests = {}
    for key, binary in binaries.items():
        with binary.open("rb") as stream:
            digests[key] = hashlib.file_digest(stream, "sha256").hexdigest()

    samples = []
    with Fixture() as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            for pair in range(args.repeat):
                for label in (binaries if pair % 2 == 0 else reversed(binaries)):
                    with tempfile.TemporaryDirectory(prefix="rss-extraction-slots-") as name:
                        result = measure(binaries[label], Path(name), server)
                        samples.append({"label": label, "pair": pair + 1, **result})
        finally:
            server.shutdown()
            thread.join()
    medians = {
        label: {key: statistics.median(s[key] for s in samples if s["label"] == label)
                for key in ("elapsed", "http_span_s")}
        for label in binaries
    }
    print(json.dumps({"platform": platform.platform(), "sha256": digests, "medians": medians,
                      "timeline_columns": ["item", "event", "seconds_from_run_start", "active_requests"],
                      "results": samples}, indent=2))


if __name__ == "__main__":
    main()
