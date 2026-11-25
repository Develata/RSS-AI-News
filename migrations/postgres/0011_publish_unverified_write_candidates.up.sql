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

-- When the first candidate of the current set was authorised (R8 D1): set
-- when the set goes from empty to non-empty, cleared with it. The settle
-- reads the recorded path's history from here on, so it must not be later
-- than any write of the set: rows that already hold a recorded write take
-- the time they stored their report locally, which precedes every remote
-- attempt (their last update otherwise).
ALTER TABLE publish_records ADD COLUMN unverified_write_authorized_at TIMESTAMPTZ NULL;
UPDATE publish_records
SET unverified_write_authorized_at = COALESCE(local_stored_at, updated_at)
WHERE unverified_write_blob_shas IS NOT NULL;

-- The temp file a local store committed but has not yet renamed to
-- local_path (R8 D2): store_local writes the report to a temp file next to
-- local_path, records the record and its articles in one transaction with
-- this column set, renames, then clears it. A crash or a failed rename in
-- between leaves it set; the next run completes the rename.
ALTER TABLE publish_records ADD COLUMN local_pending_rename TEXT NULL;

-- Legacy quarantine (R7, L1). Code before this redesign recorded no path or
-- blob for a remote write, and each release overwrote the previous error,
-- so no row it left can prove that none of its remote attempts landed.
-- Every remote-mode record without a receipt that may have reached the
-- remote stage becomes failed-unknown with no recorded path ("legacy"): it
-- keeps its snapshot's articles until an operator confirms the outcome
-- with `publish-audit --found` or `--absent`.

-- (a) A record marked for recovery by code that recorded no path ends
-- failed with the mark kept.
UPDATE publish_records
SET state = 'failed', lease_owner = NULL, lease_expires_at = NULL
WHERE state = 'stored_local'
  AND last_error_kind = 'remote_write_unverified'
  AND unverified_write_path IS NULL;

-- (b) A record that failed after storing its report locally: whatever the
-- last kind says, an earlier attempt may have landed (a lost response, a
-- cut-off request). Rows already marked or settled by the new code are
-- left alone.
UPDATE publish_records
SET last_error = 'outcome unknown after upgrade (was ' || COALESCE(last_error_kind, 'none')
        || '): ' || COALESCE(last_error, ''),
    last_error_kind = 'remote_write_unverified'
WHERE state = 'failed'
  AND local_stored_at IS NOT NULL
  AND remote_target IS NOT NULL
  AND remote_published_at IS NULL
  AND COALESCE(last_error_kind, '') NOT IN ('remote_write_absent', 'remote_write_unverified');

-- (c) A remote-mode record still in stored_local with no recorded write,
-- whatever its kind or lease (an attempt that died with its lease, before
-- the old sweep, may have landed): quarantined the same way.
UPDATE publish_records
SET last_error = 'quarantined at upgrade (was stored_local/' || COALESCE(last_error_kind, 'none')
        || '): ' || COALESCE(last_error, ''),
    last_error_kind = 'remote_write_unverified',
    state = 'failed',
    lease_owner = NULL,
    lease_expires_at = NULL
WHERE state = 'stored_local'
  AND remote_target IS NOT NULL
  AND unverified_write_path IS NULL;
