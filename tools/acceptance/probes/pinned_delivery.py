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


# Mutate the task after the primary response and before fallback admission.
# The journal-only case changes between claims instead.
FAULTS = {
    "input": "UPDATE article_ai_results SET input_json='{}'",
    "definition": "UPDATE ai_backfill_definitions SET definition_sha256='damaged'",
    "model": "UPDATE article_ai_results SET model_id='different'",
    "lease": "UPDATE article_ai_results SET lease_expires_at='2001-01-01T00:00:00Z'",
    "journal_only": """DELETE FROM ai_backfill_definitions;
        UPDATE article_ai_results SET input_origin='live',input_json=NULL,input_sha256=NULL""",
}


class Receiver(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.received.append(request["model"])
        self.server.paths.append(self.path)
        if self.server.redirect and self.path == "/v1/chat/completions":
            self.send_response(307)
            self.send_header("Location", "/another-route")
            self.end_headers()
            return
        answer = dict(importance_score=90, keep_decision=True, summary="OK", tags=[])
        raw = json.dumps({"choices": [{"message": {"content": json.dumps(answer)}}]}).encode()
        self.send_response(503 if self.server.reject_once and len(self.server.paths) == 1 else 200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def exercise(binary, cwd, server, fault=None):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    (cwd / "configs/app.toml").write_bytes((ROOT / "configs/app.toml.example").read_bytes())
    fallback = ["spare"] if fault and fault != "journal_only" else []
    configure(cwd, "alpha", A1, "alpha-model", fallback=fallback)
    configure(cwd, "beta", B, "beta-model")
    url = f"http://127.0.0.1:{server.server_port}"
    server.paths, server.received, server.redirect, server.reject_once = [], [], False, bool(fault)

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
                                state=state, lease_lost=receipt["summary"]["process_lease_lost"],
                                errors=[e["kind"] for e in receipt["errors"]]))
            return results[-1]

        if fault:
            if fault == "journal_only":
                first = step("primary_failed", *run)
                db.executescript(FAULTS[fault])
                for label in ("reclaim", "review_hold"):
                    row = step(label, *run)
                    check(row["errors"] == ["ai_input_blocked"] and row["state"] == ("pending", 1)
                          and row["attempts"] == first["attempts"] and not row["paths"], row)
            else:
                change = ("UPDATE article_ai_results SET lease_expires_at="
                          "strftime('%Y-%m-%dT%H:%M:%fZ','now','+5 seconds')"
                          if fault == "short_lease" else FAULTS[fault])
                db.executescript(f"""CREATE TRIGGER drift AFTER UPDATE ON ai_backfill_attempts
                                     WHEN NEW.model_index=0 BEGIN {change}; END;""")
                row = step(fault, *run)
                check(row["state"] == ("running", 1), row)
                if fault in ("lease", "short_lease"):
                    check(row["lease_lost"] == 1 and not row["errors"], row)
                else:
                    check(row["exit"] == 1 and row["errors"] == ["ai_release_failed"], row)
            check(server.received == ["alpha-model"], (fault, server.received))
            expected = [(1, 0, "alpha-model", "http_status")]
            if fault == "short_lease":
                expected.append((1, 1, "spare", "not_sent"))
            check([a[:4] for a in row["attempts"]] == expected, row)
            return dict(received=server.received, steps=results)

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
            binary = parser.parse_args().binary.resolve(strict=True)
            report = exercise(binary, Path(tmp), http)
            report["faults"] = {key: exercise(binary, Path(tmp) / key, http, key)
                                for key in (*FAULTS, "short_lease")}
            print(json.dumps(report, indent=2))
        finally:
            http.shutdown()
            thread.join()
