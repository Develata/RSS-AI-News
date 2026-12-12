"""Compare two 0014 release binaries on fresh and repeated AI backfill, without HTTP."""
import argparse
from contextlib import closing
from hashlib import sha256
import json
from pathlib import Path
import platform
import shutil
from sqlite3 import connect
from statistics import median
import subprocess
from tempfile import TemporaryDirectory

from backfill_repair import ENV, ROOT, seed
from cli_measure import measure

CONFIG = dict(ENV, OPENAI_BASE_URL="http://127.0.0.1:1")
ARGS = ["-o", "json", "-C", "ai", "backfill", "--target", "ai", "--model", "bench",
        "--batch-size", "50", "--prompt-version-tag", "bench-v1"]


def evidence(path, n):
    with closing(connect(path)) as db:
        versions = db.execute("""SELECT v.id,v.status,v.payload_sha256,d.definition_sha256,d.definition_json
            FROM rule_versions v JOIN ai_backfill_definitions d ON v.id=d.prompt_version""").fetchall()
        if len(versions) != 1 or versions[0][1] != "pending" or sha256(versions[0][4].encode()).hexdigest() != versions[0][3]:
            raise ValueError("unexpected version")
        signature = sha256(json.dumps(versions).encode())
        count = 0
        for row in db.execute("""SELECT a.id,a.state,r.id,r.prompt_version,r.output_schema_version,r.model_id,
                r.state,r.input_origin,r.attempt_count,r.input_sha256,r.input_json
            FROM articles a JOIN article_ai_results r ON r.article_id=a.id WHERE r.prompt_version=?
            ORDER BY a.id""", (versions[0][0],)):
            count += 1
            if (row[0] != count or row[1] != "published" or row[5:9] != ("bench", "pending", "pinned", 0)
                    or row[9] != sha256(row[10].encode()).hexdigest()):
                raise ValueError("wrong task or evidence")
            signature.update(json.dumps(row[:-1]).encode())
        if (count != n or db.execute("SELECT count(*) FROM article_ai_results").fetchone()[0] != 2*n
                or db.execute("SELECT count(*) FROM ai_backfill_attempts").fetchone()[0]):
            raise ValueError("task or attempt count")
        logical = db.execute("""SELECT SUM(length(CAST(input_json AS BLOB))) FROM article_ai_results""").fetchone()[0]
        return {"tasks": count, "definition_and_input_bytes": logical + len(versions[0][4].encode()),
                "evidence_sha256": signature.hexdigest()}


def run(cwd, binaries, n, repeat):
    db = cwd / "data/rss-ai-news.db"
    fresh, queued = cwd / "fresh.db", cwd / "queued.db"
    subprocess.run([binaries["before"], "--db-path", fresh, "migrate", "run"], env=CONFIG, cwd=cwd,
                   capture_output=True, check=True)
    seed(fresh, n, 0)
    with closing(connect(fresh)) as sql, sql:
        sql.execute("UPDATE articles SET body_text=?", ("中文AB" * 1024,))
    results = {}
    reference = None
    for label, template in (("enqueue", fresh), ("repeat", queued)):
        samples = {key: [] for key in binaries}
        for i in range(repeat + 1):
            for key in (list(binaries) if i % 2 == 0 else list(reversed(binaries))):
                if any(db.parent.glob(db.name + "-*")):
                    raise ValueError("unexpected SQLite sidecars")
                shutil.copyfile(template, db)
                output, timing = measure([binaries[key], *ARGS], cwd, CONFIG, platform.system(), cpu_times=True)
                s = output["summary"]
                inserted = n if label == "enqueue" else 0
                if (output["status"] != "success" or output["errors"] or s["articles_scanned"] != n
                        or s["ai_tasks_inserted"] != inserted or s["ai_tasks_conflict"] != n - inserted):
                    raise ValueError(output)
                actual = evidence(db, n)
                if reference is None:
                    reference = actual
                    shutil.copyfile(db, queued)
                if actual != reference:
                    raise ValueError((actual, reference))
                if i:
                    samples[key].append(timing)
        results[label] = {"samples": samples, "medians": {
            key: {name: median(x[name] for x in seq) for name in seq[0]} for key, seq in samples.items()}}
    return dict(reference=reference, results=results, fresh_db_bytes=fresh.stat().st_size,
                queued_db_bytes=queued.stat().st_size)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--rows", type=int, default=1000)
    parser.add_argument("--repeat", type=int, default=7)
    args = parser.parse_args()
    if args.rows < 1 or args.repeat < 1:
        parser.error("rows and repeat must be positive")
    binaries = {k: getattr(args, k).resolve(strict=True) for k in ("before", "after")}
    with TemporaryDirectory() as tmp:
        cwd = Path(tmp)
        (cwd / "data").mkdir()
        (cwd / "configs/categories").mkdir(parents=True)
        shutil.copyfile(ROOT / "configs/app.toml.example", cwd / "configs/app.toml")
        shutil.copyfile(ROOT / "tools/acceptance/fixtures/offline-category.toml", cwd / "configs/categories/ai.toml")
        print(json.dumps(dict(platform=platform.platform(), args=ARGS, body="中文AB × 1024, 4096 chars",
                              warmup=1, measure="alternating order, per-child wait4",
                              binary_sha256={k: sha256(p.read_bytes()).hexdigest() for k,p in binaries.items()},
                              **run(cwd, binaries, args.rows, args.repeat)), indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
