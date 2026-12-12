//! SQLite created_at values include CURRENT_TIMESTAMP, UTC RFC3339 and
//! imported RFC3339 with a numeric offset. Bounds are whole UTC seconds.
//! Strip fractions *before* converting the offset: passing 23:59:59.999999
//! to SQLite date functions can round it into tomorrow. Signed minutes also
//! handle offsets beyond the ±14:00 accepted by SQLite timestamp parsing.
macro_rules! sqlite_created_second {
    ($stamp:literal) => {
        concat!(
            "CASE WHEN substr(",
            $stamp,
            ", -6, 1) IN ('+', '-') THEN ",
            "datetime(substr(",
            $stamp,
            ", 1, 19), ",
            "(CASE substr(",
            $stamp,
            ", -6, 1) WHEN '+' THEN -1 ELSE 1 END * ",
            "(CAST(substr(",
            $stamp,
            ", -5, 2) AS INTEGER) * 60 + ",
            "CAST(substr(",
            $stamp,
            ", -2) AS INTEGER))) || ' minutes') ",
            "ELSE replace(substr(",
            $stamp,
            ", 1, 19), 'T', ' ') END"
        )
    };
}

// Keep the NULL guards outside the projection. An unbounded backfill
// does not need to convert any timestamps.
macro_rules! sqlite_backfill_window {
    ($stamp:literal, $from:literal, $until:literal) => {
        concat!(
            "(",
            $from,
            " IS NULL OR ",
            sqlite_created_second!($stamp),
            " >= ",
            $from,
            ")",
            " AND (",
            $until,
            " IS NULL OR ",
            sqlite_created_second!($stamp),
            " < ",
            $until,
            ")"
        )
    };
}
