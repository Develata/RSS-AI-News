use std::io::{self, Write};

use rss_ai_news_observability::redact::redact_event_context;
use serde_json::{Value, json};

pub(super) const CONTEXT_JSON_MAX_BYTES: usize = 4096;

/// The exact length and the leading bytes of compact, redacted JSON. The
/// truncation envelope only needs these two pieces, however large the input.
#[derive(Default)]
pub(super) struct JsonPrefix {
    bytes: Vec<u8>,
    len: u64,
}

impl JsonPrefix {
    pub(super) fn redacted(mut value: Value) -> Self {
        let mut prefix = Self::default();
        prefix.write_redacted(&mut value);
        prefix
    }

    fn write_redacted(&mut self, value: &mut Value) {
        redact_event_context(value);
        serde_json::to_writer(self, value).expect("writing a JSON value to a memory buffer");
    }

    /// Store an array's contents without the delimiters so separately
    /// accumulated groups can be joined in the event's original field order.
    pub(super) fn push_item(&mut self, mut item: Value) {
        if !self.is_empty() {
            self.append(b",");
        }
        self.write_redacted(&mut item);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(super) fn append(&mut self, bytes: &[u8]) {
        let keep = (CONTEXT_JSON_MAX_BYTES - self.bytes.len()).min(bytes.len());
        self.bytes.extend_from_slice(&bytes[..keep]);
        self.len += bytes.len() as u64;
    }

    pub(super) fn append_prefix(&mut self, other: Self) {
        self.append(&other.bytes);
        self.len += other.len - other.bytes.len() as u64;
    }

    pub(super) fn finish(self) -> String {
        if self.len == self.bytes.len() as u64 {
            return String::from_utf8(self.bytes).expect("complete JSON is UTF-8");
        }
        let mut envelope = json!({"truncated": true, "original_len": self.len, "preview": ""});
        // Quotes and backslashes in compact JSON can double in size when
        // encoded as a JSON string. Trim a split UTF-8 codepoint at the end.
        let end = (CONTEXT_JSON_MAX_BYTES - envelope.to_string().len()) / 2;
        let preview = self.bytes[..end]
            .utf8_chunks()
            .next()
            .expect("nonempty prefix")
            .valid();
        envelope["preview"] = Value::from(preview);
        envelope.to_string()
    }
}

impl Write for JsonPrefix {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.append(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn previous_json(full: &str) -> String {
        if full.len() <= CONTEXT_JSON_MAX_BYTES {
            return full.into();
        }
        let mut envelope = json!({"truncated": true, "original_len": full.len(), "preview": ""});
        let end =
            full.floor_char_boundary((CONTEXT_JSON_MAX_BYTES - envelope.to_string().len()) / 2);
        envelope["preview"] = full[..end].into();
        envelope.to_string()
    }

    #[test]
    fn event_context_preserves_exact_cutoffs_and_split_unicode() {
        for size in [4095, 4096, 4097, 9999, 10000] {
            for lead in 0..4 {
                let mut text = "a".repeat(lead);
                text.push_str(&"🦀".repeat((size - 2 - lead) / 4));
                text.push_str(&"x".repeat(size - 2 - text.len()));
                let value = json!(text);
                let full = value.to_string();
                assert_eq!(full.len(), size);
                assert_eq!(JsonPrefix::redacted(value).finish(), previous_json(&full));
            }
        }
    }

    #[test]
    fn accumulating_duplicate_evidence_keeps_bounded_storage_and_exact_redacted_length() {
        let hit =
            json!({"feed_entry_uid": "公告🦀\\\"", "example": {"token": "long fixture value"}});
        let expected =
            json!({"feed_entry_uid": "公告🦀\\\"", "example": {"token": "***"}}).to_string();
        let mut items = JsonPrefix::default();
        for _ in 0..100 {
            items.push_item(hit.clone());
        }
        assert_eq!(items.bytes.len(), CONTEXT_JSON_MAX_BYTES);
        let capacity = items.bytes.capacity();
        for _ in 100..10_000 {
            items.push_item(hit.clone());
        }
        assert_eq!(items.bytes.capacity(), capacity);
        assert_eq!(items.bytes.len(), CONTEXT_JSON_MAX_BYTES);
        assert_eq!(items.len, (expected.len() as u64 + 1) * 10_000 - 1);
        let mut array = JsonPrefix::default();
        array.append(b"[");
        array.append_prefix(items);
        array.append(b"]");
        let full = format!("[{}]", vec![expected; 10_000].join(","));
        assert_eq!(array.finish(), previous_json(&full));
    }
}
