use time::{Duration, OffsetDateTime};

/// The same cutoff decides which entries to store and whether an HTTP 304
/// can stand in for processing the cached feed again.
#[derive(Clone, Copy)]
pub(super) struct DiscoveryWindow {
    pub(super) since: Option<OffsetDateTime>,
}

impl DiscoveryWindow {
    pub(super) fn new(now: OffsetDateTime, days: u32) -> Self {
        let since = if days == 0 {
            None
        } else {
            now.checked_sub(Duration::days(i64::from(days)))
        };
        Self { since }
    }

    pub(super) fn omitted(&self, published: Option<OffsetDateTime>) -> Option<OffsetDateTime> {
        published.filter(|time| self.since.is_some_and(|since| *time < since))
    }

    pub(super) fn needs_body(&self, newest_omitted_unix_s: Option<i64>) -> bool {
        // On a tie, subsecond precision might place an omitted entry inside
        // the window. Refetch once rather than incorrectly accepting a 304.
        newest_omitted_unix_s.is_some_and(|newest| {
            self.since
                .is_none_or(|since| since.unix_timestamp() <= newest)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_includes_the_exact_boundary_and_refetches_ambiguous_seconds() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let cutoff = now - Duration::days(7);
        let before = cutoff - Duration::NANOSECOND;
        let window = DiscoveryWindow::new(now, 7);
        assert_eq!(window.omitted(Some(before)), Some(before));
        for accepted in [
            None,
            Some(cutoff),
            Some(cutoff + Duration::NANOSECOND),
            Some(now + Duration::DAY),
        ] {
            assert_eq!(window.omitted(accepted), None);
        }
        assert!(!window.needs_body(None));
        assert!(!window.needs_body(Some(before.unix_timestamp())));
        assert!(window.needs_body(Some(cutoff.unix_timestamp())));
        for days in [0, u32::MAX] {
            let unlimited = DiscoveryWindow::new(now, days);
            assert_eq!(unlimited.omitted(Some(before)), None);
            assert!(unlimited.needs_body(Some(before.unix_timestamp())));
        }
    }
}
