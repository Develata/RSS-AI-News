//! DR-S5: the HTTP `Content-Type` charset reaches XML decoding, with RFC 7303
//! §3.2 precedence BOM > Content-Type charset > XML declaration > UTF-8.
//!
//! The GBK fixtures are produced by encoding_rs from a Rust string and checked
//! to be invalid UTF-8, so the tests cannot pass on bytes the source file's
//! own UTF-8 encoding happened to supply.

use std::time::Duration;

use rss_ai_news_domain::dto::feed::FeedFetchRequest;
use rss_ai_news_domain::state::FeedKind;
use rss_ai_news_feed::{
    FeedFetcher, ReqwestFeedFetcher, TransportCharset, detect_feed_kind, parse_feed,
    parse_feed_with_charset,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TITLE: &str = "中文标题：量子计算新进展";
const SUMMARY: &str = "摘要内容，含全角标点。";

fn rss(declaration: &str) -> String {
    format!(
        "{declaration}<rss version=\"2.0\"><channel><title>频道</title>\
         <link>https://example.test/</link><description>d</description>\
         <item><guid>gbk-1</guid><title>{TITLE}</title>\
         <link>https://example.test/1</link><description>{SUMMARY}</description></item>\
         </channel></rss>"
    )
}

fn gbk(text: &str) -> Vec<u8> {
    let (bytes, _, unmappable) = encoding_rs::GBK.encode(text);
    assert!(!unmappable, "fixture text must be representable in GBK");
    let bytes = bytes.into_owned();
    assert!(
        std::str::from_utf8(&bytes).is_err(),
        "the GBK fixture must not be valid UTF-8"
    );
    bytes
}

fn charset(content_type: &str) -> Option<TransportCharset> {
    TransportCharset::from_content_type(content_type)
}

fn first(bytes: &[u8], charset: Option<TransportCharset>) -> (String, Option<String>) {
    let entries = parse_feed_with_charset(bytes, FeedKind::Rss, charset).expect("parses");
    let entry = entries.into_iter().next().expect("one entry");
    (entry.title_raw, entry.summary_raw)
}

#[test]
fn gbk_feed_without_bom_or_declaration_decodes_by_the_header_charset() {
    let body = gbk(&rss(""));
    let (title, summary) = first(&body, charset("application/xml; charset=GBK"));
    assert_eq!(title, TITLE);
    assert_eq!(summary.as_deref(), Some(SUMMARY));

    // Before DR-S5 the parser only saw the bytes: no correct title.
    let without_header = parse_feed(&body, FeedKind::Rss)
        .ok()
        .and_then(|entries| entries.into_iter().next())
        .map(|entry| entry.title_raw);
    assert_ne!(without_header.as_deref(), Some(TITLE));
}

/// The committed fixture (`iconv -f UTF-8 -t GBK`, no BOM, no declaration)
/// that the runtime ingest and replay tests also use.
#[test]
fn gbk_fixture_file_decodes_by_the_header_charset() {
    const GBK_FEED: &[u8] = include_bytes!("fixtures/rss_2.0_gbk_no_declaration.xml");
    // black_box: the compiler already knows the literal is not UTF-8.
    assert!(
        std::str::from_utf8(std::hint::black_box(GBK_FEED)).is_err(),
        "fixture is GBK"
    );
    assert!(
        !GBK_FEED.starts_with(b"<?xml"),
        "fixture has no declaration"
    );
    let (title, summary) = first(GBK_FEED, charset("application/rss+xml; charset=GBK"));
    assert_eq!(title, TITLE);
    assert_eq!(summary.as_deref(), Some(SUMMARY));
}

#[test]
fn header_charset_wins_over_a_conflicting_declaration() {
    // RFC 7303 §3.2: the transport charset outranks the declaration. The
    // converted text must not be decoded again as the declared encoding.
    let body = gbk(&rss("<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?>"));
    let (title, _) = first(&body, charset("text/xml; charset=\"gbk\""));
    assert_eq!(title, TITLE);
}

#[test]
fn bom_wins_over_the_header_charset() {
    let mut body = vec![0xEF, 0xBB, 0xBF];
    body.extend_from_slice(rss("<?xml version=\"1.0\" encoding=\"UTF-8\"?>").as_bytes());
    let (title, _) = first(&body, charset("application/rss+xml; charset=GBK"));
    assert_eq!(title, TITLE);

    // UTF-16 by BOM, header and declaration notwithstanding.
    let mut utf16 = vec![0xFF, 0xFE];
    for unit in rss("<?xml version=\"1.0\" encoding=\"GBK\"?>").encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    let (title, _) = first(&utf16, charset("application/xml; charset=GBK"));
    assert_eq!(title, TITLE);
}

#[test]
fn a_header_charset_the_body_does_not_decode_in_leaves_the_declaration_in_charge() {
    // A server default `charset=utf-8` over a GBK body that declares itself:
    // strict UTF-8 fails, so the declaration decides, as before DR-S5.
    let body = gbk(&rss("<?xml version=\"1.0\" encoding=\"GBK\"?>"));
    let (title, _) = first(&body, charset("application/xml; charset=utf-8"));
    assert_eq!(title, TITLE);
    // And without any header the declaration decides too.
    let (title, _) = first(&body, None);
    assert_eq!(title, TITLE);
}

// ── The mislabelled-UTF-8 exception (header ISO-8859-1 / windows-1252 /
// US-ASCII, declaration UTF-8, valid non-ASCII UTF-8) and its near misses.

fn windows_1252_reading(text: &str) -> String {
    encoding_rs::WINDOWS_1252
        .decode(text.as_bytes())
        .0
        .into_owned()
}

#[test]
fn utf8_feed_mislabelled_latin1_with_a_utf8_declaration_reads_as_utf8() {
    let body = rss("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    for content_type in [
        "application/rss+xml; charset=ISO-8859-1",
        "text/xml; charset=windows-1252",
        "application/xml; charset=US-ASCII",
        "text/xml; charset=latin1",
    ] {
        let (title, summary) = first(body.as_bytes(), charset(content_type));
        assert_eq!(title, TITLE, "{content_type}");
        assert_eq!(summary.as_deref(), Some(SUMMARY), "{content_type}");
    }
}

#[test]
fn near_miss_another_declared_encoding_keeps_the_header() {
    // Header windows-1252, declaration GBK, bytes valid UTF-8: not the
    // exception (the declaration does not say UTF-8), so RFC 7303 applies and
    // the header decodes the bytes.
    let body = rss("<?xml version=\"1.0\" encoding=\"GBK\"?>");
    let (title, _) = first(body.as_bytes(), charset("text/xml; charset=windows-1252"));
    assert_eq!(title, windows_1252_reading(TITLE));
}

#[test]
fn near_miss_no_declaration_keeps_the_header() {
    let body = rss("");
    let (title, _) = first(
        body.as_bytes(),
        charset("application/xml; charset=ISO-8859-1"),
    );
    assert_eq!(title, windows_1252_reading(TITLE));
}

#[test]
fn near_miss_ascii_only_reads_the_same_either_way() {
    // No non-ASCII byte: not the exception; windows-1252 and UTF-8 agree.
    let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><rss version=\"2.0\"><channel>\
                <title>c</title><link>https://example.test/</link><description>d</description>\
                <item><guid>a-1</guid><title>Plain ASCII title</title>\
                <link>https://example.test/a</link></item></channel></rss>";
    let (title, _) = first(
        body.as_bytes(),
        charset("application/xml; charset=ISO-8859-1"),
    );
    assert_eq!(title, "Plain ASCII title");
}

// ── JSON Feed (DR-S5b): JSON is UTF-8 (RFC 8259 §8.1, JSON Feed 1.1); the
// XML charset precedence does not apply to it.

const JSON_TITLE: &str = "Café 咖啡：JSON 标题";

fn json_feed() -> String {
    format!(
        "{{\"version\":\"https://jsonfeed.org/version/1.1\",\"title\":\"频道\",\
         \"items\":[{{\"id\":\"j-1\",\"url\":\"https://example.test/j/1\",\
         \"title\":\"{JSON_TITLE}\",\"content_text\":\"正文\"}}]}}"
    )
}

#[test]
fn json_feed_stays_utf8_under_a_mislabelled_latin1_header() {
    let body = json_feed();
    for kind in [FeedKind::JsonFeed, FeedKind::Rss] {
        // `Rss`: a source configured with the wrong kind, or replay, which
        // has no kind; the parser itself decides JSON vs XML by content.
        let entries = parse_feed_with_charset(
            body.as_bytes(),
            kind,
            charset("application/feed+json; charset=ISO-8859-1"),
        )
        .expect("parses");
        assert_eq!(entries[0].title_raw, JSON_TITLE, "{kind:?}");
    }
}

#[test]
fn json_feed_with_a_utf8_bom_parses_and_ignores_the_header() {
    let mut body = vec![0xEF, 0xBB, 0xBF];
    body.extend_from_slice(json_feed().as_bytes());
    let entries = parse_feed_with_charset(
        &body,
        FeedKind::JsonFeed,
        charset("application/json; charset=GBK"),
    )
    .expect("parses");
    assert_eq!(entries[0].title_raw, JSON_TITLE);
}

#[test]
fn detect_feed_kind_tells_json_from_xml() {
    assert_eq!(detect_feed_kind(json_feed().as_bytes()), FeedKind::JsonFeed);
    assert_eq!(
        detect_feed_kind(b"\xEF\xBB\xBF  {\"version\":1}"),
        FeedKind::JsonFeed
    );
    assert_eq!(detect_feed_kind(rss("").as_bytes()), FeedKind::Rss);
    assert_eq!(
        detect_feed_kind(b"<?xml version=\"1.0\"?><feed/>"),
        FeedKind::Rss
    );
}

#[test]
fn an_unknown_header_charset_is_ignored() {
    let body = gbk(&rss("<?xml version=\"1.0\" encoding=\"GBK\"?>"));
    assert_eq!(charset("application/xml; charset=x-no-such"), None);
    let (title, _) = first(&body, charset("application/xml; charset=x-no-such"));
    assert_eq!(title, TITLE);
}

#[tokio::test]
async fn fetch_carries_the_response_charset_to_parsing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gbk.xml"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/xml; charset=GBK")
                .set_body_bytes(gbk(&rss(""))),
        )
        .mount(&server)
        .await;
    let fetcher = ReqwestFeedFetcher::new(1024 * 1024).expect("fetcher");
    let request = FeedFetchRequest {
        source_id: 7,
        category_key: "ai".to_string(),
        source_key: "gbk".to_string(),
        feed_url: format!("{}/gbk.xml", server.uri()),
        feed_kind: FeedKind::Rss,
        rsshub_access_key: None,
        etag: None,
        last_modified: None,
        timeout: Duration::from_secs(2),
    };

    let raw = fetcher.fetch_raw(&request).await.expect("fetch_raw");
    assert_eq!(
        raw.content_type.as_deref(),
        Some("application/xml; charset=GBK")
    );
    assert_eq!(
        raw.transport_charset().map(TransportCharset::name),
        Some("GBK")
    );

    let response = fetcher.fetch(&request).await.expect("fetch");
    assert_eq!(response.entries[0].title_raw, TITLE);
}
