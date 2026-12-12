-- Created together with its publish record. Legacy records have no row.
-- Only the first successful render fills the last three columns.
CREATE TABLE publish_render_artifacts (
    publish_record_id BIGINT PRIMARY KEY REFERENCES publish_records(id) ON DELETE CASCADE,
    frozen_inputs TEXT NOT NULL CHECK (length(frozen_inputs) > 0),
    relative_path TEXT,
    content_sha256 TEXT,
    markdown_content BYTEA,
    CHECK (
        (relative_path IS NULL AND markdown_content IS NULL AND content_sha256 IS NULL)
        OR (relative_path IS NOT NULL AND length(relative_path) > 0
            AND markdown_content IS NOT NULL AND content_sha256 IS NOT NULL
            AND length(content_sha256) = 64)
    )
);
