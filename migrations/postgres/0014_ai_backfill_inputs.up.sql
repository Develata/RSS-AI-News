-- Existing rows have no reliable source discriminator.
ALTER TABLE article_ai_results ADD COLUMN input_origin TEXT NOT NULL DEFAULT 'legacy'
    CHECK (input_origin IN ('legacy', 'live', 'pinned'));
ALTER TABLE article_ai_results ADD COLUMN input_json TEXT;
ALTER TABLE article_ai_results ADD COLUMN input_sha256 TEXT;
ALTER TABLE article_ai_results ADD COLUMN input_block_reason TEXT;
CREATE INDEX idx_ai_blocked_inputs ON article_ai_results (article_id)
    WHERE input_block_reason IS NOT NULL;

CREATE TABLE ai_backfill_definitions (
    prompt_version BIGINT PRIMARY KEY NOT NULL REFERENCES rule_versions(id),
    definition_json TEXT NOT NULL,
    definition_sha256 TEXT NOT NULL
);

CREATE TABLE ai_backfill_attempts (
    ai_result_id BIGINT NOT NULL REFERENCES article_ai_results(id) ON DELETE CASCADE,
    attempt_count BIGINT NOT NULL,
    model_index BIGINT NOT NULL,
    model_id TEXT NOT NULL,
    request_sha256 TEXT NOT NULL,
    min_importance_score BIGINT NOT NULL,
    outcome TEXT NOT NULL DEFAULT 'unknown',
    PRIMARY KEY (ai_result_id, attempt_count, model_index)
);
