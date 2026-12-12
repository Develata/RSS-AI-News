-- An older runner would use live prompts for unfinished experiments.
CREATE TEMPORARY TABLE guard_unfinished_ai_backfill (unfinished INTEGER CHECK (unfinished = 0));
INSERT INTO guard_unfinished_ai_backfill
SELECT 1 WHERE EXISTS (
    SELECT 1 FROM article_ai_results
    WHERE state IN ('pending', 'running')
      AND (input_origin = 'pinned' OR input_block_reason IS NOT NULL)
);
DROP TABLE guard_unfinished_ai_backfill;
DROP TABLE ai_backfill_attempts;
DROP TABLE ai_backfill_definitions;
DROP INDEX idx_ai_blocked_inputs;
ALTER TABLE article_ai_results DROP COLUMN input_block_reason;
ALTER TABLE article_ai_results DROP COLUMN input_sha256;
ALTER TABLE article_ai_results DROP COLUMN input_json;
ALTER TABLE article_ai_results DROP COLUMN input_origin;
