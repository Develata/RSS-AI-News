//! Feed fetching and parsing.

pub mod charset;
pub mod error;
pub mod fetcher;
pub mod parser;

pub use charset::{TransportCharset, detect_feed_kind};
pub use error::FeedError;
pub use fetcher::{FeedFetcher, ReqwestFeedFetcher};
pub use parser::{parse_feed, parse_feed_with_charset};

pub use rss_ai_news_domain::dto::feed::{
    DedupResult, FeedEntryMeta, FeedFetchRequest, FeedFetchResponse,
};
