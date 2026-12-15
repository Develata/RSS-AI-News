"""Compare opt-in Jev routing on the same synthetic articles using real loopback HTTP."""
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

from ai_backfill import ROOT, FIXTURE_KEY, binary_digest, check, configure

# Article -> (Jev keep probability, whether the reference LLM would keep it).
# 5 has no configured route. IDs 2 and 3 expose different false negatives.
BATCH = {1: (0.05, False), 2: (0.1, True), 3: (0.5, True), 4: (0.9, True), 5: (0.1, True)}
TOKENS = 17


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        status = 200
        if self.path == "/v1/systemone":
            article = int(request["state"]["title"].removeprefix("article-"))
            self.server.jev.append(article)
            status = self.server.jev_status
            data = {"model": "jev-1.14.0", "usage": {"input_tokens": TOKENS}, "answers": {
                "q_keep": {"type": "noul", "noul": BATCH[article][0]},
                "q_importance": {"type": "score", "score": 2, "confidence": 1,
                                 "probabilities": {"0": 0, "1": 0, "2": 1, "3": 0, "4": 0}},
            }} if status == 200 else {"error": {"message": "fixture unavailable"}}
        elif self.path == "/v1/chat/completions":
            article = int(request["messages"][-1]["content"].split("/")[0].removeprefix("article-"))
            self.server.llm.append(article)
            answer = {"summary": f"result-{article}", "importance_score": 88, "tags": [],
                      "keep_decision": BATCH[article][1]}
            data = {"choices": [{"message": {"content": json.dumps(answer)}}]}
        else:
            self.send_error(404)
            return
        raw = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def populate(db):
    db.execute("""INSERT INTO rule_versions(id,kind,version_tag,payload_sha256,description,status)
                  VALUES (101,'config','fixture','fixture','fixture','superseded'),
                         (102,'extractor','fixture','fixture','fixture','superseded')""")
    for source, key in enumerate(("sample", "direct"), 1):
        db.execute("""INSERT INTO feed_sources(id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
                      VALUES (?,'alpha',?,'Source',?,'rss',101)""", (source, key, f"https://example.test/{key}"))
    for i in BATCH:
        url = f"https://example.test/items/{i}"
        title = f"article-{i}"
        db.execute("""INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,
                      discovered_at,state) VALUES (?,?,?,?,?,?,CURRENT_TIMESTAMP,'persisted')""",
                   (i, 2 if i == 5 else 1, str(i), url, str(i), title))
        db.execute("""INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,
                      extractor_version,content_quality,origin_feed_entry_id)
                      VALUES (?,?,?,?,'fixture','readability',102,'high',?)""", (i, str(i), url, title, i))
        db.execute("UPDATE feed_entries SET article_id=? WHERE id=?", (i, i))
    db.commit()


def run(binary, cwd, server, name, expected, *, mode=None, dispatch=False, status=200, approval=False,
        top_k=False, backlog=()):
    server.jev, server.llm, server.jev_status = [], [], status
    url = f"http://127.0.0.1:{server.server_port}"
    env = {"PATH": os.defpath, "OPENAI_API_KEY": FIXTURE_KEY, "OPENAI_BASE_URL": url}
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    app = (ROOT / "configs/app.toml.example").read_text(encoding="utf-8")
    (cwd / "configs/app.toml").write_text(app + f"""
[decision]
enabled = true
provider = "jev"
model = "jev-latest"
base_url = "{url}"
api_key_env = "OPENAI_API_KEY"
max_state_chars = 2000
""", encoding="utf-8")
    configure(cwd, "alpha", "{title}/{body_text}", "fixture-model")
    with (cwd / "configs/categories/alpha.toml").open("a", encoding="utf-8") as config:
        config.write("""
[[sources]]
key = "direct"
display_name = "Direct"
feed_url = "https://example.test/direct"
feed_kind = "rss"
priority = 2
enabled = true
[[category.decision.questions]]
id = "q_keep"
type = "noul"
instructions = "Keep?"
[[category.decision.questions]]
id = "q_importance"
type = "score"
instructions = "Rate?"
levels = ["A", "B", "C", "D", "E"]
""")
        if mode:
            workflow = "jev_routed" if top_k else "jev_gate"
            config.write(f'[category.screening]\nworkflow = "{workflow}"\n')
            if mode != "default":
                config.write(f'mode = "{mode}"\n')
            if dispatch:
                config.write('on_unsure = "dispatch"\n')
            if name == "combined":
                config.write('jev_max_requests = 0\n')
            if approval:
                config.write('[category.screening.approval]\npolicy_version = "' + "a" * 64 + '"\n')
            config.write('[[category.screening.routes]]\nname = "sample"\nsources = ["sample"]\n')
            config.write('action = "top_k"\nk = 1\n' if top_k else 'action = "gate"\n')

    def invoke(*args):
        p = subprocess.run([binary, "-o", "json", "-C", "alpha", *args], env=env, cwd=cwd,
                           timeout=40, text=True, capture_output=True)
        check(p.returncode == 0, (name, args, p.returncode, p.stdout, p.stderr))
        data = json.loads(p.stdout)
        check(data["status"] == "success" and not data["errors"], data)
        return data["summary"]

    invoke("migrate", "run")
    with closing(sqlite3.connect(cwd / "data/rss-ai-news.db")) as db:
        populate(db)
        if backlog:
            db.executemany("UPDATE feed_entries SET discovered_at='2001-01-01T00:00:00Z' WHERE id=?",
                           [(i,) for i in backlog])
            db.commit()
        shadow = name in ("shadow", "changed_inputs")
        if shadow:
            invoke("decision-run")
            check(sorted(server.jev) == list(BATCH) and not server.llm, (name, server.jev))
            check(db.execute("SELECT COUNT(*) FROM articles WHERE state='persisted'").fetchone() == (5,), name)
            check(db.execute("SELECT COUNT(*) FROM screening_outcomes").fetchone() == (0,), name)
            check(db.execute("SELECT COUNT(*) FROM article_ai_results").fetchone() == (0,), name)
        if name == "changed_inputs":
            db.execute("UPDATE decision_results SET state_sha256=NULL WHERE article_id=1")
            db.execute("UPDATE articles SET body_text='revised' WHERE id=2")
            db.commit()
        args = ("ai-run", "--batch-size", "5")
        summary = invoke(*args)
        outcomes = db.execute("""SELECT article_id, mode, verdict, reason, ai_result_id IS NOT NULL
                                 FROM screening_outcomes ORDER BY article_id""").fetchall()
        check(sorted(server.llm) == expected, (name, server.llm, server.jev, summary, outcomes))
        check(summary["process_claimed"] == len(expected) and
              summary.get("task_gen_screened_out", 0) == len(BATCH) - len(expected), (name, summary))
        if mode:
            check(len(outcomes) == 5 and outcomes[-1][2:] == ("pass", "route_llm", 1), outcomes)
            check([row[0] for row in outcomes if row[-1]] == expected, outcomes)
            if name == "combined":
                # All four are missing evidence, unapproved AND subject to k=1.
                # No single reason can express those overlapping populations.
                sql = Path(__file__).with_name("jev-observe.sql").read_text().strip().rstrip(";")
                report = db.execute("SELECT observed_n, skip_n, budget_n, approval_drift_n FROM (" + sql + ")").fetchall()
                check(report == [(4, 3, 4, 4)], report)
                check(db.execute("""SELECT count(*) FROM screening_outcomes
                      WHERE evidence_reason='budget' AND approval_status='not_approved_policy'
                      AND quota_status='below_quota'""").fetchone() == (3,), outcomes)
            elif top_k:
                winner = 3 if 4 in backlog and 3 not in backlog else 4
                reasons = ["in_quota" if i == winner else "below_quota" for i in range(1, 5)]
                check([r[3] for r in outcomes[:4]] == reasons, (name, outcomes))
                check(all(r[1] == mode for r in outcomes), outcomes)
            elif name == "changed_inputs":
                check([r[3] for r in outcomes[:4]] == ["missing_input", "input_mismatch", "uncertain", "valuable"],
                      outcomes)
            elif approval:
                check(all(r[1] == "observe" and r[3] == "not_approved_policy" for r in outcomes[:4]), outcomes)
            elif mode == "default":
                check(all(r[1] == "observe" for r in outcomes), outcomes)
                check([r[0] for r in outcomes if r[2] == "skip"] == [1, 2, 3], outcomes)
            elif status == 200:
                check([r[3] for r in outcomes[:4]] == ["rejectable", "rejectable", "uncertain", "valuable"],
                      outcomes)
            else:
                reason = "rate_limited" if status == 429 else "failed"
                check(all(r[3] == reason for r in outcomes[:4]), outcomes)
            if name == "combined":
                check(not server.jev, server.jev)
            elif shadow:
                check(sorted(server.jev) == list(BATCH), server.jev)
            elif status in (401, 429, 503):
                check(len(server.jev) == 1 and 5 not in server.jev, server.jev)
            else:
                check(sorted(server.jev) == [1, 2, 3, 4], (name, server.jev))
        else:
            check(not outcomes and sorted(server.jev) == (list(BATCH) if shadow else []), (outcomes, server.jev))
        tokens, leased = db.execute("""SELECT COALESCE(SUM(input_tokens),0), COUNT(lease_owner)
                                      FROM decision_results""").fetchone()
        check(tokens == (TOKENS * len(server.jev) if status == 200 else 0) and leased == 0, (tokens, leased))
        calls = (list(server.llm), list(server.jev))
        check(invoke(*args)["process_claimed"] == 0 and calls == (server.llm, server.jev), name)
        invoke("publish", "--local-only")
        delivered = [r[0] for r in db.execute("""SELECT i.article_id FROM publish_items i
            JOIN publish_records p ON p.id=i.publish_record_id WHERE p.state='published_local' ORDER BY 1""")]
        check(delivered == [i for i in expected if BATCH[i][1] and i not in backlog], (name, delivered))
        return dict(case=name, llm_ids=sorted(server.llm), jev_ids=sorted(server.jev), jev_http=status if server.jev else None,
                    jev_reported_input_tokens=tokens if status == 200 else None, delivered=delivered, screening=outcomes)


def compare(binary):
    with HTTPServer(("127.0.0.1", 0), Provider) as server:
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            rows = []
            for name, expected, options in [
                ("decision_only", list(BATCH), {}),
                ("shadow", list(BATCH), {}),
                ("observe", list(BATCH), dict(mode="default")),
                ("enforce", [4, 5], dict(mode="enforce")),
                ("dispatch", [3, 4, 5], dict(mode="enforce", dispatch=True)),
                ("approval_drift", list(BATCH), dict(mode="enforce", approval=True)),
                ("combined", list(BATCH), dict(mode="enforce", approval=True, top_k=True, dispatch=True)),
                ("unauthorized", [5], dict(mode="enforce", status=401)),
                ("rate_limited", [5], dict(mode="enforce", status=429)),
                ("unavailable", [5], dict(mode="enforce", status=503)),
                ("unavailable_dispatch", list(BATCH), dict(mode="enforce", status=503, dispatch=True)),
                ("changed_inputs", list(BATCH), dict(mode="enforce", dispatch=True)),
            ]:
                with TemporaryDirectory() as tmp:
                    row = run(binary, Path(tmp), server, name, expected, **options)
                    rows.append(row)
                    row["llm_saved"] = len(rows[0]["llm_ids"]) - len(row["llm_ids"])
                    row["missed_vs_baseline"] = sorted(set(rows[0]["delivered"]) - set(row["delivered"]))
            ranking = []
            for name, mode, backlog, expected in [
                ("all_fresh", "enforce", (), [4, 5]),
                ("one_backlog", "enforce", (5,), [4, 5]),
                ("two_sides", "enforce", (4, 5), [3, 5]),
                ("observe_quota", "observe", (), list(BATCH)),
            ]:
                with TemporaryDirectory() as tmp:
                    ranking.append(run(binary, Path(tmp), server, name, expected, mode=mode,
                                       top_k=True, backlog=backlog))
            return dict(synthetic=True, binary_sha256=binary_digest(binary), cases=rows, top_k=ranking)
        finally:
            server.shutdown()
            thread.join()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    print(json.dumps(compare(parser.parse_args().binary.resolve(strict=True)), indent=2))
