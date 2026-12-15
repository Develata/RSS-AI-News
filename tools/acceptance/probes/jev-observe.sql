-- Read-only daily counts, migration 0016. Use UTC and ISO dates in the PG session.
-- Cause counts overlap. Pre-0016 rows can only contribute their known final reason.
-- SQLite timestamps here are written by the application in UTC.
-- Compare completed days only. Unknown outcomes have their own counters.
WITH delivered AS (
    SELECT DISTINCT p.category_key, i.article_id
    FROM publish_items i JOIN publish_records p ON p.id = i.publish_record_id
    WHERE p.state IN ('published_local', 'published_remote')
), observed AS (
    SELECT substr(CAST(o.created_at AS TEXT), 1, 10) AS utc_day,
           o.category_key, o.route_name, o.action, o.rule_fingerprint, o.policy_version,
           o.article_id, o.verdict, COALESCE(o.evidence_reason, o.reason) AS reason,
           COALESCE(o.approval_status, o.reason) AS approval_status,
           COALESCE(o.quota_status, o.reason) AS quota_status,
           CASE WHEN o.evidence_reason IS NULL THEN 1 END AS partial_history,
           CASE WHEN r.state IN ('succeeded', 'filtered') THEN r.keep_decision END AS kept,
           CASE WHEN r.state IN ('succeeded', 'filtered') THEN r.importance_score END AS importance,
           d.article_id AS delivered_id
    FROM screening_outcomes o
    JOIN article_ai_results r ON r.id = o.ai_result_id AND r.article_id = o.article_id
    LEFT JOIN delivered d ON d.article_id = o.article_id AND d.category_key = o.category_key
    WHERE o.mode = 'observe' AND o.action IN ('gate', 'top_k') AND r.input_origin = 'live'
), ranked AS (
    SELECT observed.*, ROW_NUMBER() OVER (
        PARTITION BY utc_day, category_key, route_name, action, rule_fingerprint, policy_version
        ORDER BY importance DESC NULLS LAST, article_id
    ) AS position_by_llm
    FROM observed
)
SELECT utc_day, category_key, route_name, action, rule_fingerprint, policy_version,
       COUNT(*) AS observed_n,
       COUNT(*) - COUNT(importance) AS unscored_n,
       COUNT(CASE WHEN verdict = 'skip' THEN 1 END) AS skip_n,
       COUNT(CASE WHEN verdict = 'skip' AND kept IS NULL THEN 1 END) AS skip_unknown_n,
       COUNT(CASE WHEN verdict = 'skip' AND kept = 1 THEN 1 END) AS skip_kept_n,
       COUNT(CASE WHEN verdict = 'skip' THEN delivered_id END) AS skip_delivered_n,
       COUNT(CASE WHEN position_by_llm <= 10 THEN importance END) AS top10_n,
       COUNT(CASE WHEN position_by_llm <= 10 AND verdict = 'pass' THEN importance END) AS top10_pass_n,
       COUNT(CASE WHEN position_by_llm <= 30 THEN importance END) AS top30_n,
       COUNT(CASE WHEN position_by_llm <= 30 AND verdict = 'pass' THEN importance END) AS top30_pass_n,
       COUNT(CASE WHEN reason = 'budget' THEN 1 END) AS budget_n,
       COUNT(CASE WHEN reason = 'missing' THEN 1 END) AS missing_n,
       COUNT(CASE WHEN reason IN ('failed', 'rate_limited') THEN 1 END) AS provider_error_n,
       COUNT(CASE WHEN reason IN ('malformed', 'identity_mismatch', 'missing_input', 'input_mismatch') THEN 1 END) AS invalid_n,
       COUNT(CASE WHEN approval_status IN ('not_approved_policy', 'model_not_approved') THEN 1 END) AS approval_drift_n,
       COUNT(CASE WHEN approval_status = 'model_unknown' THEN 1 END) AS model_unknown_n,
       COUNT(CASE WHEN quota_status = 'below_quota' THEN 1 END) AS below_quota_n,
       COUNT(partial_history) AS partial_history_n
FROM ranked
GROUP BY utc_day, category_key, route_name, action, rule_fingerprint, policy_version
ORDER BY utc_day, category_key, route_name, action, rule_fingerprint, policy_version;
