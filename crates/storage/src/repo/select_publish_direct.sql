SELECT a.id AS article_id,
       CAST(NULL AS BIGINT) AS article_ai_result_id,
       a.title,
       a.canonical_link,
       COALESCE(fe.summary_raw, '') AS summary,
       '[]' AS tags_json,
       CAST(NULL AS INTEGER) AS importance_score,
       fs.display_name AS source_display_name,
       fs.category_key,
       fe.published_at
FROM articles a
JOIN publish_entries fe ON fe.id = a.origin_feed_entry_id
JOIN feed_sources fs ON fs.id = fe.source_id
WHERE fs.category_key = $1
  AND a.state IN ('persisted', 'ready_for_publish')
  AND fe.source_time BETWEEN $2 AND $3
  AND NOT EXISTS (
      SELECT 1 FROM article_ai_results aar WHERE aar.article_id = a.id
  )
  AND NOT EXISTS (
      -- Snapshot ownership (ADR 0012): an article frozen into another
      -- publish record that has not failed belongs to that snapshot; so
      -- does one of a failed-unknown record (failed, marked: its report
      -- may have landed) until the settle finds its report or an
      -- operator confirms the outcome with `publish-audit` (R6, B1, R8 D1).
      SELECT 1
      FROM publish_items owned
      JOIN publish_records owner_record ON owner_record.id = owned.publish_record_id
      WHERE owned.article_id = a.id
        AND (owner_record.state <> 'failed'
             OR owner_record.last_error_kind = 'remote_write_unverified')
  )
ORDER BY a.created_at DESC, a.id ASC
LIMIT $4
