use serde_json::json;

use super::{RunEventEmitter, context::JsonPrefix};

/// One source's `entry_dedup_skipped` event. Both groups can arrive
/// interleaved; preserve feed order within each, and link_dup before uid_dup
/// in the compact JSON used to produce the historical truncation preview.
#[derive(Default)]
pub(crate) struct IngestDuplicates {
    links: JsonPrefix,
    uids: JsonPrefix,
}

impl IngestDuplicates {
    pub(crate) fn uid(&mut self, uid: &str) {
        self.uids.push_item(json!({"feed_entry_uid": uid}));
    }

    pub(crate) fn link(&mut self, uid: &str, hash: &str, normalized: &str) {
        self.links.push_item(json!({
            "feed_entry_uid": uid, "link_hash": hash, "normalized_link": normalized,
        }));
    }

    pub(crate) async fn emit(self, emitter: &RunEventEmitter<'_>) {
        if self.links.is_empty() && self.uids.is_empty() {
            return;
        }
        let mut context = JsonPrefix::default();
        context.append(br#"{"link_dup":["#);
        context.append_prefix(self.links);
        context.append(br#"],"uid_dup":["#);
        context.append_prefix(self.uids);
        context.append(b"]}");
        emitter
            .write_event(
                "entry_dedup_skipped",
                "info",
                Some("feed_entry"),
                None,
                "feed entries skipped by ingest dedup",
                Some(context),
            )
            .await;
    }
}
