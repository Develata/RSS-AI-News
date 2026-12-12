"""Test the pinned AI send boundary against real loopback HTTP and SQLite faults."""
import argparse
from contextlib import closing
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread

from ai_backfill import A1, B, ROOT, FIXTURE_KEY, binary_digest, check, configure, seed


class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.server.paths.append(self.path)
        if self.server.redirect and self.path == "/v1/chat/completions":
            self.send_response(307)
            self.send_header("Location", "/another-route")
            self.end_headers()
            return
        answer = dict(importance_score=90, keep_decision=True, summary="OK", tags=[])
        raw = json.dumps({"choices": [{"message": {"content": json.dumps(answer)}}]}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def exercise(binary, cwd, server):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    (cwd / "configs/app.toml").write_bytes((ROOT / "configs/app.toml.example").read_bytes())
    configure(cwd, "alpha", A1, "alpha-model")
    configure(cwd, "beta", B, "beta-model")
    url = f"http://127.0.0.1:{server.server_port}"
    server.paths, server.redirect = [], False

    def invoke(*args, base=url):
        env = dict(PATH=os.defpath, OPENAI_BASE_URL=base, OPENAI_API_KEY=FIXTURE_KEY)
        p = subprocess.run([binary, "-o", "json", "-C", "alpha", *args], env=env, cwd=cwd,
                           capture_output=True, text=True, timeout=40)
        check(p.returncode in (0, 1), (args, p.returncode, p.stdout, p.stderr))
        return p.returncode, json.loads(p.stdout)

    check(invoke("migrate", "run")[0] == 0, "migrate")
    results = []
    run = ("ai-run", "--batch-size", "1")
    with closing(sqlite3.connect(cwd / "data/rss-ai-news.db")) as db:
        seed(db)
        check(invoke("backfill", "--target", "ai", "--prompt-version-tag", "send")[0] == 0, "enqueue")

        def step(case, *args, base=url):
            before = len(server.paths)
            code, receipt = invoke(*args, base=base)
            attempts = db.execute("""SELECT attempt_count,model_index,model_id,outcome,request_sha256
                                     FROM ai_backfill_attempts ORDER BY attempt_count,model_index""").fetchall()
            state = db.execute("SELECT state,attempt_count FROM article_ai_results").fetchone()
            results.append(dict(case=case, exit=code, paths=server.paths[before:], attempts=attempts,
                                state=state, errors=[e["kind"] for e in receipt["errors"]]))
            return results[-1]

        change = step("route_change", *run, base=url + "/changed")
        check(change["errors"] == ["ai_input_blocked"] and change["state"] == ("pending", 0)
              and not change["paths"] and not change["attempts"], change)
        for event in ("INSERT", "UPDATE"):
            db.executescript(f"""CREATE TRIGGER journal_fault BEFORE {event} ON ai_backfill_attempts
                                 BEGIN SELECT RAISE(ABORT,'fixture fault'); END;""")
            sent = event == "UPDATE"
            row = step("lost_receipt" if sent else "journal_unavailable", *run)
            check(row["exit"] == 1 and row["state"][0] == "running", row)
            check(row["paths"] == (["/v1/chat/completions"] if sent else []), row)
            check([r[3] for r in row["attempts"]] == (["unknown"] if sent else []), row)
            db.executescript("DROP TRIGGER journal_fault;")
            wait = step("lease_still_active", *run)
            check(not wait["paths"] and wait["attempts"] == row["attempts"], wait)
            db.executescript("UPDATE article_ai_results SET lease_expires_at='2001-01-01T00:00:00Z';")
        server.redirect = True
        redirect = step("redirect", *run)
        check(redirect["paths"] == ["/v1/chat/completions"], redirect)
        check([r[3] for r in redirect["attempts"]] == ["unknown", "http_status"]
              and redirect["state"] == ("permanent_failed", 3), redirect)
        check(len({r[4] for r in redirect["attempts"]}) == 1, redirect)
    return dict(binary_sha256=binary_digest(binary), steps=results)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    with TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Receiver) as http:
        thread = Thread(target=http.serve_forever, daemon=True)
        thread.start()
        try:
            print(json.dumps(exercise(parser.parse_args().binary.resolve(strict=True), Path(tmp), http), indent=2))
        finally:
            http.shutdown()
            thread.join()
