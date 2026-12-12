-- One immutable first-screen decision per article. Preserve evidence even after
-- explicit backfill. The first task is written in the same transaction.
CREATE TABLE screening_outcomes (
    article_id BIGINT PRIMARY KEY REFERENCES articles(id),
    category_key TEXT NOT NULL, source_key TEXT NOT NULL,
    route_name TEXT NOT NULL, action TEXT NOT NULL CHECK (action IN ('llm','gate','top_k')),
    workflow TEXT NOT NULL CHECK (workflow IN ('jev_gate','jev_routed')),
    mode TEXT NOT NULL CHECK (mode IN ('observe','enforce')),
    verdict TEXT NOT NULL CHECK (verdict IN ('pass','skip')), reason TEXT NOT NULL,
    decision_result_id BIGINT, answers_sha256 TEXT, policy_version TEXT NOT NULL,
    execution_key TEXT NOT NULL, reported_model TEXT,
    score DOUBLE PRECISION, keep_probability DOUBLE PRECISION, importance_expected DOUBLE PRECISION,
    rule_fingerprint TEXT NOT NULL CHECK (length(rule_fingerprint)=64),
    ai_result_id BIGINT REFERENCES article_ai_results(id),
    created_at TIMESTAMPTZ NOT NULL,
    CHECK ((mode='enforce' AND verdict='skip') = (ai_result_id IS NULL))
);
CREATE INDEX screening_quota ON screening_outcomes(category_key, route_name, created_at)
    WHERE action='top_k' AND verdict='pass';
