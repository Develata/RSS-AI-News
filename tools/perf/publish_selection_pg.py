#!/usr/bin/env python3
"""Measure the production PostgreSQL queries in a disposable, isolated PG16 container."""

import hashlib
import json
import os
import secrets
import statistics
import subprocess
import time

from publish_selection import BASELINE, baseline_statement
from query_plans import ROOT, publish_ai_statement

PARAMS = "(30,'ai','2025-12-31T00:00:00Z','2026-01-02T00:00:00Z',30)"
SEED = """
INSERT INTO rule_versions(kind,version_tag,description,payload_sha256)
VALUES ('config','fixture','fixture','fixture');
INSERT INTO feed_sources(id,category_key,source_key,display_name,feed_url,feed_kind,config_version)
SELECT i,'ai','s'||i,'Feed','https://a.test','rss',1 FROM generate_series(1,10) i;
INSERT INTO feed_entries(id,source_id,feed_entry_uid,normalized_link,link_hash,title_raw,discovered_at,state)
SELECT i,1+i%10,'uid'||i,'https://a.test/'||i,'hash'||i,'title'||i,'2026-01-01T00:00:00Z','persisted'
FROM generate_series(1,10000) i;
INSERT INTO articles(id,content_hash,canonical_link,title,body_text,extractor_strategy,extractor_version,
                     content_quality,origin_feed_entry_id,state)
SELECT i,'hash'||i,'https://a.test/'||i,'title'||i,'body','r',1,'high',i,'persisted'
FROM generate_series(1,10000) i;
INSERT INTO article_ai_results(id,article_id,prompt_version,output_schema_version,model_id,state,
                               importance_score,keep_decision)
SELECT i,i,1,1,'fixture','succeeded',80,1 FROM generate_series(1,10000) i;
"""


def summarize_plan(node):
    summary = [{"node": node["Node Type"], "index": node.get("Index Name"),
                "rows": node["Actual Rows"], "loops": node["Actual Loops"]}]
    for child in node.get("Plans", []):
        summary.extend(summarize_plan(child))
    return summary


def measure(sql, queries, ready):
    sql(f"UPDATE articles SET state='ready_for_publish' WHERE id > {10000 - ready}; ANALYZE;")
    times = {name: [] for name in queries}
    plans = {}
    expected = None
    for repeat in range(10):
        for name in (queries if repeat % 2 == 0 else reversed(queries)):
            prep = "PREPARE selection AS " + queries[name] + "; "
            execute = "EXECUTE selection" + PARAMS
            if repeat == 0:
                rows = sql(prep + execute).splitlines()
                assert len(rows) == 30
                if expected is None:
                    expected = rows
                assert rows == expected
            explain = sql(prep + "EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON) " + execute)
            measured = json.loads(explain)[0]
            if repeat >= 2:
                times[name].append(measured["Execution Time"])
            if name not in plans:
                plans[name] = summarize_plan(measured["Plan"])
    return {"ready_articles": ready, "equal_rows": len(expected),
            "median_ms": {k: round(statistics.median(v), 3) for k, v in times.items()},
            "samples_ms": times, "plans": plans}


def main():
    name = "rss-publish-perf-" + secrets.token_hex(5)
    subprocess.run(["docker", "run", "--rm", "-d", "--network", "none", "--name", name,
                    "-e", "POSTGRES_PASSWORD", "postgres:16-alpine"],
                   env=dict(os.environ, POSTGRES_PASSWORD=secrets.token_urlsafe(24)),
                   check=True, stdout=subprocess.DEVNULL)

    def sql(statement):
        result = subprocess.run(["docker", "exec", "-i", name, "psql", "-qAtX", "-U", "postgres",
                                 "-v", "ON_ERROR_STOP=1"], input=statement, text=True,
                                stdout=subprocess.PIPE, check=True)
        return result.stdout.strip()

    try:
        for _ in range(120):
            ready = subprocess.run(["docker", "exec", name, "pg_isready", "-h", "127.0.0.1",
                                    "-U", "postgres"], capture_output=True)
            if ready.returncode == 0:
                break
            time.sleep(.25)
        else:
            raise RuntimeError("PostgreSQL did not become ready within 30 seconds")
        for migration in sorted((ROOT / "migrations/postgres").glob("*.up.sql")):
            sql(migration.read_text())
        sql(SEED)
        queries = {"baseline": baseline_statement(), "candidate": publish_ai_statement("pg")}
        print(json.dumps({
            "baseline_commit": BASELINE, "postgres": sql("SHOW server_version"),
            "sql_sha256": {k: hashlib.sha256(v.encode()).hexdigest() for k, v in queries.items()},
            "articles": 10000, "ai_results": 10000, "sources": 10, "scope": "one category",
            "results": [measure(sql, queries, count) for count in (30, 10000)],
        }, indent=2))
    finally:
        subprocess.run(["docker", "stop", name], check=True, stdout=subprocess.DEVNULL)


if __name__ == "__main__":
    main()
