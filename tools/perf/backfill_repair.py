"""Compare two release CLIs on identical historical publish-skipped repairs."""
import argparse
from contextlib import closing
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import sqlite3
import statistics
import subprocess
import tempfile

from cli_measure import measure

ROOT = Path(__file__).resolve().parents[2]
ENV = {"PATH": os.defpath, "LC_ALL": "C"}
ARGS = ["-o", "json", "-C", "ai", "backfill", "--target", "ai", "--repair-publish-skipped"]


def seed(path, rows, skipped):
    with closing(sqlite3.connect(path)) as db, db:
        db.executescript("""
            PRAGMA foreign_keys = ON;
            INSERT INTO rule_versions(id,kind,version_tag,description,payload_sha256,status)
            VALUES(101,'config','fixture','c','c','superseded'),(102,'extractor','fixture','e','e','superseded'),
                  (103,'prompt','fixture','p','p','active'),(104,'ai_output_schema','v1','v1','v1','active');
            INSERT INTO feed_sources(id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
            VALUES(1,'ai','bench','Bench','https://bench.test/feed','rss',101);
        """)
        db.execute("""WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i < ?)
            INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,discovered_at,state)
            SELECT i,1,'uid'||i,'https://bench.test/'||i,'link'||i,'Title','2026-01-01T00:00:00Z','persisted'
            FROM seq""", (rows,))
        db.execute("""INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,
                        extractor_version,content_quality,origin_feed_entry_id,state)
            SELECT id,'body'||id,normalized_link,title_raw,'Article body','readability',102,'high',id,
                   CASE WHEN id<=? THEN 'publish_skipped' ELSE 'published' END
            FROM feed_entries""", (skipped,))
        db.executescript("""
            UPDATE feed_entries SET article_id=id;
            INSERT INTO article_ai_results(article_id,prompt_version,output_schema_version,model_id,state,
                                           keep_decision,importance_score)
            SELECT id,103,104,'fixture','succeeded',1,
                   CASE id % 4 WHEN 0 THEN 30 WHEN 1 THEN 29 WHEN 2 THEN NULL ELSE 88 END
            FROM articles;
        """)


def verify(path, receipt, rows, skipped):
    summary = receipt["summary"]
    repair = summary["publish_skipped_repair"]
    expected = {"category": "ai", "min_importance_score": 30, "examined": skipped,
                "to_ready_for_publish": skipped // 2, "to_ai_done": skipped // 2}
    if (receipt["status"] != "success" or receipt["errors"] or repair != expected
            or summary["ai_tasks_inserted"] or summary["new_prompt_version_id"] is not None):
        raise ValueError(receipt)
    with closing(sqlite3.connect(path)) as db:
        mismatch = db.execute("""SELECT id,state FROM articles WHERE state <> CASE
            WHEN id > ? THEN 'published' WHEN id % 4 IN (0,3) THEN 'ready_for_publish'
            ELSE 'ai_done' END LIMIT 1""", (skipped,)).fetchone()
        count = db.execute("""SELECT COUNT(*) FROM articles a JOIN article_ai_results r ON a.id=r.article_id
            WHERE r.state='succeeded' AND r.model_id='fixture'""").fetchone()[0]
        if mismatch or count != rows or db.execute("SELECT COUNT(*) FROM article_ai_results").fetchone()[0] != rows:
            raise ValueError((mismatch, count))
    return expected


def compare(cwd, binaries, rows, skipped, repeat):
    template = cwd / "seed.db"
    db = cwd / "data/rss-ai-news.db"
    subprocess.run([binaries["baseline"], "--db-path", template, "migrate", "run"],
                   cwd=cwd, env=ENV, capture_output=True, check=True)
    seed(template, rows, skipped)
    runs = {label: [] for label in binaries}
    for i in range(repeat + 1):
        for label in (list(binaries) if i % 2 else list(reversed(binaries))):
            if any(db.parent.glob(db.name + "-*")):
                raise RuntimeError("previous run left SQLite sidecars")
            shutil.copyfile(template, db)
            receipt, sample = measure([binaries[label], *ARGS], cwd, ENV, platform.system(), cpu_times=True)
            verified = verify(db, receipt, rows, skipped)
            if i:
                runs[label].append(sample)
    template.unlink()
    return {"rows": rows, "verified": verified, "samples": runs,
            "medians": {label: {key: statistics.median(row[key] for row in samples) for key in samples[0]}
                        for label, samples in runs.items()}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--rows", type=int, default=40000)
    parser.add_argument("--repeat", type=int, default=7)
    args = parser.parse_args()
    if args.rows < 40 or args.rows % 4 or args.repeat < 1:
        parser.error("rows must be a multiple of four >= 40, repeat must be positive")
    binaries = {label: getattr(args, label).resolve(strict=True) for label in ("baseline", "candidate")}
    report = {"platform": platform.platform(), "args": ARGS, "measurement": "per-process wait4, one warmup each",
              "sha256": {label: hashlib.sha256(path.read_bytes()).hexdigest() for label, path in binaries.items()}}
    with tempfile.TemporaryDirectory() as tmp:
        cwd = Path(tmp)
        (cwd / "configs/categories").mkdir(parents=True)
        (cwd / "data").mkdir()
        shutil.copyfile(ROOT / "configs/app.toml.example", cwd / "configs/app.toml")
        shutil.copyfile(ROOT / "tools/acceptance/fixtures/offline-category.toml", cwd / "configs/categories/ai.toml")
        report["results"] = [compare(cwd, binaries, args.rows, n, args.repeat) for n in (40, args.rows)]
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
