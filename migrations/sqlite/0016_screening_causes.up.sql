-- Pre-0016 rows have only a final reason. Lost causes cannot be inferred.
ALTER TABLE screening_outcomes ADD COLUMN evidence_reason TEXT;
ALTER TABLE screening_outcomes ADD COLUMN approval_status TEXT
    CHECK (approval_status IN ('not_required','approved','not_approved_policy','model_not_approved','model_unknown'));
ALTER TABLE screening_outcomes ADD COLUMN quota_status TEXT
    CHECK (quota_status IN ('not_applicable','not_considered','in_quota','below_quota'))
    CHECK ((evidence_reason IS NULL AND approval_status IS NULL AND quota_status IS NULL)
        OR (evidence_reason IS NOT NULL AND approval_status IS NOT NULL AND quota_status IS NOT NULL));
