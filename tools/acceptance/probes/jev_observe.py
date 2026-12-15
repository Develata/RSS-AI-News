"""Verify jev-observe.sql on a disposable SQLite DB. Pass the release CLI path."""
from contextlib import closing
from hashlib import sha256
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[3]
from ai_backfill import A1, binary_digest, check, configure, seed


def populate(db):
    seed(db)
    for i in range(1, 37):
        if i > 2:
            db.execute("""INSERT INTO articles(id,content_hash,canonical_link,title,body_text,
                extractor_strategy,extractor_version,content_quality,origin_feed_entry_id)
                VALUES (?,?,'url','fixture','body','readability',102,'high',1)""", (i, str(i)))
        state = "pending" if i == 32 else ("filtered" if i >= 15 else "succeeded")
        db.execute("""INSERT INTO article_ai_results(id,article_id,prompt_version,output_schema_version,
            model_id,state,keep_decision,importance_score,input_origin)
            VALUES (?,?,101,102,'llm',?,?,?,?)""",
            (i, i, state, None if i == 32 else int(i < 15), None if i == 32 else 100 - i,
             "pinned" if i == 33 else "live"))
        action = "llm" if i == 35 else ("gate" if i == 36 else "top_k")
        verdict = "skip" if i in (1, 11, 31, 32, 36) else "pass"
        reason = {1: "budget", 11: "missing", 31: "failed", 32: "rate_limited",
                  2: "missing_input", 3: "input_mismatch", 36: "uncertain"}.get(i, "in_quota")
        db.execute("""INSERT INTO screening_outcomes(article_id,category_key,source_key,route_name,
            action,workflow,mode,verdict,reason,policy_version,execution_key,rule_fingerprint,
            ai_result_id,created_at) VALUES (?,'alpha','sample','test',?,'jev_routed',?,?,?,
            'v1','jev:1',?,?,'2026-12-10T00:05:00Z')""",
            (i, action, "enforce" if i == 34 else "observe", verdict, reason, "a" * 64, i))

    # One article delivered twice. The failed and frozen reports cannot count.
    records = [("published_remote", 1), ("published_local", 1), ("failed", 11), ("snapshot_frozen", 31)]
    for i, (state, article) in enumerate(records, 1):
        db.execute("""INSERT INTO publish_records(id,idempotency_key,category_key,report_date,
            target_timezone,render_version,selection_policy_version,state)
            VALUES (?,?,'alpha','2026-12-11','UTC',101,102,?)""", (i, str(i), state))
        db.execute("""INSERT INTO publish_items(publish_record_id,position,article_id,frozen_title,
            frozen_summary,frozen_tags_json,frozen_canonical_link,frozen_source_display_name)
            VALUES (?,1,?,'fixture','summary','[]','url','fixture')""", (i, article))
    db.commit()


def run(cwd, binary):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    (cwd / "configs/app.toml").write_bytes((ROOT / "configs/app.toml.example").read_bytes())
    configure(cwd, "alpha", A1, "alpha-model")
    subprocess.run([binary, "-o", "json", "migrate", "run"], cwd=cwd, env={"PATH": os.defpath},
                   check=True, stdout=subprocess.PIPE, timeout=30)
    path = cwd / "data/rss-ai-news.db"
    with closing(sqlite3.connect(path)) as db:
        populate(db)
    sql = Path(__file__).with_name("jev-observe.sql").read_bytes()
    with closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        db.row_factory = sqlite3.Row
        rows = [dict(r) for r in db.execute(sql.decode())]
    check(len(rows) == 2, rows)
    gate, top = rows
    check(gate["action"] == "gate" and gate["observed_n"] == gate["skip_n"] == 1
          and gate["skip_kept_n"] == 0, gate)
    expected = dict(action="top_k", observed_n=32, unscored_n=1, skip_n=4, skip_unknown_n=1,
                    skip_kept_n=2, skip_delivered_n=1, top10_n=10, top10_pass_n=9, top30_n=30,
                    top30_pass_n=28, budget_n=1, missing_n=1, provider_error_n=2, invalid_n=2,
                    partial_history_n=32, model_unknown_n=0, below_quota_n=0)
    for k, v in expected.items():
        check(top[k] == v, (k, v, top))
    return dict(binary_sha256=binary_digest(binary), sql_sha256=sha256(sql).hexdigest(),
                scope="Synthetic SQLite fixture migrated by the release binary. No production data.",
                mode="ro", input_records=36, assertions="passed", rows=rows)


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        print(json.dumps(run(Path(tmp).resolve(), Path(sys.argv[1]).resolve(strict=True)), indent=2))
