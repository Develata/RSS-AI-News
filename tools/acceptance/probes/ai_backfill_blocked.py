"""Release CLI: detect route drift and damaged backfill evidence before a model call."""
import argparse
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
from tempfile import TemporaryDirectory

from ai_backfill import A1, B, FIXTURE_KEY, ROOT, binary_digest, check, configure, digest, seed


def probe(binary, cwd):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    (cwd / "configs/app.toml").write_bytes((ROOT / "configs/app.toml.example").read_bytes())
    configure(cwd, "alpha", A1, "alpha-model")
    configure(cwd, "beta", B, "beta-model")
    endpoint = "http://127.0.0.1:1/original"
    steps = []

    def invoke(args, expected, url=endpoint):
        env = dict(PATH=os.defpath, OPENAI_BASE_URL=url)
        if "ai-run" in args:
            env["OPENAI_API_KEY"] = FIXTURE_KEY
        output = subprocess.run([binary, "-o", "json", *args], cwd=cwd, env=env,
                                capture_output=True, timeout=30, text=True)
        check(output.returncode == expected, (args, output.returncode))
        receipt = json.loads(output.stdout)
        expected_status = "success" if expected == 0 else ("fail" if "ai-run" in args else "error")
        check(receipt["status"] == expected_status, receipt["status"])
        for value in (A1, "正文-1", "mutated-private-title", FIXTURE_KEY):
            check(value not in output.stdout + output.stderr, "private input leaked into CLI diagnostics")
        steps.append(dict(args=args, exit=expected, receipt=receipt))
        return receipt

    invoke(["migrate", "run"], 0)
    with closing(sqlite3.connect(cwd / "data/rss-ai-news.db")) as db:
        seed(db)
        enqueue = ["-C", "alpha", "backfill", "--target", "ai", "--prompt-version-tag", "pinned"]
        s = invoke(enqueue, 0)["summary"]
        check((s["model_id"], s["ai_tasks_inserted"]) == ("alpha-model", 1), s)
        task, raw, sha = db.execute("SELECT id,input_json,input_sha256 FROM article_ai_results").fetchone()
        check(digest(raw) == sha, "initial snapshot")
        definition = db.execute("SELECT definition_json FROM ai_backfill_definitions").fetchone()[0]
        check(endpoint not in definition and FIXTURE_KEY not in definition, "routing material was persisted")

        def blocked(case, reason, url=endpoint):
            result = invoke(["-C", "alpha", "ai-run", "--batch-size", "1"], 1, url)
            s = result["summary"]
            check(s["process_input_blocked"] == 1 and s["process_claimed"] == s["process_succeeded"] == 0, s)
            err, = result["errors"]
            check(err["kind"] == "ai_input_blocked" and str(task) in err["message"]
                  and "alpha" in err["message"] and reason in err["message"]
                  and "--prompt-version-tag" in err["message"], err)
            state = db.execute("""SELECT state,attempt_count,started_at,lease_owner,lease_expires_at
                FROM article_ai_results WHERE id=?""", (task,)).fetchone()
            check(state == ("pending", 0, None, None, None), state)
            check(not db.execute("SELECT 1 FROM ai_backfill_attempts").fetchone(), "unexpected attempt")
            check(db.execute("SELECT id,state FROM articles ORDER BY id").fetchall()
                  == [(1, "ai_pending"), (2, "persisted")], "unexpected article mutation")
            steps[-1].update(case=case, task=task, state=state, attempts=0)

        blocked("endpoint", "地址", "http://127.0.0.1:1/changed")
        # Even a partial restoration of just the live columns cannot erase the
        # experiment identity supplied by the version. Check claim and restart.
        db.execute("""UPDATE article_ai_results SET input_origin='live',input_json=NULL,
                      input_sha256=NULL,input_block_reason=NULL""")
        db.commit()
        blocked("lost-origin", "缺少原始回填输入")
        blocked("lost-origin-restart", "缺少原始回填输入")
        db.execute("UPDATE article_ai_results SET input_origin='pinned'")
        # A new outer checksum alone must not authorize different rendered bytes.
        tampered = json.dumps(dict(json.loads(raw), title="mutated-private-title"), ensure_ascii=False)
        db.execute("UPDATE article_ai_results SET input_json=?,input_sha256=?", (tampered, digest(tampered)))
        db.commit()
        blocked("rendered-message", "请求正文")
        blocked("restart", "请求正文")
        db.execute("UPDATE article_ai_results SET input_json=?,input_sha256=?", (raw, sha))
        db.execute("UPDATE ai_backfill_definitions SET definition_json='{}'")
        db.commit()
        blocked("definition", "校验失败")
        original = db.execute("SELECT * FROM article_ai_results").fetchall()
        err = invoke(enqueue, 1)["errors"][0]
        check("--prompt-version-tag" in err["message"], err)
        check(db.execute("SELECT * FROM article_ai_results").fetchall() == original, "silent input repair")
        check(db.execute("SELECT definition_json FROM ai_backfill_definitions").fetchall() == [("{}",)],
              "silent definition repair")
    return dict(binary_sha256=binary_digest(binary), steps=steps)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    with TemporaryDirectory() as tmp:
        print(json.dumps(probe(parser.parse_args().binary.resolve(strict=True), Path(tmp)),
                         indent=2, ensure_ascii=False))
