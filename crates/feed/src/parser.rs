//! feed-rs adapter to domain DTOs.

use std::io::Cursor;

use rss_ai_news_domain::dto::feed::FeedEntryMeta;
use rss_ai_news_domain::state::FeedKind;
use time::OffsetDateTime;

use crate::charset::{TransportCharset, parser_input};
use crate::error::FeedError;

/// [`parse_feed_with_charset`] without a transport charset (BOM, then the XML
/// declaration, else UTF-8).
pub fn parse_feed(bytes: &[u8], feed_kind: FeedKind) -> Result<Vec<FeedEntryMeta>, FeedError> {
    parse_feed_with_charset(bytes, feed_kind, None)
}

/// Parse a feed body. `charset` is the response's `Content-Type` charset
/// ([`TransportCharset::from_content_type`]); the document's encoding follows
/// RFC 7303 §3.2: BOM, then `charset`, then the XML declaration, else UTF-8
/// (DR-S5, see [`crate::charset`]).
pub fn parse_feed_with_charset(
    bytes: &[u8],
    feed_kind: FeedKind,
    charset: Option<TransportCharset>,
) -> Result<Vec<FeedEntryMeta>, FeedError> {
    let _ = feed_kind;
    let input = parser_input(bytes, charset);
    let feed = feed_rs::parser::parse(Cursor::new(input.as_ref())).map_err(|error| {
        FeedError::ParseFailed {
            reason: error.to_string(),
        }
    })?;

    let mut entries = Vec::with_capacity(feed.entries.len());
    for entry in feed.entries {
        let Some(article_link) = article_link(&entry.links) else {
            tracing::debug!(feed_entry_uid = %entry.id, "skip feed entry without link");
            continue;
        };

        let link_raw = article_link.href.clone();
        let title_raw = entry
            .title
            .map(|title| title.content)
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| link_raw.clone());

        entries.push(FeedEntryMeta {
            feed_entry_uid: entry.id,
            title_raw,
            link_raw,
            // atom 的正文可能放在 <summary> 或 <content>（GitHub releases.atom
            // 只有 <content>）。优先 <summary>，缺失则回退到**文本类** <content>，
            // 否则正文在 readability 失败时无从兜底而整条 failed。RSS 的
            // <description> 经 feed-rs 映射到 summary，行为不变。
            summary_raw: entry
                .summary
                .map(|summary| summary.content)
                .or_else(|| entry.content.and_then(textual_content_body)),
            published_at: entry
                .published
                .or(entry.updated)
                .and_then(|dt| OffsetDateTime::from_unix_timestamp(dt.timestamp()).ok()),
        });
    }

    Ok(entries)
}

/// The entry's article URL among its links. Atom entries may list `self`,
/// `enclosure`, `related`… before the article: prefer `rel="alternate"` (a
/// missing `rel` means alternate, and the IANA IRI form is the same relation,
/// RFC 4287 §4.2.7.2), among those an HTML
/// one; without any alternate, the first HTML link; else the first link.
/// RSS and JSON Feed entries carry a single rel-less link, so they are
/// unaffected.
fn article_link(links: &[feed_rs::model::Link]) -> Option<&feed_rs::model::Link> {
    let is_alternate =
        |link: &&feed_rs::model::Link| link.rel.as_deref().is_none_or(is_alternate_rel);
    let is_html = |link: &&feed_rs::model::Link| {
        link.media_type.as_deref().is_some_and(|media_type| {
            let essence = media_type
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            essence == "text/html" || essence == "application/xhtml+xml"
        })
    };
    links
        .iter()
        .filter(is_alternate)
        .find(is_html)
        .or_else(|| links.iter().find(is_alternate))
        .or_else(|| links.iter().find(is_html))
        .or_else(|| links.first())
}

/// `rel` names the `alternate` relation (R2-S13): the registered name
/// (case-insensitive) or its RFC 4287 §4.2.7.2 IRI
/// `http://www.iana.org/assignments/relation/alternate` (scheme and host
/// case-insensitive, path exact, RFC 3986 §6.2.2.1).
fn is_alternate_rel(rel: &str) -> bool {
    const IANA: &str = "http://www.iana.org/";
    let rel = rel.trim();
    if rel.eq_ignore_ascii_case("alternate") {
        return true;
    }
    rel.len() > IANA.len()
        && rel.is_char_boundary(IANA.len())
        && rel[..IANA.len()].eq_ignore_ascii_case(IANA)
        && &rel[IANA.len()..] == "assignments/relation/alternate"
}

/// 仅当 atom `<content>` 是文本/HTML/XML 类型时返回其 body 作为摘要回退。
///
/// 非文本 content（`image/*` 的 base64、`application/json`、`application/octet-stream`
/// 等）的 body 不是可读正文，若直接写入 `summary_raw` 会被 `summary_fallback`
/// 当作 fallback 文章持久化，污染数据。按 `content_type` 过滤是必要的边界校验。
fn textual_content_body(content: feed_rs::model::Content) -> Option<String> {
    let is_textual = {
        // 先归一化媒体类型：去掉参数（"; charset=..."）再小写，规避大小写
        // 与参数导致 application/xhtml+xml 这类合法文本被误判为非文本。
        let essence = content
            .content_type
            .as_str()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        essence.starts_with("text/") || essence.ends_with("/xml") || essence.ends_with("+xml")
    };
    is_textual.then_some(content.body).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS_MINIMAL: &[u8] = include_bytes!("../tests/fixtures/rss_2.0_minimal.xml");
    const ATOM_MINIMAL: &[u8] = include_bytes!("../tests/fixtures/atom_minimal.xml");
    const JSON_FEED_MINIMAL: &[u8] = include_bytes!("../tests/fixtures/json_feed_minimal.json");

    #[test]
    fn parses_rss_2_minimal_fixture() {
        let entries = parse_feed(RSS_MINIMAL, FeedKind::Rss).expect("RSS should parse");

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].feed_entry_uid, "rss-1");
        assert_eq!(entries[0].title_raw, "RSS item 1");
        assert_eq!(entries[0].link_raw, "https://example.com/rss/1");
        assert!(entries[0].published_at.is_some());
        assert_eq!(entries[2].feed_entry_uid, "rss-3");
    }

    #[test]
    fn parses_atom_minimal_fixture() {
        let entries = parse_feed(ATOM_MINIMAL, FeedKind::Atom).expect("Atom should parse");

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].feed_entry_uid, "atom-1");
        assert_eq!(entries[0].title_raw, "Atom entry 1");
        assert_eq!(entries[0].link_raw, "https://example.com/atom/1");
        assert_eq!(entries[1].summary_raw.as_deref(), Some("Atom summary 2"));
    }

    #[test]
    fn parses_json_feed_minimal_fixture() {
        let entries =
            parse_feed(JSON_FEED_MINIMAL, FeedKind::JsonFeed).expect("JSON feed should parse");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].feed_entry_uid, "json-1");
        assert_eq!(entries[0].title_raw, "JSON item 1");
        assert_eq!(entries[0].link_raw, "https://example.com/json/1");
    }

    #[test]
    fn atom_alternate_rel_iri_counts_as_alternate() {
        // R2-S13: RFC 4287 §4.2.7.2 — a registered name equals the IANA IRI
        // `http://www.iana.org/assignments/relation/<name>`. An HTML `self`
        // link listed first must not win over the IRI-form alternate.
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>IRI</title>
  <entry>
    <id>iri-1</id>
    <title>x</title>
    <link rel="self" type="text/html" href="https://example.com/self"/>
    <link rel="http://www.iana.org/assignments/relation/alternate" type="text/html" href="https://example.com/article"/>
  </entry>
</feed>"#;

        let entries = parse_feed(atom, FeedKind::Atom).expect("atom should parse");

        assert_eq!(entries[0].link_raw, "https://example.com/article");
    }

    #[test]
    fn rel_alternate_forms() {
        for rel in [
            "alternate",
            " Alternate ",
            "http://www.iana.org/assignments/relation/alternate",
            "HTTP://WWW.IANA.ORG/assignments/relation/alternate",
        ] {
            assert!(is_alternate_rel(rel), "{rel}");
        }
        for rel in [
            "self",
            "http://www.iana.org/assignments/relation/self",
            "http://www.iana.org/assignments/relation/Alternate",
            "https://example.com/alternate",
        ] {
            assert!(!is_alternate_rel(rel), "{rel}");
        }
    }

    #[test]
    fn atom_content_falls_back_to_summary_raw_when_summary_absent() {
        // GitHub releases.atom 把 release notes 放在 <content>、没有 <summary>。
        // 解析器必须把 <content> 映射进 summary_raw，否则 readability 失败时
        // 无摘要可兜底 → 整条 failed（生产 sglang 10/10 即此症状）。
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
    <id>tag:github.com,2008:Repository/1/v1.0</id>
    <title>v1.0</title>
    <link rel="alternate" type="text/html" href="https://github.com/x/y/releases/tag/v1.0"/>
    <content type="html">&lt;p&gt;Release notes body&lt;/p&gt;</content>
  </entry>
</feed>"#;

        let entries = parse_feed(atom, FeedKind::Atom).expect("atom should parse");

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].summary_raw.as_deref(),
            Some("<p>Release notes body</p>"),
            "summary_raw must fall back to <content> when <summary> is absent"
        );
    }

    #[test]
    fn atom_textual_content_with_charset_param_is_used_as_summary_raw() {
        // 带 charset 参数的合法 XHTML content type 必须仍被识别为文本（归一化
        // 去参数后判断），否则摘要回退会漏掉这类条目（codex 第二轮 P2）。
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Xhtml</title>
  <entry>
    <id>xhtml-1</id>
    <title>x</title>
    <link rel="alternate" type="text/html" href="https://example.com/x"/>
    <content type="application/xhtml+xml; charset=utf-8">&lt;p&gt;Xhtml body&lt;/p&gt;</content>
  </entry>
</feed>"#;

        let entries = parse_feed(atom, FeedKind::Atom).expect("atom should parse");

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].summary_raw.as_deref(),
            Some("<p>Xhtml body</p>"),
            "textual content type with parameters must still populate summary_raw"
        );
    }

    #[test]
    fn atom_non_textual_content_is_not_used_as_summary_raw() {
        // 非文本 content（这里 application/json）不是可读正文：必须拒绝，
        // 否则会被 summary_fallback 当成 fallback 文章持久化（codex P2）。
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Binary</title>
  <entry>
    <id>bin-1</id>
    <title>blob</title>
    <link rel="alternate" type="text/html" href="https://example.com/blob"/>
    <content type="application/json">{"not":"an article"}</content>
  </entry>
</feed>"#;

        let entries = parse_feed(atom, FeedKind::Atom).expect("atom should parse");

        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].summary_raw, None,
            "non-textual <content> must not populate summary_raw"
        );
    }

    /// A9: the article link is the `alternate` link (a missing `rel` means
    /// alternate, RFC 4287 §4.2.7.2), not whichever `<link>` comes first.
    #[test]
    fn atom_prefers_alternate_link_over_self_and_enclosure() {
        let atom = br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Links</title>
  <entry>
    <id>links-1</id>
    <title>explicit alternate</title>
    <link rel="self" type="application/atom+xml" href="https://example.com/entries/1.atom"/>
    <link rel="enclosure" type="audio/mpeg" href="https://cdn.example.com/1.mp3"/>
    <link rel="alternate" type="text/html" href="https://example.com/posts/1"/>
  </entry>
  <entry>
    <id>links-2</id>
    <title>implicit alternate</title>
    <link rel="self" href="https://example.com/entries/2.atom"/>
    <link href="https://example.com/posts/2"/>
  </entry>
  <entry>
    <id>links-3</id>
    <title>html alternate wins over other alternates</title>
    <link rel="alternate" type="application/pdf" href="https://example.com/posts/3.pdf"/>
    <link rel="alternate" type="text/html" href="https://example.com/posts/3"/>
  </entry>
  <entry>
    <id>links-4</id>
    <title>no alternate: html, else first</title>
    <link rel="self" href="https://example.com/entries/4.atom"/>
    <link rel="related" type="text/html" href="https://example.com/posts/4"/>
  </entry>
  <entry>
    <id>links-5</id>
    <title>only self</title>
    <link rel="self" href="https://example.com/entries/5.atom"/>
  </entry>
</feed>"#;

        let entries = parse_feed(atom, FeedKind::Atom).expect("atom should parse");
        let links: Vec<&str> = entries.iter().map(|e| e.link_raw.as_str()).collect();

        assert_eq!(
            links,
            [
                "https://example.com/posts/1",
                "https://example.com/posts/2",
                "https://example.com/posts/3",
                "https://example.com/posts/4",
                "https://example.com/entries/5.atom",
            ]
        );
    }

    #[test]
    fn damaged_xml_returns_parse_failed() {
        let err = parse_feed(b"<rss><channel><item>", FeedKind::Rss)
            .expect_err("damaged XML should fail");

        assert!(matches!(err, FeedError::ParseFailed { .. }));
    }

    #[test]
    fn empty_feed_returns_empty_entries() {
        let entries = parse_feed(
            b"<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>x</title><link>https://example.com/</link><description>x</description></channel></rss>",
            FeedKind::Rss,
        )
        .expect("empty feed should parse");

        assert!(entries.is_empty());
    }
}
