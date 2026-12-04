-- Roll back the candidate set to the single recorded blob: keep the set's
-- last element (the order of first authorisation: authorising A, B, then A
-- again stores "A,B" and keeps B), and drop the authorisation time and the
-- pending local rename. Lossy: the data parts of the up migration are not
-- reversed (rows it made failed-unknown, the quarantined legacy rows
-- included, stay failed with remote_write_unverified, their earlier state
-- and last_error are not restored), and a pending rename is forgotten.
ALTER TABLE publish_records DROP COLUMN local_pending_rename;
ALTER TABLE publish_records DROP COLUMN unverified_write_authorized_at;
UPDATE publish_records
SET unverified_write_blob_shas = replace(
        unverified_write_blob_shas,
        rtrim(unverified_write_blob_shas, replace(unverified_write_blob_shas, ',', '')),
        '')
WHERE unverified_write_blob_shas LIKE '%,%';
ALTER TABLE publish_records RENAME COLUMN unverified_write_blob_shas TO unverified_write_blob_sha;
