-- Older clients must refetch any partially indexed representation.
UPDATE feed_sources SET etag = NULL, last_modified = NULL WHERE newest_omitted_unix_s IS NOT NULL;
ALTER TABLE feed_sources DROP COLUMN newest_omitted_unix_s;
