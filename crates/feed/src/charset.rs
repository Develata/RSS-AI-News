//! Feed bytes → XML parser input, honouring the transport charset (DR-S5).
//!
//! feed-rs hands the bytes to quick-xml, which knows only the byte order mark
//! and the `<?xml … encoding="…"?>` declaration (and lets the declaration
//! override a BOM). The HTTP `Content-Type` charset was dropped, so a GBK feed
//! without BOM or declaration was decoded as UTF-8. RFC 7303 §3.2 orders the
//! sources: **BOM > Content-Type `charset` > XML declaration > UTF-8**.
//!
//! `parser_input` applies the first two itself: it decodes the document to
//! UTF-8 by the BOM, else by the transport charset, and rewrites a
//! declaration naming another encoding to `UTF-8`, so quick-xml (which would
//! otherwise re-decode the already converted text with the declared
//! encoding) reads it as UTF-8. The last two are left to quick-xml exactly as
//! before. Every candidate is decoded strictly: a document that is malformed
//! in the BOM's or the header's encoding is passed on unchanged, so a server
//! default such as `charset=utf-8` over a GBK body that declares
//! `encoding="GBK"` still parses as it did before this module.
//!
//! One exception to the header's precedence (Develata, 2026-11-24): the
//! common server default that labels a UTF-8 feed `charset=ISO-8859-1`,
//! `windows-1252` or `US-ASCII`. Those labels (and their WHATWG aliases such
//! as `latin1`, `cp1252`, `ascii`) all name windows-1252, which decodes any
//! byte, so strict decoding cannot reject them. The document is read as
//! UTF-8 instead only when **all** of these hold: the header charset is one
//! of those labels, the XML declaration says UTF-8, and the bytes are valid
//! UTF-8 containing non-ASCII. Everything else (no declaration, another
//! declared encoding, invalid UTF-8, ASCII only) keeps the RFC 7303 order.
//!
//! All of the above applies to XML only (DR-S5b). JSON is UTF-8 (RFC 8259
//! §8.1; JSON Feed 1.1 recommends serving it as such) and has no
//! declaration, so a JSON Feed is handed to the parser as its UTF-8 bytes
//! whatever the header says; only a UTF-8 BOM is dropped, which the JSON
//! parser would reject. JSON vs XML is decided by content, exactly as
//! feed-rs decides it ([`detect_feed_kind`]), not by the configured
//! `feed_kind`, which can be wrong and is unknown to replay.

use std::borrow::Cow;

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};
use rss_ai_news_domain::media_type::charset_param;
use rss_ai_news_domain::state::FeedKind;

/// Prefix of the `raw_artifacts.content_encoding` value that records a feed
/// payload's transport charset, e.g. `charset=GBK`. Artifacts written before
/// DR-S5 carry `utf-8` whatever the header said, so only this tagged form is
/// read back as a transport charset; anything else means "not recorded".
const ARTIFACT_CHARSET_PREFIX: &str = "charset=";

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// The `charset` a feed response declared in its `Content-Type`, when
/// encoding_rs knows the label (WHATWG Encoding Standard labels; the
/// "replacement" encoding is refused, it would decode everything to U+FFFD).
///
/// `Copy` wrapper around a `&'static Encoding`: no lifetime to thread through
/// the fetch → parse → artifact path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransportCharset(&'static Encoding);

impl TransportCharset {
    /// The charset of a `Content-Type` header value, if it names a known one.
    pub fn from_content_type(content_type: &str) -> Option<Self> {
        charset_param(content_type).and_then(|label| Self::from_label(&label))
    }

    /// A charset label (case-insensitive, surrounding whitespace ignored).
    pub fn from_label(label: &str) -> Option<Self> {
        Encoding::for_label(label.trim().as_bytes())
            .filter(|encoding| *encoding != encoding_rs::REPLACEMENT)
            .map(Self)
    }

    /// Canonical encoding name, e.g. `GBK`, `UTF-8`, `windows-1252`.
    pub fn name(self) -> &'static str {
        self.0.name()
    }

    /// `raw_artifacts.content_encoding` recording this charset with the
    /// payload, so `replay --kind feed` decodes the stored bytes the same way.
    pub fn artifact_content_encoding(self) -> String {
        format!("{ARTIFACT_CHARSET_PREFIX}{}", self.name())
    }

    /// Reads back [`Self::artifact_content_encoding`]; `None` for any other
    /// value (including the legacy `utf-8` of older artifacts).
    pub fn from_artifact_content_encoding(value: &str) -> Option<Self> {
        value
            .strip_prefix(ARTIFACT_CHARSET_PREFIX)
            .and_then(Self::from_label)
    }
}

/// The format feed-rs will parse `bytes` as: it looks for the first `<` or
/// `{` byte (BOM, whitespace and anything else before it are skipped) and
/// parses JSON on `{`, XML otherwise. `JsonFeed` for JSON, `Rss` for XML
/// (RSS and Atom are not told apart here; the parser reads both).
pub fn detect_feed_kind(bytes: &[u8]) -> FeedKind {
    match bytes.iter().find(|byte| **byte == b'<' || **byte == b'{') {
        Some(b'{') => FeedKind::JsonFeed,
        _ => FeedKind::Rss,
    }
}

/// The bytes to hand to the parser.
///
/// Pre: `bytes` is the raw response body. Post: for JSON, the bytes without
/// a UTF-8 BOM, never transcoded; for XML, either the unchanged bytes (no
/// BOM and no usable transport charset, or the chosen encoding does not
/// decode them cleanly), or a UTF-8 document without BOM whose declaration,
/// if any, names UTF-8. Borrowed when no conversion was needed.
pub(crate) fn parser_input(bytes: &[u8], charset: Option<TransportCharset>) -> Cow<'_, [u8]> {
    if detect_feed_kind(bytes) == FeedKind::JsonFeed {
        return Cow::Borrowed(bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes));
    }
    if let Some((encoding, bom_len)) = Encoding::for_bom(bytes) {
        return match decode_strict(encoding, &bytes[bom_len..]) {
            Some(text) => utf8_document(text),
            None => Cow::Borrowed(bytes),
        };
    }
    if let Some(TransportCharset(encoding)) = charset {
        if is_mislabelled_utf8(encoding, bytes) {
            // Already UTF-8 with a UTF-8 declaration: quick-xml reads it so.
            return Cow::Borrowed(bytes);
        }
        if let Some(text) = decode_strict(encoding, bytes) {
            return utf8_document(text);
        }
    }
    Cow::Borrowed(bytes)
}

/// The mislabelled-UTF-8 exception (module docs): a windows-1252-family
/// header (`ISO-8859-1`, `windows-1252`, `US-ASCII` and aliases) over bytes
/// that are valid UTF-8, contain non-ASCII, and declare `encoding="UTF-8"`.
fn is_mislabelled_utf8(header: &'static Encoding, bytes: &[u8]) -> bool {
    if header != WINDOWS_1252 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    !text.is_ascii() && declared_encoding_span(text).is_some_and(|span| label_is_utf8(&text[span]))
}

/// Strict decode without BOM handling; `None` on any malformed sequence.
fn decode_strict<'a>(encoding: &'static Encoding, bytes: &'a [u8]) -> Option<Cow<'a, str>> {
    if encoding == UTF_8 {
        return std::str::from_utf8(bytes).ok().map(Cow::Borrowed);
    }
    encoding.decode_without_bom_handling_and_without_replacement(bytes)
}

fn utf8_document(text: Cow<'_, str>) -> Cow<'_, [u8]> {
    match declared_encoding_span(&text) {
        Some(span) if !label_is_utf8(&text[span.clone()]) => {
            let mut rewritten = String::with_capacity(text.len());
            rewritten.push_str(&text[..span.start]);
            rewritten.push_str("UTF-8");
            rewritten.push_str(&text[span.end..]);
            Cow::Owned(rewritten.into_bytes())
        }
        _ => match text {
            Cow::Borrowed(text) => Cow::Borrowed(text.as_bytes()),
            Cow::Owned(text) => Cow::Owned(text.into_bytes()),
        },
    }
}

fn label_is_utf8(label: &str) -> bool {
    Encoding::for_label(label.as_bytes()) == Some(UTF_8)
}

/// Byte range of the `encoding` pseudo-attribute's value in a leading XML
/// declaration (`<?xml version="1.0" encoding="GBK"?>`, XML 1.0 §4.3.3), if
/// the document starts with one that has it.
fn declared_encoding_span(text: &str) -> Option<std::ops::Range<usize>> {
    let rest = text.strip_prefix("<?xml")?;
    if !rest.starts_with([' ', '\t', '\r', '\n']) {
        return None;
    }
    let decl_end = "<?xml".len() + rest.find("?>")?;
    let decl = &text[..decl_end];
    let mut search = 0;
    while let Some(found) = decl[search..].find("encoding") {
        let name_start = search + found;
        let name_end = name_start + "encoding".len();
        search = name_end;
        // A pseudo-attribute name is preceded by whitespace.
        if !decl[..name_start].ends_with([' ', '\t', '\r', '\n']) {
            continue;
        }
        let after = &decl[name_end..];
        let eq_offset = after.len() - after.trim_start().len();
        let Some(after_eq) = after[eq_offset..].strip_prefix('=') else {
            continue;
        };
        let quote_offset = after_eq.len() - after_eq.trim_start().len();
        let value_part = &after_eq[quote_offset..];
        let Some(quote) = value_part
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'')
        else {
            continue;
        };
        let value_start = name_end + eq_offset + 1 + quote_offset + 1;
        let value_len = decl[value_start..].find(quote)?;
        return Some(value_start..value_start + value_len);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declaration_encoding_value_is_located() {
        let text = "<?xml version=\"1.0\" encoding='gb2312' standalone=\"yes\"?><rss/>";
        let span = declared_encoding_span(text).expect("span");
        assert_eq!(&text[span], "gb2312");
        let spaced = "<?xml version=\"1.0\" encoding = \"GBK\"?><rss/>";
        assert_eq!(&spaced[declared_encoding_span(spaced).unwrap()], "GBK");
        assert_eq!(
            declared_encoding_span("<?xml version=\"1.0\"?><rss/>"),
            None
        );
        assert_eq!(declared_encoding_span("<rss/>"), None);
        assert_eq!(
            declared_encoding_span("<?xml-stylesheet href=\"x\"?><rss/>"),
            None
        );
    }

    #[test]
    fn transport_charset_round_trips_through_the_artifact_value() {
        let gbk = TransportCharset::from_content_type("application/xml; charset=gbk").unwrap();
        assert_eq!(gbk.name(), "GBK");
        assert_eq!(gbk.artifact_content_encoding(), "charset=GBK");
        assert_eq!(
            TransportCharset::from_artifact_content_encoding("charset=GBK"),
            Some(gbk)
        );
        // Legacy artifacts ("utf-8" whatever the header said) carry no charset.
        assert_eq!(
            TransportCharset::from_artifact_content_encoding("utf-8"),
            None
        );
        assert_eq!(TransportCharset::from_content_type("application/xml"), None);
        assert_eq!(TransportCharset::from_label("no-such-charset"), None);
        assert_eq!(
            TransportCharset::from_label("iso-2022-kr"),
            None,
            "replacement"
        );
    }

    #[test]
    fn mislabelled_utf8_needs_every_condition() {
        let latin1 = TransportCharset::from_label("ISO-8859-1").unwrap().0;
        let utf8_decl = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss><t>中文</t></rss>";
        assert!(is_mislabelled_utf8(latin1, utf8_decl.as_bytes()));
        for label in ["windows-1252", "us-ascii", "latin1", "cp1252", "ascii"] {
            let header = TransportCharset::from_label(label).unwrap().0;
            assert!(is_mislabelled_utf8(header, utf8_decl.as_bytes()), "{label}");
        }
        // Another header charset.
        let gbk = TransportCharset::from_label("GBK").unwrap().0;
        assert!(!is_mislabelled_utf8(gbk, utf8_decl.as_bytes()));
        // No declaration, or one naming another encoding.
        assert!(!is_mislabelled_utf8(
            latin1,
            "<rss><t>中文</t></rss>".as_bytes()
        ));
        let gbk_decl = "<?xml version=\"1.0\" encoding=\"GBK\"?><rss><t>中文</t></rss>";
        assert!(!is_mislabelled_utf8(latin1, gbk_decl.as_bytes()));
        // ASCII only.
        let ascii = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss><t>plain</t></rss>";
        assert!(!is_mislabelled_utf8(latin1, ascii.as_bytes()));
        // Not valid UTF-8.
        let mut latin1_bytes = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss><t>".to_vec();
        latin1_bytes.extend_from_slice(&[0xE9, 0x74, 0xE9]);
        latin1_bytes.extend_from_slice(b"</t></rss>");
        assert!(!is_mislabelled_utf8(latin1, &latin1_bytes));
    }

    #[test]
    fn utf8_input_without_bom_or_charset_is_borrowed_unchanged() {
        let bytes = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss/>".as_bytes();
        assert!(matches!(parser_input(bytes, None), Cow::Borrowed(b) if b == bytes));
        let utf8 = TransportCharset::from_label("utf-8");
        assert!(matches!(parser_input(bytes, utf8), Cow::Borrowed(b) if b == bytes));
    }
}
