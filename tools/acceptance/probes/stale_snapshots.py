"""Check independent 100-record limits using the unmodified release CLI."""
from contextlib import closing
from datetime import datetime, timedelta, timezone
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
from tempfile import TemporaryDirectory

ROOT = Path(__file__).resolve().parents[3]
from ai_backfill import A1, binary_digest, check, configure, seed


def probe(binary, cwd):
    (cwd / "configs/categories").mkdir(parents=True)
    (cwd / "data").mkdir()
    app = (ROOT / "configs/app.toml.example").read_text()
    (cwd / "configs/app.toml").write_text(app.replace("[publish]\n", "[publish]\nstale_snapshot_hours=72\n"))
    for key in ("alpha", "beta"):
        configure(cwd, key, A1, "fixture")

    def invoke(*args):
        p = subprocess.run([binary, "-o", "json", *args], cwd=cwd, check=True,
                           env={"PATH": os.defpath}, capture_output=True, timeout=30)
        result = json.loads(p.stdout)
        check(result["status"] == "success", result)
        return result["summary"]

    invoke("migrate", "run")
    db_path = cwd / "data/rss-ai-news.db"
    with closing(sqlite3.connect(db_path)) as db:
        seed(db)
        # Late IDs have the oldest report date. One protected record in each category.
        for offset, name in [(0, "alpha"), (1000, "beta")]:
            db.executemany("""INSERT INTO publish_records(id,idempotency_key,category_key,
                report_date,target_timezone,render_version,selection_policy_version,state,
                snapshot_frozen_at,updated_at) VALUES (?,?,?,?,'Asia/Shanghai',101,102,?,
                '2001-01-01T00:00:00Z','2001-01-02T00:00:00Z')""",
                [(offset + i, f"{name}-{i}", name, "2001-01-01" if i > 100 else "2001-01-02",
                  "stored_local" if i == 104 else "snapshot_frozen") for i in range(1, 105)])
        db.commit()
    runs = []
    done = set()
    for args, expected in [
        (["-C", "alpha"], set(range(1, 98)) | {101, 102, 103}),
        ([], {98, 99, 100} | set(range(1001, 1098)) | {1101, 1102, 1103}),
        ([], {1098, 1099, 1100}),
        ([], set()),
    ]:
        ids = invoke(*args, "publish-maintenance").get("retired_snapshot_ids", [])
        check(len(ids) == len(expected) and set(ids) == expected and not done.intersection(ids), ids)
        done.update(ids)
        with closing(sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)) as db:
            retired = db.execute("SELECT id FROM publish_records WHERE state='failed' AND last_error_kind='stale_snapshot'")
            check({row[0] for row in retired} == done, "receipt and storage differ")
            protected = db.execute("SELECT id FROM publish_records WHERE state='stored_local' ORDER BY id")
            check(protected.fetchall() == [(104,), (1104,)], "local delivery changed")
            check(db.execute("SELECT COUNT(*) FROM publish_records").fetchone() == (208,), "lost history")
        runs.append(dict(args=[*args, "publish-maintenance"], retired=len(ids),
                         total_retired=len(done), retained=208))
    # Pick a zone where today differs from UTC, at least one hour from
    # local midnight. Both rows are idle. Only the previous local day can retire.
    now = datetime.now(timezone.utc)
    zone, offset = ("Etc/GMT+12", -12) if now.hour < 11 else ("Pacific/Kiritimati", 14)
    today = (now + timedelta(hours=offset)).date()
    check(today != now.date(), today)
    config = cwd / "configs/app.toml"
    config.write_text(config.read_text().replace('target_timezone = "Asia/Shanghai"', f'target_timezone = "{zone}"'))
    with closing(sqlite3.connect(db_path)) as db:
        db.executemany("""INSERT INTO publish_records(id,idempotency_key,category_key,
            report_date,target_timezone,render_version,selection_policy_version,state,
            snapshot_frozen_at,updated_at) VALUES (?,?,'alpha',?,?,101,102,'snapshot_frozen',
            '2001-01-01T00:00:00Z','2001-01-02T00:00:00Z')""",
            [(2001 + i, f"zone-{i}", (today - timedelta(days=i)).isoformat(), zone) for i in (0, 1)])
        db.commit()
    for expected in ([2002], []):
        ids = invoke("-C", "alpha", "publish-maintenance").get("retired_snapshot_ids", [])
        check(ids == expected, (zone, ids))
    with closing(sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)) as db:
        states = db.execute("SELECT state FROM publish_records WHERE id>=2001 ORDER BY id").fetchall()
        check(states == [("snapshot_frozen",), ("failed",)], states)
    return dict(scope="Synthetic SQLite, real CLI", binary_sha256=binary_digest(binary), runs=runs,
                calendar=dict(zone=zone, today=str(today), utc=str(now.date()), states=states))


if __name__ == "__main__":
    with TemporaryDirectory() as tmp:
        print(json.dumps(probe(Path(sys.argv[1]).resolve(strict=True), Path(tmp).resolve()), indent=2))
