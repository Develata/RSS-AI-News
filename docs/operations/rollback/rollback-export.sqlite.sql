-- Rollback step 3 (docs/operations/troubleshooting.md, rollback checklist).
-- Run on the UPGRADED SQLite database (writers stopped) before restoring the
-- backup, from an empty directory that keeps the output:
--   sqlite3 -readonly -bail /path/to/data/rss-ai-news.db < rollback-export.sqlite.sql
-- Writes rollback-list.txt (one line per record, for people),
-- rollback-data.sql (read by rollback-mark.sqlite.sql) and the file
-- disposition rollback-files.txt / rollback-files.sh. Reads the v0.11 schema.
.bail on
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
       e.local_pending_rename, e.unverified_write_path, e.unverified_write_blob_shas,
       e.unverified_write_authorized_at,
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
-- R4 (DR-R9-4): every record with a pending rename (a local store that
-- committed and has not renamed its temp file into place), in any state, and
-- the newest other local commit at the same path, over ALL records. The
-- newest commit's temp file goes into place; an older one is superseded and
-- its temp file is removed, as the newer version's maintenance would do.
-- rollback-files.sh does that; run it where the paths resolve: inside the
-- scheduler container (working directory /app, the same mounts).
CREATE TEMP VIEW rollback_pending_renames AS
SELECT p.id, p.category_key, p.report_date, p.state, p.local_path, p.local_pending_rename,
       p.local_stored_at,
       (SELECT n.id FROM publish_records n
        WHERE n.id <> p.id AND n.local_path = p.local_path AND n.local_stored_at IS NOT NULL
          AND (julianday(n.local_stored_at) > julianday(p.local_stored_at)
               OR (julianday(n.local_stored_at) = julianday(p.local_stored_at) AND n.id > p.id))
        ORDER BY julianday(n.local_stored_at) DESC, n.id DESC LIMIT 1) AS superseded_by
FROM publish_records p
WHERE p.local_pending_rename IS NOT NULL;
.output rollback-files.txt
.headers on
SELECT id, category_key, report_date, state, local_path, local_pending_rename, local_stored_at,
       superseded_by,
       CASE WHEN superseded_by IS NULL THEN 'move into place' ELSE 'remove: superseded' END AS action
FROM rollback_pending_renames
ORDER BY id;
.output rollback-files.sh
.headers off
SELECT '# rollback file disposition (DR-R9-4): run inside the scheduler container, working directory /app';
SELECT CASE WHEN superseded_by IS NULL
         THEN 'if [ -e ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' ]; then mv -f -- ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' ' || '''' || replace(local_path, '''', '''\''''') || ''''
              || '; else echo missing: ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || '; fi'
         ELSE 'rm -f -- ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' # record ' || id || ' superseded by record ' || superseded_by
       END
FROM rollback_pending_renames
ORDER BY id;
.output stdout
