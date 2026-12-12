use rss_ai_news_domain::{dto::feed::FeedEntryMeta, link_normalizer::normalize_link};
use rss_ai_news_storage::{
    FeedEntryInsertOutcome, FeedEntryRepository, FeedEntryWriter, NewFeedEntry, StorageError,
};
use time::OffsetDateTime;

use super::IngestSourceOutcome;
use super::window::DiscoveryWindow;
use crate::events::{IngestDuplicates, RunEventEmitter};

pub(super) async fn process_entries(
    repo: &dyn FeedEntryRepository,
    emitter: &RunEventEmitter<'_>,
    outcome: &mut IngestSourceOutcome,
    now: OffsetDateTime,
    window: DiscoveryWindow,
    entries: Vec<FeedEntryMeta>,
) -> Result<Option<i64>, StorageError> {
    let mut duplicates = IngestDuplicates::default();
    // End the writer's borrow before the audit event needs a pool connection.
    let result = write_entries(
        repo.writer().as_mut(),
        outcome,
        now,
        window,
        entries,
        &mut duplicates,
    )
    .await;
    duplicates.emit(emitter).await;
    result
}

async fn write_entries(
    writer: &mut dyn FeedEntryWriter,
    outcome: &mut IngestSourceOutcome,
    now: OffsetDateTime,
    window: DiscoveryWindow,
    entries: Vec<FeedEntryMeta>,
    duplicates: &mut IngestDuplicates,
) -> Result<Option<i64>, StorageError> {
    let source_id = outcome.source_id;
    let mut newest_omitted = None;
    for meta in entries {
        outcome.entries_discovered += 1;
        if let Some(published_at) = window.omitted(meta.published_at) {
            outcome.entries_out_of_window += 1;
            newest_omitted = newest_omitted.max(Some(published_at.unix_timestamp()));
            tracing::debug!(name: "entry_out_of_window", source_id, %published_at, "entry_out_of_window");
            continue;
        }
        let normalized = match normalize_link(&meta.link_raw) {
            Ok(normalized) => normalized,
            Err(error) => {
                tracing::debug!(
                    source_id,
                    feed_entry_uid = %meta.feed_entry_uid,
                    "skip entry with invalid link: {error}"
                );
                continue;
            }
        };

        let new_entry = NewFeedEntry {
            source_id,
            feed_entry_uid: meta.feed_entry_uid,
            normalized_link: normalized.normalized,
            link_hash: normalized.link_hash,
            title_raw: meta.title_raw,
            summary_raw: meta.summary_raw,
            published_at: meta.published_at,
            discovered_at: now,
        };

        match writer.insert(&new_entry).await {
            Ok(FeedEntryInsertOutcome::Inserted(entry_id)) => {
                outcome.entries_inserted += 1;
                tracing::info!(
                    target = "feed_entry.transition",
                    id = entry_id,
                    from = "none",
                    to = "pending_fetch",
                    reason = "ingest_discovered"
                );
            }
            Ok(FeedEntryInsertOutcome::UidDuplicate) => {
                outcome.entries_uid_dup += 1;
                duplicates.uid(&new_entry.feed_entry_uid);
            }
            Ok(FeedEntryInsertOutcome::LinkDuplicate) => {
                outcome.entries_link_dup += 1;
                duplicates.link(
                    &new_entry.feed_entry_uid,
                    &new_entry.link_hash,
                    &new_entry.normalized_link,
                );
            }
            Err(error) => {
                tracing::warn!(
                    source_id,
                    feed_entry_uid = %new_entry.feed_entry_uid,
                    "feed entry insert failed: {error}"
                );
                return Err(error);
            }
        }
    }
    Ok(newest_omitted)
}
