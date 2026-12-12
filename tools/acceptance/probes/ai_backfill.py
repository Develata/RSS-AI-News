"""Verify pinned backfill inputs using a disposable SQLite DB and a loopback model."""
import argparse
from collections import deque
from contextlib import closing
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import sqlite3
import subprocess
from tempfile import TemporaryDirectory
from threading import Thread

ROOT = Path(__file__).resolve().parents[3]
A1 = "a1:{category_key}/{title}/{body_text}"
A2 = "a2:{category_key}/{title}/{body_text}"
A3 = "a3:{category_key}/{title}/{body_text}"
B = "b1:{category_key}/{title}/{body_text}"
SYSTEM = "你是新闻分析助手。严格返回 JSON 格式，不要添加 markdown 围栏或额外说明。"
FIXTURE_KEY = "probe-credential-sentinel"


def check(condition, detail):
    if not condition:
        raise ValueError(detail)


def digest(text):
    return sha256(text.encode()).hexdigest()


def binary_digest(binary):
    checksum = sha256()
    with binary.open("rb") as source:
        for chunk in iter(lambda: source.read(1 << 20), b""):
            checksum.update(chunk)
    return checksum.hexdigest()


class Provider(BaseHTTPRequestHandler):
    def do_POST(self):
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        status = self.server.schedule.popleft() if self.server.schedule else 500
        self.server.requests.append(dict(path=self.path, status=status, body=json.loads(raw),
                                         request_sha256=sha256(raw).hexdigest()))
        answer = {"summary": "Fixture summary", "importance_score": 88, "tags": [], "keep_decision": True}
        data = ({"choices": [{"message": {"content": json.dumps(answer)}}]}
                if status == 200 else {"error": {"message": "fixture error"}})
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def configure(cwd, key, template, model, *, fallback=(), effort="omit", threshold=30):
    (cwd / f"configs/categories/{key}.toml").write_text(f'''schema_version = "1"
[category]
key = "{key}"
display_name = "{key}"
priority = 10
[category.ai_override]
model = "{model}"
fallback_models = {json.dumps(fallback)}
reasoning_effort = "{effort}"
prompt_template = "{template}"
[category.publish_override]
min_importance_score = {threshold}
[[sources]]
key = "sample"
display_name = "Sample"
feed_url = "https://example.test/{key}"
feed_kind = "rss"
priority = 1
enabled = true
''', encoding="utf-8")


def seed(db):
    db.executescript("""
        PRAGMA foreign_keys = ON;
        INSERT INTO rule_versions(id,kind,version_tag,payload_sha256,description,status)
        VALUES (101,'config','fixture','fixture','fixture','superseded'),
               (102,'extractor','fixture','fixture','fixture','superseded');
    """)
    for i, key in enumerate(("alpha", "beta"), 1):
        db.execute("""INSERT INTO feed_sources(id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
                      VALUES (?,?,'sample','Sample',?,'rss',101)""", (i, key, f"https://example.test/{key}"))
        db.execute("""INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,
                      discovered_at,state) VALUES (?,?,?,?,?,?,'2026-10-12T00:00:00Z','persisted')""",
                   (i, i, key, f"https://example.test/{key}/1", key, key))
        db.execute("""INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,
                      extractor_version,content_quality,origin_feed_entry_id)
                      VALUES (?,?,?,?,?,'readability',102,'high',?)""",
                   (i, key, f"https://example.test/{key}/1", f"Title-{i}", f"正文-{i}", i))
        db.execute("UPDATE feed_entries SET article_id=? WHERE id=?", (i, i))
    db.commit()


def snapshot(db):
    return [dict(row) for row in db.execute("""
        SELECT a.id AS article, a.state AS article_state, r.id AS task, r.state, r.model_id,
               r.effective_model_id, r.attempt_count, r.lease_owner, r.lease_expires_at, r.started_at,
               r.prompt_version, r.output_schema_version, r.importance_score, r.keep_decision,
               v.version_tag, v.payload_sha256, v.status AS rule_status, r.summary
        FROM articles a LEFT JOIN article_ai_results r ON r.article_id=a.id
        LEFT JOIN rule_versions v ON v.id=r.prompt_version ORDER BY a.id,r.id
    """)]


def attempts(db):
    return [dict(row) for row in db.execute("""
        SELECT ai_result_id, attempt_count, model_index, model_id, request_sha256,
               outcome, min_importance_score
        FROM ai_backfill_attempts ORDER BY ai_result_id, attempt_count, model_index
    """)]


def input_evidence(db):
    evidence = []
    for row in db.execute("""
        SELECT r.id AS task, r.input_origin, r.input_block_reason, r.input_json, r.input_sha256,
               d.definition_json, d.definition_sha256
        FROM article_ai_results r LEFT JOIN ai_backfill_definitions d ON r.prompt_version=d.prompt_version
        ORDER BY r.id
    """):
        item = dict(row)
        for key in ("input", "definition"):
            raw = item.pop(key + "_json")
            if item["input_origin"] == "pinned":
                check(raw and FIXTURE_KEY not in raw and digest(raw) == item[key + "_sha256"], item)
                if key == "input":
                    source = json.loads(raw)
                    check(source["definition_sha256"] == item["definition_sha256"], item)
                    item["request_hashes"] = source["requests"]
            else:
                check(raw is None and item[key + "_sha256"] is None, item)
        evidence.append(item)
    return evidence


def verify_request(request, model, prompt, *, effort=None):
    expected = dict(model=model, messages=[dict(role="system", content=SYSTEM),
                                           dict(role="user", content=prompt)],
                    max_tokens=4096, temperature=0.25)
    if effort:
        expected["reasoning_effort"] = effort
    check(request["body"] == expected, (request, expected))


def verify_round(rows, requests, original, count, threshold):
    check(len(rows) == len(requests) == len(original["request_hashes"]) == 2, (rows, requests))
    for index, model in enumerate(("alpha-model", "a-spare")):
        row, request = rows[index], requests[index]
        verify_request(request, model, "a1:alpha/Title-1/正文-1", effort="low")
        check(row["ai_result_id"] == original["task"] and row["attempt_count"] == count
              and row["model_index"] == index and row["model_id"] == model, row)
        check(original["request_hashes"][index] == row["request_sha256"] == request["request_sha256"],
              (original, row, request))
        check(row["min_importance_score"] == threshold, row)
        check(row["outcome"] and (row["outcome"] == "succeeded") == (request["status"] == 200), row)


def probe(binary, cwd, url, transact):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    app = (ROOT / "configs/app.toml.example").read_text(encoding="utf-8")
    app = app.replace('model = "gpt-4o-mini"', 'model = "global"').replace("temperature = 0.3", "temperature = 0.25")
    app_file = cwd / "configs/app.toml"
    app_file.write_text(app, encoding="utf-8")
    configure(cwd, "alpha", A1, "alpha-model", fallback=["a-spare"], effort="low")
    configure(cwd, "beta", B, "beta-model")
    env = {"PATH": os.defpath, "OPENAI_API_KEY": FIXTURE_KEY, "OPENAI_BASE_URL": url}
    steps = []

    def invoke(args, statuses=(), expected_exit=0):
        def run():
            p = subprocess.run([binary, "-o", "json", *args], env=env, cwd=cwd,
                               timeout=45, text=True, capture_output=True)
            check(p.returncode == expected_exit, (args, p.returncode, p.stdout, p.stderr))
            return json.loads(p.stdout)
        result, requests = transact(run, statuses)
        if expected_exit:
            check(result["status"] in ("error", "fail") and result["errors"], result)
        else:
            check(result["status"] == "success" and not result["errors"], result)
        check([req["status"] for req in requests] == list(statuses), requests)
        check(all(req["path"] == "/v1/chat/completions" for req in requests), requests)
        steps.append(dict(argv=args, exit=expected_exit, receipt=result, requests=requests))
        return result["summary"]

    invoke(["migrate", "run"])
    with closing(sqlite3.connect(cwd / "data/rss-ai-news.db")) as db:
        db.row_factory = sqlite3.Row
        seed(db)
        def observe(args, statuses=(), expected_exit=0):
            result = invoke(args, statuses, expected_exit)
            rows = snapshot(db)
            steps[-1]["db"] = rows
            return result, rows

        enqueue = ["-C", "alpha", "backfill", "--target", "ai", "--prompt-version-tag", "experiment"]
        run_a = ["-C", "alpha", "ai-run", "--batch-size", "1"]
        first, (a, b) = observe(enqueue)
        check(first["ai_tasks_inserted"] == 1 and a["model_id"] == first["model_id"] == "alpha-model",
              ("expected alpha-model", first, a))
        check(a["prompt_version"] == first["new_prompt_version_id"] and a["payload_sha256"] == digest(A1), a)
        check(a["rule_status"] == "pending" and a["version_tag"] == first["new_prompt_version_tag"] == "experiment", a)
        check(a["article_state"] == "ai_pending" and a["state"] == "pending" and a["attempt_count"] == 0, a)
        check(b["task"] is None and b["article_state"] == "persisted", b)
        original = input_evidence(db)
        check(len(original) == 1 and original[0]["input_origin"] == "pinned", original)
        steps[-1]["inputs"] = original
        check(not attempts(db), "unexpected attempts during enqueue")
        conflict, rows = observe(enqueue)
        check(conflict["ai_tasks_inserted"] == 0 and conflict["ai_tasks_conflict"] == 1, conflict)
        check(conflict["new_prompt_version_id"] == a["prompt_version"] and rows == [a, b], rows)

        # Each definition change must be rejected on its own, even with an unchanged template hash.
        original_task = db.execute("SELECT * FROM article_ai_results").fetchall()
        prompts = "SELECT * FROM rule_versions WHERE kind='prompt' ORDER BY id"
        original_rules = db.execute(prompts).fetchall()
        for template, args in [(A1, [*enqueue, "--model", "manual"]), (A2, enqueue)]:
            configure(cwd, "alpha", template, "alpha-model", fallback=["a-spare"], effort="low")
            _, rows = observe(args, expected_exit=1)
            errors = steps[-1]["receipt"]["errors"]
            check(any("--prompt-version-tag" in error["message"] for error in errors), errors)
            check(rows == [a, b] and db.execute("SELECT * FROM article_ai_results").fetchall() == original_task, rows)
            check(db.execute(prompts).fetchall() == original_rules, "rejected enqueue modified prompt versions")
            check(input_evidence(db) == original, "rejected enqueue modified pinned input")
            check(not attempts(db), "attempts written after rejected enqueue")

        # Change the live configuration and source article before either CLI process starts.
        app_file.write_text(app.replace("max_tokens = 4096", "max_tokens = 128")
                           .replace("temperature = 0.25", "temperature = 0.75"), encoding="utf-8")
        configure(cwd, "alpha", A2, "replacement", fallback=["replacement-spare"], effort="high", threshold=46)
        db.execute("UPDATE articles SET title='New title', body_text='已更正的正文' WHERE id=1")
        db.commit()
        failed, (pending, untouched) = observe(run_a, [503, 503])
        check(failed["process_claimed"] == failed["process_retryable_failed"] == 1
              and failed["process_succeeded"] == 0, failed)
        check(pending == dict(a, attempt_count=1, started_at=pending["started_at"]) and untouched == b, pending)
        first_round = attempts(db)
        steps[-1]["attempts"] = first_round
        verify_round(first_round, steps[-1]["requests"], original[0], 1, 46)

        configure(cwd, "alpha", A3, "new-model", fallback=[], effort="omit", threshold=63)
        retry, (done, untouched) = observe(run_a, [503, 200])
        check(retry["process_claimed"] == retry["process_succeeded"] == 1 and retry["process_retryable_failed"] == 0
              and untouched == b, retry)
        check(done == dict(a, attempt_count=2, started_at=done["started_at"], state="succeeded",
                           effective_model_id="a-spare", article_state="ready_for_publish",
                           importance_score=88, keep_decision=1, summary="Fixture summary"), done)
        history = attempts(db)
        steps[-1]["attempts"] = history
        check(history[:2] == first_round, history)
        verify_round(history[2:], steps[-1]["requests"], original[0], 2, 63)
        repeat, rows = observe(run_a)
        check(repeat["process_claimed"] == 0 and rows == [done, b] and attempts(db) == history, rows)
        check(input_evidence(db) == original, "retry modified pinned input")

        app_file.write_text(app, encoding="utf-8")
        beta, (unchanged, other) = observe(["-C", "beta", "ai-run", "--batch-size", "1"], [200])
        check(beta["process_succeeded"] == beta["process_claimed"] == beta["task_gen_inserted"] == 1
              and unchanged == done, beta)
        verify_request(steps[-1]["requests"][0], "beta-model", "b1:beta/Title-2/正文-2")
        check(other["prompt_version"] != a["prompt_version"] and other["version_tag"] == "default"
              and other["payload_sha256"] == "0" and other["rule_status"] == "active", other)
        check(other["model_id"] == other["effective_model_id"] == "beta-model" and other["state"] == "succeeded"
              and other["article_state"] == "ready_for_publish" and other["summary"] == "Fixture summary"
              and other["attempt_count"] == 1 and other["lease_owner"] is None
              and other["lease_expires_at"] is None and attempts(db) == history, other)

        # Only legacy columns are available on this pending task. A digest cannot reconstruct the input.
        db.execute("""INSERT INTO rule_versions(kind,version_tag,description,payload_sha256,status)
                      VALUES ('prompt','legacy','historical hash only',?,'pending')""", (digest("unavailable"),))
        db.execute("""INSERT INTO article_ai_results(id,article_id,model_id,prompt_version,output_schema_version)
                      SELECT 71234,1,'legacy-model',id,? FROM rule_versions WHERE kind='prompt' AND version_tag='legacy'""",
                   (a["output_schema_version"],))
        db.commit()
        old = snapshot(db)[1]
        evidence = input_evidence(db)
        check([x["input_origin"] for x in evidence] == ["pinned", "live", "legacy"], evidence)
        check(old["state"] == "pending" and old["attempt_count"] == 0 and old["started_at"] is None
              and old["lease_owner"] is None and old["lease_expires_at"] is None, old)
        for index in range(2):
            blocked, rows = observe(run_a, expected_exit=1)
            errors = steps[-1]["receipt"]["errors"]
            check(any("ai_input_blocked" in error["kind"] and str(old["task"]) in error["message"]
                      and "--prompt-version-tag" in error["message"] for error in errors), errors)
            check(blocked["process_input_blocked"] == 1
                  and blocked["process_claimed"] == blocked["process_succeeded"] == 0
                  and blocked["process_retryable_failed"] == blocked["process_permanent_failed"] == 0, blocked)
            check(rows == [done, old, other] and attempts(db) == history, rows)
            held = input_evidence(db)
            check(held[-1]["input_block_reason"] and held[:-1] == evidence[:-1], held)
            if index:
                check(held == evidence, held)
            evidence = held
            steps[-1]["inputs"] = held

        # Rebuilding with a new label creates a separate pending task. The old task stays blocked.
        manual, (unchanged, legacy, new, other_after) = observe([*enqueue[:-1], "new-experiment", "--model", "manual"])
        check(manual["ai_tasks_inserted"] == 1 and manual["model_id"] == new["model_id"] == "manual", manual)
        check(new["prompt_version"] == manual["new_prompt_version_id"] and new["version_tag"] == "new-experiment"
              and new["payload_sha256"] == digest(A3) and new["rule_status"] == new["state"] == "pending"
              and new["attempt_count"] == 0 and new["article_state"] == "ready_for_publish", new)
        check(unchanged == done and legacy == old and other_after == other and attempts(db) == history, legacy)
        steps[-1]["attempts"] = history
        inputs = input_evidence(db)
        check(inputs[:-1] == evidence and inputs[-1]["input_origin"] == "pinned", inputs)
        steps[-1]["inputs"] = inputs
        return dict(binary_sha256=binary_digest(binary),
                    templates={key: digest(t) for key, t in dict(a1=A1, a2=A2, a3=A3, b1=B).items()},
                    beta_uses_alpha_rule=(other["prompt_version"] == a["prompt_version"]), steps=steps)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Provider) as server:
        server.requests = []
        server.schedule = deque()
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        def transact(run, statuses):
            start = len(server.requests)
            server.schedule.extend(statuses)
            result = run()
            check(not server.schedule, "missing provider calls")
            return result, server.requests[start:]
        try:
            data = probe(args.binary.resolve(strict=True), Path(tmp), f"http://127.0.0.1:{server.server_port}", transact)
            print(json.dumps(dict(transport="HTTP loopback", **data), indent=2, ensure_ascii=False))
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    main()
