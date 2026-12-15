LOCK TABLE screening_outcomes IN ACCESS EXCLUSIVE MODE;
CREATE TEMPORARY TABLE guard_screening_causes (n INTEGER CHECK (n = 0));
INSERT INTO guard_screening_causes SELECT 1 FROM screening_outcomes WHERE evidence_reason IS NOT NULL LIMIT 1;
DROP TABLE guard_screening_causes;
ALTER TABLE screening_outcomes DROP COLUMN quota_status;
ALTER TABLE screening_outcomes DROP COLUMN approval_status;
ALTER TABLE screening_outcomes DROP COLUMN evidence_reason;
