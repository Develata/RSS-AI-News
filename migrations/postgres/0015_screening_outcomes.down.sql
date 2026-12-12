-- Never remove the only evidence for an enforced skip on downgrade.
LOCK TABLE screening_outcomes IN ACCESS EXCLUSIVE MODE;
CREATE TEMP TABLE screening_down_guard (n INTEGER NOT NULL CHECK (n=0));
INSERT INTO screening_down_guard SELECT 1 FROM screening_outcomes LIMIT 1;
DROP TABLE screening_down_guard;
DROP TABLE screening_outcomes;
