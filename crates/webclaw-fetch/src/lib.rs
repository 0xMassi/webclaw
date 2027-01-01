//! webclaw-fetch: HTTP client layer with browser TLS fingerprint impersonation.
//! Uses wreq (BoringSSL) for browser-grade TLS + HTTP/2 fingerprinting.
//! Automatically detects PDF responses and delegates to webclaw-pdf.
#![cfg_attr(
    not(test),
    deny(clippy::exit, clippy::panic, clippy::unwrap_used, clippy::expect_used)
)]

#[macro_use]
mod macros;

#[cfg(feature = "browser")]
mod actions;
mod block;
pub mod browser;
mod cache;
pub mod client;
pub mod cloud;
pub mod crawler;
pub mod document;
pub mod error;
pub mod failure;
pub mod fetcher;
mod html_entities;
pub mod linkedin;
pub mod liveness;
pub mod locale;
pub mod map;
mod open_files;
pub mod progress;
pub mod proxy;
pub mod reddit;
#[cfg(feature = "browser")]
pub mod render;
pub mod robots;
pub mod search;
pub mod sitemap;
pub mod stylesheets;
pub mod tls;
pub mod transfer;
pub mod url_security;
pub mod warc;
mod xml;
pub mod youtube;

pub use block::Block;
pub use browser::BrowserProfile;
pub use client::{BatchExtractResult, BatchResult, FetchClient, FetchConfig, FetchResult};
pub use crawler::{CrawlConfig, CrawlResult, CrawlState, Crawler, PageResult, PageSink};
pub use error::FetchError;
pub use failure::Failure;
pub use fetcher::Fetcher;
pub use http::HeaderMap;
pub use liveness::{SiteCheck, SiteStatus, check_site};
pub use locale::{accept_language_for_tld, accept_language_for_url};
pub use map::{IndexLookup, MapOptions, SiteMap, common_crawl_urls, discover_urls, map_site};
pub use open_files::raise_open_file_limit;
pub use progress::{PROGRESS_INTERVAL, with_progress};
pub use proxy::{parse_proxy_file, parse_proxy_line};
pub use search::{SearchOptions, SearchResult, parse_serper_organic, search};
pub use sitemap::SitemapEntry;
pub use stylesheets::enrich_html_with_stylesheets;
pub use webclaw_pdf::{PdfError, PdfMode};
