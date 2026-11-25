-- Rollback steps 7 and 8 (docs/operations/troubleshooting.md, rollback
-- checklist). Run on the RESTORED PostgreSQL database before any old writer
-- starts, from the directory that holds rollback-data.sql, and once more after
-- the old version's first `ingest`; a second run changes nothing:
--   psql "<restored database URL>" -X -v ON_ERROR_STOP=1 -f rollback-mark.pg.sql
-- One transaction. Writes the v0.10.x schema (migrations 0001-0007).
\set QUIET on
\pset tuples_only on
\pset format unaligned
BEGIN;
CREATE TEMP TABLE rollback_records (
    id BIGINT NOT NULL, idempotency_key TEXT NOT NULL, category_key TEXT NOT NULL,
    report_date TEXT NOT NULL, target_timezone TEXT NOT NULL, render_version BIGINT NOT NULL,
    selection_policy_version BIGINT NOT NULL, export_kind TEXT NOT NULL) ON COMMIT DROP;
CREATE TEMP TABLE rollback_articles (
    article_id BIGINT NOT NULL, content_hash TEXT NOT NULL,
    canonical_link TEXT NOT NULL, publish_record_id BIGINT NOT NULL) ON COMMIT DROP;
\i rollback-data.sql
-- 1. The exported articles: the same row (same id and content) or the same
--    canonical link (an article the old version ingests again). Only states
--    that are not final are changed.
WITH marked AS (
    UPDATE articles
    SET state = 'published', updated_at = now()
    WHERE state IN ('persisted', 'ai_pending', 'ai_done', 'ready_for_publish', 'publish_skipped')
      AND (EXISTS (SELECT 1 FROM rollback_articles r
                   WHERE r.article_id = articles.id AND r.content_hash = articles.content_hash)
           OR canonical_link IN (SELECT canonical_link FROM rollback_articles))
    RETURNING 1)
SELECT 'articles marked published: ' || COUNT(*) FROM marked;
-- 2. The exported report dates are closed, so the old version neither
--    resends them nor builds a new report for them: (a) a record that is
--    still unfinished becomes `failed` when it has an exported key, or when
--    its snapshot holds an exported article (resending it would publish that
--    article twice); (b) a record the backup does not have is added as
--    `failed` under the same key, when its rule versions exist here (the old
--    version then computes that key too).
WITH closed AS (
    UPDATE publish_records
    SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
        last_error = 'rollback: published or possibly published by the newer version before the restore',
        last_error_kind = 'rolled_back_published',
        updated_at = now()
    WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
      AND (EXISTS (SELECT 1 FROM rollback_records r
                   WHERE r.idempotency_key = publish_records.idempotency_key)
           OR EXISTS (SELECT 1 FROM publish_items i
                      JOIN articles a ON a.id = i.article_id
                      JOIN rollback_articles r
                        ON r.article_id = a.id AND r.content_hash = a.content_hash
                      WHERE i.publish_record_id = publish_records.id))
    RETURNING 1)
SELECT 'records closed: ' || COUNT(*) FROM closed;
WITH added AS (
    INSERT INTO publish_records (idempotency_key, category_key, report_date, target_timezone,
                                 render_version, selection_policy_version, state, last_error,
                                 last_error_kind)
    SELECT r.idempotency_key, r.category_key, r.report_date, r.target_timezone,
           r.render_version, r.selection_policy_version, 'failed',
           'rollback: published or possibly published by the newer version before the restore',
           'rolled_back_published'
    FROM rollback_records r
    WHERE NOT EXISTS (SELECT 1 FROM publish_records p WHERE p.idempotency_key = r.idempotency_key)
      AND EXISTS (SELECT 1 FROM rule_versions v WHERE v.id = r.render_version AND v.kind = 'render')
      AND EXISTS (SELECT 1 FROM rule_versions v
                  WHERE v.id = r.selection_policy_version AND v.kind = 'selection_policy')
    RETURNING 1)
SELECT 'closing records added: ' || COUNT(*) FROM added;
-- 3. Still open: exported articles not in this database (first ingested
--    after the upgrade; run the script again after the old `ingest`) and
--    report dates without a closing record (their rule versions were made
--    by the newer version; the old version must not publish these dates).
SELECT 'article not in this database: ' || r.article_id || ' ' || r.canonical_link
FROM rollback_articles r
WHERE NOT EXISTS (SELECT 1 FROM articles a
                  WHERE (a.id = r.article_id AND a.content_hash = r.content_hash)
                     OR a.canonical_link = r.canonical_link);
SELECT 'report date not closed: ' || r.category_key || ' ' || r.report_date
       || ' (' || r.export_kind || ', record ' || r.id || ')'
FROM rollback_records r
WHERE NOT EXISTS (SELECT 1 FROM publish_records p
                  WHERE p.idempotency_key = r.idempotency_key
                    AND p.state IN ('failed', 'published_local', 'published_remote'));
COMMIT;
