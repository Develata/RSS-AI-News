-- Before applying 0014 only. Use a read-only connection to the paused installation.
-- Counts tasks whose original input cannot be proved by the old prompt metadata.
-- Rows include ordinary jobs that share a prompt with an experiment.
-- This query cannot identify which origin or authorize a retry.
SELECT fs.category_key,
       r.prompt_version,
       r.state,
       COUNT(*) AS needs_review
FROM article_ai_results r
LEFT JOIN rule_versions rv ON rv.id = r.prompt_version
LEFT JOIN articles a ON a.id = r.article_id
LEFT JOIN feed_entries fe ON fe.id = a.origin_feed_entry_id
LEFT JOIN feed_sources fs ON fs.id = fe.source_id
WHERE r.state IN ('pending', 'running')
  AND CASE WHEN rv.kind = 'prompt'
            AND rv.version_tag = 'default'
            AND rv.description = 'default prompt version'
            AND rv.payload_sha256 = '0'
           THEN 0 ELSE 1 END = 1
GROUP BY fs.category_key, r.prompt_version, r.state
ORDER BY fs.category_key, r.prompt_version, r.state;
