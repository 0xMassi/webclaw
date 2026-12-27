//! Crawler configuration, result records, streaming sink, and checkpoint state.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::client::FetchConfig;

/// Controls crawl scope, depth, concurrency, and politeness.
#[derive(Debug, Clone)]
pub struct CrawlConfig {
    /// Fetch configuration (browser profile, proxy, timeout, etc.)
    pub fetch: FetchConfig,
    /// How deep to follow links. 1 = only immediate links from seed page.
    pub max_depth: usize,
    /// Cap on total pages fetched (including the seed). `None` = no cap:
    /// crawl until the frontier is exhausted, cancelled, or the caller stops
    /// consuming.
    ///
    /// A page cap is a *policy* choice — quota, budget, patience — and belongs
    /// to whoever is paying for the crawl, not to the engine. Callers that need
    /// one set it; callers that want the whole site pass `None`. Pair `None`
    /// with [`stream_only`](Self::stream_only) so memory stays flat.
    pub max_pages: Option<usize>,
    /// Max concurrent in-flight requests. Reading a new host's robots.txt
    /// takes one of these places, and only that host's pages wait for it.
    pub concurrency: usize,
    /// Minimum time between the starts of two requests to the same host
    /// (host and port, `http://` and `https://` together), shared by all
    /// workers. Each host is paced on its own, so a slow host never holds
    /// back another, and `concurrency` still caps the requests in flight
    /// across all hosts. A robots.txt `Crawl-delay` raises it for its host,
    /// up to 30 seconds. While robots.txt is respected, every redirect hop
    /// is a request of its own and is spaced too; without it the client
    /// follows redirects inside one fetch and those hops are not spaced.
    /// The first page waits one interval after the start host's robots.txt
    /// and sitemap requests, which are not spaced among themselves, and the
    /// one robots.txt request to each other host is not spaced.
    /// `Duration::ZERO` means no spacing.
    pub delay: Duration,
    /// Only follow URLs whose path starts with this prefix (e.g. "/docs/").
    pub path_prefix: Option<String>,
    /// Seed BFS frontier from sitemap discovery before crawling.
    pub use_sitemap: bool,
    /// Glob patterns for paths to include. If non-empty, only matching URLs are crawled.
    /// E.g. `["/api/*", "/guides/*"]` -- matched against the URL path.
    pub include_patterns: Vec<String>,
    /// Glob patterns for paths to exclude. Checked after include_patterns.
    /// E.g. `["/changelog/*", "/blog/*"]` -- matching URLs are skipped.
    pub exclude_patterns: Vec<String>,
    /// Follow links on subdomains of the seed domain (e.g. blog.example.com
    /// when crawling example.com). Default: false (same-origin only).
    pub allow_subdomains: bool,
    /// Follow links to entirely different domains. Default: false.
    /// When true, the crawler becomes cross-origin. Use with caution.
    pub allow_external_links: bool,
    /// Optional channel sender for streaming per-page results as they complete.
    /// When set, each `PageResult` is sent on this channel immediately after extraction.
    pub progress_tx: Option<tokio::sync::broadcast::Sender<PageResult>>,
    /// When set to `true`, the crawler breaks out of the main loop early.
    /// Callers (e.g. a Ctrl+C handler) can flip this to request graceful cancellation.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Drop each `PageResult` after reporting it instead of collecting it into
    /// [`CrawlResult::pages`].
    ///
    /// This is what makes a large crawl possible at all. Retention is O(pages ×
    /// page size), and an extracted page runs to ~90 KB, so a 5 000-page crawl
    /// holds roughly 440 MB and a 50 000-page crawl roughly 4.4 GB — the crawl
    /// only returns once it is finished, so that is all live at once. The page
    /// ceiling exists to bound that, not because the crawl itself cannot go
    /// further.
    ///
    /// Set this with [`progress_tx`](Self::progress_tx) to stream results to
    /// the consumer as they complete and keep peak memory flat regardless of
    /// page count. `total`/`ok`/`errors` are still counted, so the summary is
    /// unaffected; only `pages` comes back empty.
    ///
    /// Defaults to `false`, so existing callers keep collecting.
    pub stream_only: bool,
    /// Skip URLs that the site's robots.txt disallows for webclaw, and honour
    /// its `Crawl-delay`. Defaults to `true`.
    pub respect_robots: bool,
    /// While crawling, write the crawl state to this file about once a second,
    /// so a crash or kill can resume from it via [`super::Crawler::load_state`].
    /// Pages still in flight are saved back into the frontier. When each host
    /// was last requested is not saved, so a resumed crawl starts each host's
    /// [`delay`](Self::delay) spacing afresh.
    pub checkpoint: Option<std::path::PathBuf>,
    /// Called for every finished page, in order, before the page counts as
    /// done in a checkpoint. Unlike `progress_tx` it never drops a page, so
    /// output written here survives a crash together with the checkpoint.
    pub on_page: Option<PageSink>,
    /// A question to crawl for. Links are fetched best match first, scored
    /// by the question's words in their text, URL path and surrounding block
    /// and by how well the page linking to them answers it; ties go to the
    /// shallower link. Each page gets a [`PageResult::relevance`] and keeps
    /// only the parts that answer the question, as with
    /// [`webclaw_core::focus_extraction`]. The first 32 distinct words of the
    /// question count, and a query without letters or digits counts as none.
    pub query: Option<String>,
    /// With a [`query`](Self::query), stop starting new pages once a page
    /// rated at least 0.8 has been fetched and the 8 pages fetched after it
    /// rated no higher. Pages already in flight still finish, and
    /// [`max_pages`](Self::max_pages) still caps the crawl. [`super::Crawler::new`]
    /// refuses it without a query that has a letter or digit.
    pub stop_when_answered: bool,
}

/// A callback that receives each finished page; see [`CrawlConfig::on_page`].
#[derive(Clone)]
pub struct PageSink(pub Arc<dyn Fn(&PageResult) + Send + Sync>);

impl std::fmt::Debug for PageSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PageSink")
    }
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            fetch: FetchConfig::default(),
            max_depth: 1,
            max_pages: Some(50),
            concurrency: 5,
            delay: Duration::from_millis(100),
            path_prefix: None,
            use_sitemap: false,
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            allow_subdomains: false,
            allow_external_links: false,
            progress_tx: None,
            cancel_flag: None,
            stream_only: false,
            respect_robots: true,
            checkpoint: None,
            on_page: None,
            query: None,
            stop_when_answered: false,
        }
    }
}

/// Aggregated results from a crawl run.
#[derive(Debug, Serialize, Deserialize)]
pub struct CrawlResult {
    pub pages: Vec<PageResult>,
    pub total: usize,
    pub ok: usize,
    pub errors: usize,
    /// URLs left unfetched because robots.txt disallows them.
    #[serde(default)]
    pub skipped_by_robots: usize,
    pub elapsed_secs: f64,
    /// URLs visited during this crawl (for resume state).
    #[serde(skip)]
    pub visited: HashSet<String>,
    /// Remaining frontier when crawl was cancelled (for resume state).
    #[serde(skip)]
    pub remaining_frontier: Vec<(String, usize)>,
}

/// Outcome of extracting a single page during the crawl.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageResult {
    pub url: String,
    pub depth: usize,
    pub extraction: Option<webclaw_core::ExtractionResult>,
    pub error: Option<String>,
    #[serde(skip)]
    pub elapsed: Duration,
    /// How well the page answers [`CrawlConfig::query`], from 0 to 1. Set
    /// only when the crawl has a query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f64>,
}

/// Serializable crawl state for resume after Ctrl+C cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrawlState {
    pub seed_url: String,
    pub visited: Vec<String>,
    pub frontier: Vec<(String, usize)>,
    pub completed_pages: usize,
    pub max_pages: usize,
    pub max_depth: usize,
    /// Priority of each frontier URL in a query crawl, so a resumed crawl
    /// keeps its order.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub scores: HashMap<String, f64>,
    /// The query those scores answer. A resume with another query, or none,
    /// ignores them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// In a query crawl, the best page rating so far and the pages finished
    /// since, so a resume with [`CrawlConfig::stop_when_answered`] stops
    /// where the crawl would have stopped without the interruption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub best_relevance: Option<(f64, usize)>,
}
