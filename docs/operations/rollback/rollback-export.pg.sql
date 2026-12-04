-- Rollback step 3 (docs/operations/troubleshooting.md, rollback checklist).
-- Run on the UPGRADED PostgreSQL database (writers stopped,
-- `publish-maintenance` exited 0) before restoring the backup, from the
-- directory that keeps the output:
--   psql "<upgraded database URL>" -X -v ON_ERROR_STOP=1 -f rollback-export.pg.sql
-- Writes rollback-list.txt (one line per record, for people) and
-- rollback-data.sql (read by rollback-mark.pg.sql) where psql runs.
-- Reads the v0.11 schema.
-- DR-R10-1 (Develata's F2): the restored v0.10.4 database has no
-- local_pending_rename column, so a local report still in its temp file
-- would be lost to the rollback. `rss-ai-news publish-maintenance` (upgraded
-- image, every writer stopped, one publish lease waited) renames them with
-- the runtime's own final mode, fsync and content check. The export refuses
-- while any record still has a pending rename, whatever its state or
-- local_path: the exception names them and ON_ERROR_STOP ends psql (exit 3)
-- before any output file is written.
DO $$
DECLARE
    pending text;
BEGIN
    SELECT string_agg('record ' || id || ' ' || state || ' '
                      || COALESCE(local_path, '(no local_path)') || ' ' || local_pending_rename,
                      '; ' ORDER BY id)
      INTO pending
      FROM publish_records WHERE local_pending_rename IS NOT NULL;
    IF pending IS NOT NULL THEN
        RAISE EXCEPTION 'rollback export refused: pending local renames remain (run publish-maintenance until it exits 0): %',
            pending;
    END IF;
END
$$;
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
\pset footer off
\o rollback-list.txt
SELECT e.id, e.export_kind, e.category_key, e.report_date, e.state,
       e.remote_target, e.commit_sha, e.remote_published_at, e.local_path, e.local_stored_at,
       e.unverified_write_path, e.unverified_write_blob_shas, e.unverified_write_authorized_at,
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
\o
