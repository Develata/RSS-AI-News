-- NULL means the cached representation contained no age-filtered entries.
ALTER TABLE feed_sources ADD COLUMN newest_omitted_unix_s BIGINT;
