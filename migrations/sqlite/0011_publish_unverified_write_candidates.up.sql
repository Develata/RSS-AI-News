-- The candidate set of a remote write whose outcome is not on record (R6,
-- ADR 0012 §3): every git blob id this record was cleared to send to
-- unverified_write_path and whose landing is not yet settled, as distinct
-- ids separated by commas in the order they were authorised (at most 8).
-- Only the send authorisation adds an id, in the same transaction as the
-- owner and holder checks; a release keeps it, removes one id it proves
-- refused, or clears the set when nothing was sent. Whenever the set is not
-- empty the record keeps last_error_kind = remote_write_unverified. A stage
-- advance or a settled recovery clears it. Existing rows keep their single
-- recorded blob as a one-element set.
ALTER TABLE publish_records RENAME COLUMN unverified_write_blob_sha TO unverified_write_blob_shas;

-- (a) A record marked for recovery by code that recorded no path (before
-- migration 0010) can no longer be checked against its earlier write, and
-- it held every path of its target. It ends failed with the mark kept
-- (failed-unknown): it keeps its snapshot's articles until the settle that
-- runs before selection finds or rules out its report.
UPDATE publish_records
SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL
WHERE state = 'stored_local'
  AND last_error_kind = 'remote_write_unverified'
  AND unverified_write_path IS NULL;

-- (b) A record that failed in the remote stage before this redesign may
-- have had its report written although the failure says otherwise (a lost
-- response, a cut-off request). Only the kinds below prove that nothing was
-- written; every other remote-stage failure becomes failed-unknown, so its
-- articles stay out of selection until the settle decides.
UPDATE publish_records
SET last_error = 'outcome unknown after upgrade (was ' || COALESCE(last_error_kind, 'none')
        || '): ' || COALESCE(last_error, ''),
    last_error_kind = 'remote_write_unverified'
WHERE state = 'failed'
  AND local_stored_at IS NOT NULL
  AND remote_target IS NOT NULL
  AND remote_published_at IS NULL
  AND COALESCE(last_error_kind, '') NOT IN (
      'github_auth_failed', 'invalid_path', 'local_io_error',
      'remote_write_absent', 'remote_write_unverified'
  );
