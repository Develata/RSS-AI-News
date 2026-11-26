-- Rollback steps 7 and 8 (docs/operations/troubleshooting.md, rollback
-- checklist). Run on the RESTORED PostgreSQL database before any old writer
-- starts, from the directory that holds rollback-data.sql, and once more after
-- the old version's first `ingest`; a second run changes nothing:
--   psql "<restored database URL>" -X -v ON_ERROR_STOP=1 -f rollback-mark.pg.sql
-- One transaction. Writes the v0.10.4 schema (migrations 0001-0007), the only rollback target.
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
-- R1 (DR-R9-1): the keys to close for each exported (category, date). The
-- exported key, and the key v0.10.4's plain `publish` / `publish-all` would
-- use: `<category>-<date>-v<render>` with the ACTIVE render rule (v0.10.4
-- `PublishFlow::build_idempotency_key`, `active_rule_or_register`), whatever
-- render the exported record had (an old `--force` record has its own,
-- pending rule).
CREATE TEMP TABLE rollback_keys ON COMMIT DROP AS
SELECT idempotency_key, category_key, report_date, target_timezone, render_version,
       selection_policy_version, export_kind, id AS record_id, 'exported' AS key_kind
FROM rollback_records;
INSERT INTO rollback_keys
SELECT r.category_key || '-' || r.report_date || '-v' || ar.id, r.category_key, r.report_date,
       r.target_timezone, ar.id, asp.id, r.export_kind, r.id, 'active'
FROM rollback_records r
JOIN rule_versions ar ON ar.kind = 'render' AND ar.status = 'active'
JOIN rule_versions asp ON asp.kind = 'selection_policy' AND asp.status = 'active';
-- R2 (DR-R9-2): the exported articles resolved ONCE to this database's
-- article ids: the same row (same id and content) or the same canonical link
-- (an article reindexed after the backup, or one the old version ingests
-- again). Marking (1) and closing snapshots (2a) use the same set.
CREATE TEMP TABLE rollback_resolved ON COMMIT DROP AS
SELECT a.id AS article_id
FROM articles a
WHERE EXISTS (SELECT 1 FROM rollback_articles r
              WHERE (r.article_id = a.id AND r.content_hash = a.content_hash)
                 OR r.canonical_link = a.canonical_link);
-- 1. The resolved articles become `published`. Only states that are not
--    final are changed.
WITH marked AS (
    UPDATE articles
    SET state = 'published', updated_at = now()
    WHERE state IN ('persisted', 'ai_pending', 'ai_done', 'ready_for_publish', 'publish_skipped')
      AND id IN (SELECT article_id FROM rollback_resolved)
    RETURNING 1)
SELECT 'articles marked published: ' || COUNT(*) FROM marked;
-- 2. The exported report dates are closed, so the old version neither
--    resends them nor builds a new report for them: (a) a record that is
--    still unfinished becomes `failed` when its key is one of
--    `rollback_keys`, or when its snapshot holds a resolved article
--    (resending it would publish that article twice); (b) a key the
--    database does not have gets a `failed` record, when its rule versions
--    exist here.
WITH closed AS (
    UPDATE publish_records
    SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL,
        last_error = 'rollback: published or possibly published by the newer version before the restore',
        last_error_kind = 'rolled_back_published',
        updated_at = now()
    WHERE state IN ('pending', 'snapshot_frozen', 'rendered', 'stored_local')
      AND (idempotency_key IN (SELECT idempotency_key FROM rollback_keys)
           OR EXISTS (SELECT 1 FROM publish_items i
                      WHERE i.publish_record_id = publish_records.id
                        AND i.article_id IN (SELECT article_id FROM rollback_resolved)))
    RETURNING 1)
SELECT 'records closed: ' || COUNT(*) FROM closed;
WITH added AS (
    INSERT INTO publish_records (idempotency_key, category_key, report_date, target_timezone,
                                 render_version, selection_policy_version, state, last_error,
                                 last_error_kind)
    SELECT k.idempotency_key, MIN(k.category_key), MIN(k.report_date), MIN(k.target_timezone),
           MIN(k.render_version), MIN(k.selection_policy_version), 'failed',
           'rollback: published or possibly published by the newer version before the restore',
           'rolled_back_published'
    FROM rollback_keys k
    WHERE NOT EXISTS (SELECT 1 FROM publish_records p WHERE p.idempotency_key = k.idempotency_key)
      AND EXISTS (SELECT 1 FROM rule_versions v WHERE v.id = k.render_version AND v.kind = 'render')
      AND EXISTS (SELECT 1 FROM rule_versions v
                  WHERE v.id = k.selection_policy_version AND v.kind = 'selection_policy')
    GROUP BY k.idempotency_key
    RETURNING 1)
SELECT 'closing records added: ' || COUNT(*) FROM added;
-- 3. Still open: exported articles not in this database (first ingested
--    after the upgrade; run the script again after the old `ingest`) and
--    every report date the old version could still publish: its active key
--    has no terminal record, or there is no active render / selection_policy
--    rule, so the key it would use is unknown. The old version must not
--    publish these dates (by its default date, today in UTC, either).
SELECT 'article not in this database: ' || r.article_id || ' ' || r.canonical_link
FROM rollback_articles r
WHERE NOT EXISTS (SELECT 1 FROM articles a
                  WHERE (a.id = r.article_id AND a.content_hash = r.content_hash)
                     OR a.canonical_link = r.canonical_link);
SELECT DISTINCT 'report date not closed: ' || k.category_key || ' ' || k.report_date
       || ' (old version key ' || k.idempotency_key || ' has no terminal record)'
FROM rollback_keys k
WHERE k.key_kind = 'active'
  AND NOT EXISTS (SELECT 1 FROM publish_records p
                  WHERE p.idempotency_key = k.idempotency_key
                    AND p.state IN ('failed', 'published_local', 'published_remote'));
SELECT DISTINCT 'report date not closed: ' || r.category_key || ' ' || r.report_date
       || ' (no active render or selection_policy rule: the old version''s key is unknown)'
FROM rollback_records r
WHERE NOT EXISTS (SELECT 1 FROM rule_versions WHERE kind = 'render' AND status = 'active')
   OR NOT EXISTS (SELECT 1 FROM rule_versions WHERE kind = 'selection_policy' AND status = 'active');
COMMIT;
