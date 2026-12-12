#!/usr/bin/env python3
"""Compare the pre-fix and current publish queries on identical in-memory rows."""

import json
import re
import sqlite3
import statistics
import subprocess
import time

from query_plans import ROOT, publish_ai_statement, seed_fixture

BASELINE = "a8113e87848057f244c4bd408e30173b05add0b3"


def compare(db, ready, queries):
    db.execute("UPDATE articles SET state = 'ready_for_publish' WHERE id > ?", (10000 - ready,))
    db.execute("ANALYZE")
    samples = {name: [] for name, _, _ in queries}
    expected = None
    for repeat in range(10):
        # Alternate order; two warm-ups and eight measured runs per query.
        for name, sql, bounds in (queries if repeat % 2 == 0 else reversed(queries)):
            params = dict(zip("12345", (30, "ai", *bounds, 30), strict=True))
            start = time.perf_counter_ns()
            rows = db.execute(sql, params).fetchall()
            elapsed = (time.perf_counter_ns() - start) / 1_000_000
            if expected is None:
                assert len(rows) == 30
                expected = rows
            assert rows == expected
            if repeat >= 2:
                samples[name].append(elapsed)
    return {"ready_articles": ready, "returned": len(expected),
            "samples_ms": {name: [round(ms, 3) for ms in times]
                           for name, times in samples.items()},
            "median_ms": {name: round(statistics.median(times), 3)
                          for name, times in samples.items()}}


def baseline_statement():
    old = subprocess.check_output(
        ["git", "show", f"{BASELINE}:crates/storage/src/repo/publish_item.rs"],
        cwd=ROOT, text=True,
    )
    return re.search(r'const SELECT_AI_PATH_CANDIDATES_SQL: &str = r#"(.*?)"#;', old, re.S)[1]


def main():
    queries = [
        ("baseline", baseline_statement(), ("2025-12-31T00:00:00Z", "2026-01-02T00:00:00Z")),
        ("candidate", publish_ai_statement("sqlite"), ("2025-12-31T00:00:00", "2026-01-02T00:00:00.000000000")),
    ]
    db = sqlite3.connect(":memory:")
    try:
        seed_fixture(db)
        db.execute("UPDATE article_ai_results SET state='succeeded', keep_decision=1, importance_score=80")
        results = [compare(db, ready, queries) for ready in (30, 10000)]
        print(json.dumps({"baseline": BASELINE, "sqlite": sqlite3.sqlite_version,
                          "articles": 10000, "results": results}, indent=2))
    finally:
        db.close()


if __name__ == "__main__":
    main()
