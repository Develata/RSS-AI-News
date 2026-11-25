-- Rollback step 3 (docs/operations/troubleshooting.md, rollback checklist).
-- Run on the UPGRADED PostgreSQL database (writers stopped) before restoring
-- the backup, from the directory that keeps the output:
--   psql "<upgraded database URL>" -X -v ON_ERROR_STOP=1 -f rollback-export.pg.sql
-- Writes rollback-list.txt (one line per record, for people),
-- rollback-data.sql (read by rollback-mark.pg.sql) and the file disposition
-- rollback-files.txt / rollback-files.sh where psql runs.
-- Reads the v0.11 schema.
-- Every record the newer version published since the upgrade (with one day
-- of margin before the first migration the upgrade applied; a record
-- published shortly before the upgrade is exported too, which the mark step
-- turns into a no-op), plus every record whose remote write is unresolved
-- (its report may be on GitHub). Only a temporary view is created.
CREATE TEMP VIEW rollback_exported AS
SELECT r.*,
       CASE WHEN r.state IN ('published_local', 'published_remote')
            THEN 'published' ELSE 'unresolved' END AS export_kind
FROM publish_records r,
     (SELECT MIN(installed_on) - interval '1 day' AS since
      FROM _sqlx_migrations WHERE version >= 8) u
WHERE (r.state IN ('published_local', 'published_remote') AND r.updated_at >= u.since)
   OR r.last_error_kind = 'remote_write_unverified'
   OR r.unverified_write_blob_shas IS NOT NULL;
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
          AND (n.local_stored_at > p.local_stored_at
               OR (n.local_stored_at = p.local_stored_at AND n.id > p.id))
        ORDER BY n.local_stored_at DESC, n.id DESC LIMIT 1) AS superseded_by
FROM publish_records p
WHERE p.local_pending_rename IS NOT NULL;
\pset footer off
\o rollback-list.txt
SELECT e.id, e.export_kind, e.category_key, e.report_date, e.state,
       e.remote_target, e.commit_sha, e.remote_published_at, e.local_path, e.local_stored_at,
       e.local_pending_rename, e.unverified_write_path, e.unverified_write_blob_shas,
       e.unverified_write_authorized_at,
       (SELECT string_agg(i.article_id::text, ' ' ORDER BY i.position)
        FROM publish_items i WHERE i.publish_record_id = e.id) AS article_ids
FROM rollback_exported e
ORDER BY e.id;
\o rollback-data.sql
\pset tuples_only on
\pset format unaligned
SELECT format('INSERT INTO rollback_records VALUES (%s, %L, %L, %L, %L, %s, %s, %L);',
              e.id, e.idempotency_key, e.category_key, e.report_date, e.target_timezone,
              e.render_version, e.selection_policy_version, e.export_kind)
FROM rollback_exported e
UNION ALL
SELECT format('INSERT INTO rollback_articles VALUES (%s, %L, %L, %s);',
              a.id, a.content_hash, a.canonical_link, i.publish_record_id)
FROM rollback_exported e
JOIN publish_items i ON i.publish_record_id = e.id
JOIN articles a ON a.id = i.article_id;
\pset tuples_only off
\pset format aligned
\o rollback-files.txt
SELECT id, category_key, report_date, state, local_path, local_pending_rename, local_stored_at,
       superseded_by,
       CASE WHEN superseded_by IS NULL THEN 'move into place' ELSE 'remove: superseded' END AS action
FROM rollback_pending_renames
ORDER BY id;
\pset tuples_only on
\pset format unaligned
\o rollback-files.sh
SELECT '# rollback file disposition (DR-R9-4): run inside the scheduler container, working directory /app';
SELECT CASE WHEN superseded_by IS NULL
         THEN 'if [ -e ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' ]; then mv -f -- ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' ' || '''' || replace(local_path, '''', '''\''''') || ''''
              || '; else echo missing: ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || '; fi'
         ELSE 'rm -f -- ' || '''' || replace(local_pending_rename, '''', '''\''''') || '''' || ' # record ' || id || ' superseded by record ' || superseded_by
       END
FROM rollback_pending_renames
ORDER BY id;
\o
