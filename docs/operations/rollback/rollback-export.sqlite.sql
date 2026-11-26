-- Rollback step 3 (docs/operations/troubleshooting.md, rollback checklist).
-- Run on the UPGRADED SQLite database (writers stopped, `publish-maintenance`
-- exited 0) before restoring the backup, from an empty directory that keeps
-- the output:
--   sqlite3 -readonly -bail /path/to/data/rss-ai-news.db < rollback-export.sqlite.sql
-- The database is in WAL mode. When its -wal/-shm files are absent (a writer
-- that exited cleanly removes them), sqlite3 creates them even under
-- -readonly, so the data directory must be writable by whoever runs this
-- (the Linux host's root or the directory's owner). The Apple build of
-- /usr/bin/sqlite3 on macOS cannot open such a database read-only
-- ("unable to open database file (14)"); run this on the Linux host.
-- Writes rollback-list.txt (one line per record, for people) and
-- rollback-data.sql (read by rollback-mark.sqlite.sql). Reads the v0.11 schema.
.bail on
-- DR-R10-1 (Develata's F2): the restored v0.10.4 database has no
-- local_pending_rename column, so a local report still in its temp file
-- would be lost to the rollback. `rss-ai-news publish-maintenance` (upgraded
-- image, every writer stopped, one publish lease waited) renames them with
-- the runtime's own final mode, fsync and content check. The export refuses
-- while any record still has a pending rename, whatever its state or
-- local_path: it lists them, then the CHECK fails and `-bail` stops the
-- script before any output file is written.
SELECT 'pending local rename: record ' || id || ' ' || state || ' '
       || COALESCE(local_path, '(no local_path)') || ' ' || local_pending_rename
FROM publish_records WHERE local_pending_rename IS NOT NULL ORDER BY id;
CREATE TEMP TABLE rollback_guard (
    pending_local_renames INTEGER
        CONSTRAINT run_publish_maintenance_until_it_exits_0 CHECK (pending_local_renames = 0));
INSERT INTO rollback_guard
SELECT COUNT(*) FROM publish_records WHERE local_pending_rename IS NOT NULL;
-- Every record the newer version published since the upgrade (with one day
-- of margin before the first migration the upgrade applied; a record
-- published shortly before the upgrade is exported too, which the mark step
-- turns into a no-op), plus every record whose remote write is unresolved
-- (its report may be on GitHub).
CREATE TEMP VIEW rollback_exported AS
SELECT r.*,
       CASE WHEN r.state IN ('published_local', 'published_remote')
            THEN 'published' ELSE 'unresolved' END AS export_kind
FROM publish_records r,
     (SELECT datetime(MIN(installed_on), '-1 day') AS since
      FROM _sqlx_migrations WHERE version >= 8) u
WHERE (r.state IN ('published_local', 'published_remote')
       AND datetime(r.updated_at) >= u.since)
   OR r.last_error_kind = 'remote_write_unverified'
   OR r.unverified_write_blob_shas IS NOT NULL;
.output rollback-list.txt
.headers on
.mode list
SELECT e.id, e.export_kind, e.category_key, e.report_date, e.state,
       e.remote_target, e.commit_sha, e.remote_published_at, e.local_path, e.local_stored_at,
       e.unverified_write_path, e.unverified_write_blob_shas, e.unverified_write_authorized_at,
       (SELECT group_concat(i.article_id, ' ')
        FROM (SELECT article_id FROM publish_items
              WHERE publish_record_id = e.id ORDER BY position) i) AS article_ids
FROM rollback_exported e
ORDER BY e.id;
.output rollback-data.sql
.headers off
SELECT 'INSERT INTO rollback_records VALUES (' || e.id || ', ' || quote(e.idempotency_key)
       || ', ' || quote(e.category_key) || ', ' || quote(e.report_date) || ', '
       || quote(e.target_timezone) || ', ' || e.render_version || ', '
       || e.selection_policy_version || ', ' || quote(e.export_kind) || ');'
FROM rollback_exported e
UNION ALL
SELECT 'INSERT INTO rollback_articles VALUES (' || a.id || ', ' || quote(a.content_hash)
       || ', ' || quote(a.canonical_link) || ', ' || i.publish_record_id || ');'
FROM rollback_exported e
JOIN publish_items i ON i.publish_record_id = e.id
JOIN articles a ON a.id = i.article_id;
.output stdout
