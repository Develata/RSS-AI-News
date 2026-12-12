"""Compare CLI CPU, wall time and peak RSS for repeated or fresh HTTP 200 feeds."""
import argparse
from contextlib import closing
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import platform
import sqlite3
import statistics
import subprocess
import tempfile
import threading
import tomllib

from cli_measure import measure

ROOT = Path(__file__).resolve().parents[2]
LINK = 'https://example.invalid/article'
INGEST = ['ingest', '--skip-fetch']


def feed(items):
    body = ''.join(f'<item><guid isPermaLink="false">{uid}</guid><link>{link}</link>'
                   '<title>News</title></item>' for uid, link in items)
    return ('<rss version="2.0"><channel><title>Fixture</title><link>https://example.invalid</link>'
            '<description>Audit RSS</description>' + body + '</channel></rss>').encode()


class Site(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        if self.path != '/feed':
            self.send_error(404)
            return
        payload = self.server.payload
        self.send_response(200)
        self.send_header('Content-Type', 'application/rss+xml; charset=utf-8')
        self.send_header('Content-Length', str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def expected_audit(count):
    """Independent compact JSON for this ASCII fixture, including the old envelope."""
    def compact(value):
        return json.dumps(value, separators=(',', ':'), sort_keys=True)

    link_hash = hashlib.sha256(LINK.encode()).hexdigest()
    links = [{'feed_entry_uid': f'repeat-{i}', 'link_hash': link_hash, 'normalized_link': LINK}
             for i in range(1, count, 2)]
    full = compact({'uid_dup': [{'feed_entry_uid': 'seed'}] * ((count + 1) // 2), 'link_dup': links})
    if len(full) <= 4096:
        return full, len(full)
    envelope = {'truncated': True, 'original_len': len(full), 'preview': ''}
    envelope['preview'] = full[:(4096 - len(compact(envelope))) // 2]
    return compact(envelope), len(full)


def verify_run(receipt, db, count, audit):
    summary = receipt['summary']
    inserted = count if audit is None else 0
    observed = [summary[k] for k in ('sources_succeeded', 'entries_inserted', 'entries_discovered')]
    if receipt['status'] != 'success' or observed != [1, inserted, count]:
        raise ValueError(f'unexpected CLI receipt: {receipt}')
    with closing(sqlite3.connect(db)) as conn:
        events = conn.execute("SELECT context_json FROM run_events WHERE event_kind='entry_dedup_skipped'").fetchall()
        if events != ([] if audit is None else [(audit,)]):
            raise ValueError(f'{count} entries: unexpected dedup audit events')
        rows = conn.execute('SELECT state, COUNT(*) FROM feed_entries GROUP BY state').fetchall()
        if rows != [('pending_fetch', 1 + inserted)]:
            raise ValueError(f'incorrect persisted entry count or state: {rows}')
        (totals,) = conn.execute("""SELECT context_json FROM run_events WHERE stage='ingest'
            AND event_kind='run_completed' ORDER BY id DESC LIMIT 1""").fetchone()
    counts = json.loads(totals)
    duplicates = count - inserted
    if (counts['entries_uid_dup'], counts['entries_link_dup']) != ((duplicates + 1) // 2, duplicates // 2):
        raise ValueError(f'{count} entries: incorrect UID/link totals: {totals}')


def write_app(root, feed_bytes):
    app = (ROOT / 'configs/app.toml.example').read_text()
    app = app.replace('[ai]\nenabled = true', '[ai]\nenabled = false')
    extractor = tomllib.loads(app)['extractor']
    limit = extractor.get('feed_max_body_bytes', extractor['max_body_bytes'])
    if feed_bytes > limit:
        slot = '# feed_max_body_bytes = 5_242_880'
        if app.count(slot) != 1:
            raise ValueError('expected the optional feed body limit in the app fixture')
        limit = feed_bytes
        app = app.replace(slot, f'feed_max_body_bytes = {limit}')
    (root / 'app.toml').write_text(app)
    return limit


def seed_database(binary, port, root, env, flags):
    (root / 'categories').mkdir()
    (root / 'data').mkdir()
    category = (ROOT / 'tools/acceptance/fixtures/offline-category.toml').read_text()
    (root / 'categories/ai.toml').write_text(category.replace('https://bench.test/feed',
                                                              f'http://127.0.0.1:{port}/feed'))
    write_app(root, 0)
    seed = root / 'seed.db'
    proc = subprocess.run([binary, *flags, seed, *INGEST], cwd=root, env=env, capture_output=True, check=True)
    if json.loads(proc.stdout)['summary']['entries_inserted'] != 1:
        raise ValueError('the seed feed must insert exactly one entry')
    return seed


def compare(workload, count, repeat, site, root, env, flags, seed, binaries):
    if workload == 'repeat':
        site.payload = feed(('seed', f'{LINK}/{i}') if i % 2 == 0 else (f'repeat-{i}', LINK) for i in range(count))
        audit, full_bytes = expected_audit(count)
    else:
        site.payload = feed((f'new-{i}', f'{LINK}/{i}') for i in range(count))
        audit, full_bytes = None, 0
    limit = write_app(root, len(site.payload))
    samples = {b: [] for b in binaries}
    for turn in range(repeat + 1):
        for binary in (list(binaries) if turn % 2 == 0 else reversed(binaries)):
            with tempfile.TemporaryDirectory(dir=root) as dbdir:
                db = Path(dbdir) / 'run.db'
                with closing(sqlite3.connect(seed)) as src, closing(sqlite3.connect(db)) as dst:
                    src.backup(dst)
                receipt, sample = measure([binary, *flags, str(db), *INGEST], root, env,
                                          platform.system(), cpu_times=True)
                verify_run(receipt, db, count, audit)
                if turn:
                    samples[binary].append(sample)
    return {
        'workload': workload, 'entries': count, 'duplicates': count if audit is not None else 0,
        'feed_bytes': len(site.payload), 'feed_limit_bytes': limit,
        'original_event_bytes': full_bytes,
        'event_bytes': len(audit) if audit else 0,
        'event_sha256': hashlib.sha256(audit.encode()).hexdigest() if audit else None,
        'runs': [{'binary_sha256': binaries[b], 'samples': rows,
                  'medians': {k: statistics.median(row[k] for row in rows) for k in rows[0]}}
                 for b, rows in samples.items()],
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binaries', nargs='+', type=Path)
    parser.add_argument('--rows', nargs='+', type=int, default=[1000, 8000, 12000])
    parser.add_argument('--workload', nargs='+', choices=['repeat', 'fresh'], default=['repeat'])
    parser.add_argument('--repeat', type=int, default=3, choices=range(1, 21))
    args = parser.parse_args()
    if platform.system() not in ('Darwin', 'Linux') or any(n < 2 for n in args.rows):
        parser.error('requires macOS or Linux and at least two entries per response')
    binaries = {}
    for path in args.binaries:
        with path.open('rb') as binary:
            binaries[str(path.resolve())] = hashlib.file_digest(binary, 'sha256').hexdigest()
    env = {'PATH': os.defpath, 'LC_ALL': 'C', 'NO_PROXY': '127.0.0.1'}
    with tempfile.TemporaryDirectory(prefix='rss-ingest-dedup-') as work, \
            ThreadingHTTPServer(('127.0.0.1', 0), Site) as site:
        root = Path(work)
        site.payload = feed([('seed', LINK)])
        thread = threading.Thread(target=site.serve_forever, daemon=True)
        thread.start()
        try:
            flags = ['--config-dir', str(root), '--log-level', 'error', '-o', 'json', '--db-path']
            seed = seed_database(next(iter(binaries)), site.server_port, root, env, flags)
            results = [compare(workload, n, args.repeat, site, root, env, flags, seed, binaries)
                       for workload in args.workload for n in args.rows]
        finally:
            site.shutdown()
            thread.join()
    print(json.dumps({'platform': platform.platform(), 'warmups_per_binary': 1, 'results': results}, indent=2))


if __name__ == '__main__':
    main()
