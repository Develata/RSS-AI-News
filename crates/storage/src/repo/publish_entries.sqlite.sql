-- Convert the integral second separately: SQLite date functions round a
-- timestamp with fractions to milliseconds, even across midnight.
WITH source_times AS (
    SELECT id, source_id, summary_raw, published_at,
           COALESCE(published_at, discovered_at) AS stamp
    FROM feed_entries
),
parts AS (
    SELECT id, source_id, summary_raw, published_at, stamp,
           substr(stamp, 1, 10) || ' ' || substr(stamp, 12, 8) AS local_second,
           substr(stamp, 1, length(stamp) - 6) AS offset_free_stamp
    FROM source_times
),
publish_entries AS (
    SELECT id, source_id, summary_raw, published_at,
           CASE
               WHEN substr(stamp, -1) = 'Z' AND substr(stamp, 11, 1) = 'T'
                   THEN rtrim(stamp, 'Z')
               WHEN substr(stamp, -6, 1) IN ('+', '-') THEN
                   replace(datetime(local_second, (
                       CASE substr(stamp, -6, 1) WHEN '+' THEN -1 ELSE 1 END
                       * (CAST(substr(stamp, -5, 2) AS INTEGER) * 60 + CAST(substr(stamp, -2) AS INTEGER))
                   ) || ' minutes'), ' ', 'T') || substr(offset_free_stamp, 20)
               ELSE substr(stamp, 1, 10) || 'T' || rtrim(substr(stamp, 12), 'Zz')
           END AS source_time
    FROM parts
)
