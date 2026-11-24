-- Roll back the candidate set to the single recorded blob: keep the last
-- (most recently authorised) id, and drop the authorisation time. Lossy: the
-- data parts of the up migration are not reversed (rows it made
-- failed-unknown, the quarantined legacy rows included, stay failed with
-- remote_write_unverified, their earlier state and last_error are not
-- restored).
ALTER TABLE publish_records DROP COLUMN unverified_write_authorized_at;
UPDATE publish_records
SET unverified_write_blob_shas = replace(
        unverified_write_blob_shas,
        rtrim(unverified_write_blob_shas, replace(unverified_write_blob_shas, ',', '')),
        '')
WHERE unverified_write_blob_shas LIKE '%,%';
ALTER TABLE publish_records RENAME COLUMN unverified_write_blob_shas TO unverified_write_blob_sha;
