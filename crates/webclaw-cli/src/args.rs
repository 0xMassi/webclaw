//! CLI argument definitions, subcommands, and flag value enums.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use webclaw_fetch::BrowserProfile;
use webclaw_pdf::PdfMode;

/// Fetch a URL and extract content, handling PDF detection automatically.
/// Falls back to cloud API when bot protection or JS rendering is detected.
pub(crate) const BROWSER_BUILD: bool = cfg!(feature = "browser");
pub(crate) const VERSION: &str = if BROWSER_BUILD {
    concat!(env!("CARGO_PKG_VERSION"), " +browser")
} else {
    env!("CARGO_PKG_VERSION")
};

#[derive(Parser)]
#[command(name = "webclaw", about = "Extract web content for LLMs", version = VERSION)]
pub(crate) struct Cli {
    /// Optional subcommand. When omitted, the CLI falls back to the
    /// traditional flag-based flow (URL + --format, --crawl, etc.).
    /// Subcommands are used for flows that don't fit that model.
    #[command(subcommand)]
    pub(crate) command: Option<Commands>,

    /// URLs to fetch (multiple allowed)
    #[arg()]
    pub(crate) urls: Vec<String>,

    /// File with URLs (one per line)
    #[arg(long)]
    pub(crate) urls_file: Option<String>,

    /// Assert that the URL has been handled for shell escaping. Suppresses
    /// the URL-truncation stderr warning. Use when the URL is intentionally
    /// passed with an empty/keyless query (e.g. legacy CGI) or when a
    /// trailing `&` is genuinely part of the URL. The URL is fetched as-is
    /// (no extra normalization beyond the standard scheme prepend).
    #[arg(long)]
    pub(crate) url_encoded: bool,

    /// Output format (markdown, json, text, llm, html)
    #[arg(short, long, default_value = "markdown")]
    pub(crate) format: OutputFormat,

    /// Browser to impersonate
    #[arg(short, long, default_value = "chrome")]
    pub(crate) browser: Browser,

    /// Proxy URL (http://user:pass@host:port or https://host:port)
    #[arg(short, long, env = "WEBCLAW_PROXY", hide_env_values = true)]
    pub(crate) proxy: Option<String>,

    /// File with proxies (host:port:user:pass, one per line). Rotates per request.
    #[arg(long, env = "WEBCLAW_PROXY_FILE", hide_env_values = true)]
    pub(crate) proxy_file: Option<String>,

    /// Request timeout in seconds
    #[arg(short, long, default_value = "30")]
    pub(crate) timeout: u64,

    /// Keep fetched pages on disk and reuse them on later runs instead of
    /// fetching again, in WEBCLAW_CACHE_DIR or ~/.cache/webclaw. Entries never
    /// expire; delete the directory to refresh
    #[arg(long)]
    pub(crate) cache: bool,

    /// Render pages in a local Chrome. auto renders only pages whose content needs JavaScript; needs a build with the `browser` feature
    #[arg(long, value_enum, default_value_t = RenderMode::Auto)]
    pub(crate) render: RenderMode,

    /// Render with an already running browser at this DevTools endpoint (ws://... or http://host:port) instead of launching Chrome
    #[arg(long)]
    pub(crate) cdp_url: Option<String>,

    /// Keep the local browser's cookies, local storage and IndexedDB in this
    /// directory, created when missing, so a login carries over to later
    /// runs. Web pages then load in the browser with the profile's cookies,
    /// and --cookie and --cookie-file cookies are saved in the profile. One
    /// run at a time per directory; use a directory of its own, not your
    /// everyday Chrome profile
    #[arg(long, value_name = "DIR", conflicts_with = "cdp_url")]
    pub(crate) browser_profile: Option<PathBuf>,

    /// When rendering, also wait until an element matching this CSS selector exists
    #[arg(long)]
    pub(crate) wait_for: Option<String>,

    /// Get past Cloudflare challenge pages in a local Chrome: render a page
    /// that comes back as one, wait for it to clear or click its checkbox,
    /// and read the page it leads to. Later pages of that site are fetched
    /// with the clearance cookie it got. A Turnstile checkbox in any page
    /// that gets rendered is clicked too. Needs a build with the `browser`
    /// feature
    #[arg(long, conflicts_with_all = ["screenshot", "save_pdf", "save_mhtml"])]
    pub(crate) solve: bool,

    /// When rendering a page for its content, skip these resources: a comma
    /// list of images, fonts and media, or none. Screenshots and PDFs
    /// load everything
    #[arg(long, value_name = "TYPES", conflicts_with_all = ["screenshot", "save_pdf", "save_mhtml"])]
    pub(crate) block: Option<webclaw_fetch::Block>,

    /// Steps to run in the local browser once the page has loaded, before it
    /// is read, in the hosted API's format: a JSON array, or @FILE to read
    /// one, e.g. '[{"type": "click", "selector": "button.more", "repeat":
    /// 10}]'. Steps: click, type, press, scroll, wait, waitForSelector and
    /// executeJavascript; see the README. The values of executeJavascript
    /// steps come back as js_results: in the output with -f json, on stderr
    /// otherwise. Renders the page even with --render auto
    #[arg(long, value_name = "JSON", conflicts_with_all = ["crawl", "watch", "map", "brand", "cloud"])]
    pub(crate) actions: Option<String>,

    /// Scroll to the end of the page in the local browser, again and again
    /// until it stops growing, at most TIMES times (default 20, or
    /// --scroll=50), before reading it. Runs before --actions
    #[arg(
        long,
        value_name = "TIMES",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "20",
        conflicts_with_all = ["crawl", "watch", "map", "brand", "cloud"]
    )]
    pub(crate) scroll: Option<u32>,

    /// Extract from local HTML file instead of fetching
    #[arg(long)]
    pub(crate) file: Option<String>,

    /// Read HTML from stdin
    #[arg(long)]
    pub(crate) stdin: bool,

    /// Include metadata in output (always included in JSON)
    #[arg(long)]
    pub(crate) metadata: bool,

    /// Output raw fetched HTML instead of extracting
    #[arg(long)]
    pub(crate) raw_html: bool,

    /// Keep only the parts of the page that answer this question, under their
    /// headings. With --crawl, also follow the links most likely to answer it
    /// first and list pages best match first. With --map, list URLs best match
    /// first by the words in their paths
    #[arg(long, value_name = "QUESTION", conflicts_with = "watch")]
    pub(crate) query: Option<String>,

    /// Print the page as chunks for retrieval, one JSON object per line (one
    /// JSON array with -f json) with url, index, heading_path, tokens and
    /// markdown text. Paragraphs, lists, tables and code blocks stay whole;
    /// each chunk stays under about this many tokens. Works with several URLs
    /// and --crawl (chunks per page)
    #[arg(long, value_name = "TOKENS", value_parser = clap::value_parser!(u32).range(1..),
          conflicts_with_all = ["select", "xpath", "find_text", "find_regex", "tables", "screenshot", "save_pdf", "save_mhtml", "output_dir", "metadata", "watch", "diff_with", "brand", "map", "raw_html", "extract_json", "extract_prompt", "summarize", "research"])]
    pub(crate) chunk: Option<u32>,

    /// With --chunk, start each chunk with up to this many tokens from the end
    /// of the one before (at most half the chunk size)
    #[arg(long, value_name = "TOKENS", requires = "chunk", default_value_t = 0)]
    pub(crate) chunk_overlap: u32,

    /// Move link and image URLs out of the markdown into a numbered
    /// Links list at the end: `[text](url)` becomes `text[^1]`, and a URL
    /// used twice keeps one number. Applies to -f markdown and to the
    /// markdown inside -f json and jsonl, for one URL, several or --crawl
    #[arg(long, conflicts_with_all = ["chunk", "raw_html", "capture_network", "select", "xpath", "find_text", "find_regex", "tables", "screenshot", "save_pdf", "watch", "diff_with", "brand", "map", "extract_json", "extract_prompt", "summarize", "research"])]
    pub(crate) citations: bool,

    /// Print what a CSS selector picks as a JSON array. End it in `::text`
    /// (the default), `::attr(NAME)` or `::html`, e.g. "h3 a::attr(href)"
    #[arg(long, value_name = "SELECTOR", group = "pick")]
    pub(crate) select: Option<String>,

    /// Print what an XPath 1.0 expression picks as a JSON array: element and
    /// text values as text, attributes as values, e.g. "//h3/a/@title"
    #[arg(long, value_name = "EXPRESSION", group = "pick")]
    pub(crate) xpath: Option<String>,

    /// Print the page's data tables as JSON: caption, headers and rows of
    /// cell text. Layout tables are skipped
    #[arg(
        long,
        group = "pick",
        conflicts_with_all = ["similar", "fields", "exact", "case_sensitive", "crawl", "watch", "map"]
    )]
    pub(crate) tables: bool,

    /// Print the deepest elements whose text contains TEXT, any case, as a
    /// JSON array of {"selector", "text"}, each with a CSS path to the element
    #[arg(long, value_name = "TEXT", groups = ["pick", "find"])]
    pub(crate) find_text: Option<String>,

    /// Like --find-text with a regular expression, e.g. "^£\d+\.\d\d$"
    #[arg(long, value_name = "REGEX", groups = ["pick", "find"])]
    pub(crate) find_regex: Option<String>,

    /// With --find-text, match the whole text instead of a part of it
    #[arg(long, requires = "find_text", conflicts_with_all = ["select", "xpath", "find_regex"])]
    pub(crate) exact: bool,

    /// With --find-text or --find-regex, match letter case
    #[arg(long, requires = "find")]
    pub(crate) case_sensitive: bool,

    /// Use the first element --select, --xpath, --find-text or --find-regex
    /// picks as an example and print every element like it, with one CSS
    /// selector that picks them all: {"selector", "matches"}
    #[arg(long, requires = "pick")]
    pub(crate) similar: bool,

    /// With --select, --xpath or --similar, print one JSON object per match
    /// instead: NAME=SELECTOR run inside each match (repeatable), e.g. `--field
    /// price=.price_color`, or with --xpath `--field "price=.//p[@class='price_color']"`.
    /// With --similar the fields are CSS and the output is {"selector", "records"}
    #[arg(long = "field", value_name = "NAME=SELECTOR", requires = "pick")]
    pub(crate) fields: Vec<String>,

    /// Save a 1280x720 screenshot of the rendered page to this file, JPEG
    /// when it ends in .jpg or .jpeg, PNG otherwise. Needs the `browser` feature
    #[arg(long, value_name = "FILE", conflicts_with_all = ["pick", "crawl", "watch", "map", "format", "summarize", "cloud", "output_dir", "diff_with", "brand", "raw_html", "pdf_mode", "metadata", "query", "extract_json", "extract_prompt", "research", "include", "exclude", "only_main_content", "stdin", "file"])]
    pub(crate) screenshot: Option<PathBuf>,

    /// With --screenshot, capture the whole scrollable page
    #[arg(long, requires = "screenshot")]
    pub(crate) full_page: bool,

    /// Render the page in the local browser and print the responses it
    /// loaded as a JSON array instead of the page: url, method, status,
    /// resource type, MIME type, request headers and the body of text
    /// responses. PATTERN is a regular expression the URL must match, given
    /// with an equals sign: --capture-network=/api/. With --actions or
    /// --scroll, the steps run first, so the responses they trigger are
    /// captured too. Needs the `browser` feature
    #[arg(
        long,
        value_name = "PATTERN",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        conflicts_with_all = [
            "pick", "crawl", "watch", "map", "screenshot", "save_pdf", "save_mhtml", "brand", "raw_html", "cloud",
            "format", "query", "chunk", "include", "exclude", "only_main_content", "metadata"
        ]
    )]
    pub(crate) capture_network: Option<String>,

    /// With --capture-network, the resource types to keep: a comma list such
    /// as xhr,fetch (the default), document, script, or all
    #[arg(long, value_name = "TYPES", requires = "capture_network")]
    pub(crate) capture_types: Option<String>,

    /// With --capture-network, also keep request headers that carry
    /// credentials, such as Authorization or API keys
    #[arg(long, requires = "capture_network")]
    pub(crate) capture_credentials: bool,

    /// Save the rendered page as a PDF to this file (- for stdout), every
    /// page of it, as the browser prints it. Needs the `browser` feature
    #[arg(long, value_name = "FILE", conflicts_with_all = ["pick", "crawl", "watch", "map", "screenshot", "format", "summarize", "cloud", "output_dir", "diff_with", "brand", "raw_html", "pdf_mode", "metadata", "query", "extract_json", "extract_prompt", "research", "include", "exclude", "only_main_content", "stdin", "file"])]
    pub(crate) save_pdf: Option<PathBuf>,

    /// Save the rendered page as MHTML to this file (- for stdout): one file
    /// with the page and the images, styles and frames it loaded, which a
    /// browser opens offline. Needs the `browser` feature
    #[arg(long, value_name = "FILE", conflicts_with_all = ["pick", "crawl", "watch", "map", "screenshot", "save_pdf", "paper", "landscape", "print_background", "scale", "full_page", "capture_types", "capture_credentials", "format", "summarize", "cloud", "output_dir", "diff_with", "brand", "raw_html", "pdf_mode", "metadata", "query", "extract_json", "extract_prompt", "research", "include", "exclude", "only_main_content", "stdin", "file"])]
    pub(crate) save_mhtml: Option<PathBuf>,

    /// Also keep every HTTP response webclaw fetches, with its request, in
    /// this WARC file, the web archive format (ISO 28500), gzipped record by
    /// record when FILE ends in .gz. Works with one URL, several, and
    /// --crawl. Records are written as they arrive, so a stopped crawl keeps
    /// what it fetched, and a FILE that exists is added to, each run starting
    /// with its own warcinfo record. Pages a browser renders are not in it:
    /// use --save-mhtml for those
    #[arg(long, value_name = "FILE", conflicts_with_all = ["cache", "cloud", "stdin", "file", "screenshot", "save_pdf", "save_mhtml", "capture_network", "full_page", "paper", "landscape", "print_background", "scale", "capture_types", "capture_credentials"])]
    pub(crate) warc: Option<PathBuf>,

    /// With --save-pdf, the paper size
    #[arg(long, value_enum, default_value_t = PaperArg::Letter, requires = "save_pdf")]
    pub(crate) paper: PaperArg,

    /// With --save-pdf, turn the paper sideways
    #[arg(long, requires = "save_pdf")]
    pub(crate) landscape: bool,

    /// With --save-pdf, keep background colors and images, which browsers
    /// leave out when printing
    #[arg(long, requires = "save_pdf")]
    pub(crate) print_background: bool,

    /// With --save-pdf, zoom the page content, from 0.1 to 2
    #[arg(
        long,
        value_name = "FACTOR",
        default_value_t = 1.0,
        value_parser = pdf_scale,
        requires = "save_pdf"
    )]
    pub(crate) scale: f64,

    /// CSS selectors to include (comma-separated, e.g. "article,.content")
    #[arg(long)]
    pub(crate) include: Option<String>,

    /// CSS selectors to exclude (comma-separated, e.g. "nav,.sidebar,footer")
    #[arg(long)]
    pub(crate) exclude: Option<String>,

    /// Only extract main content (article/main element)
    #[arg(long)]
    pub(crate) only_main_content: bool,

    /// Custom headers (repeatable, e.g. -H "Cookie: foo=bar")
    #[arg(short = 'H', long = "header")]
    pub(crate) headers: Vec<String>,

    /// Cookie string (shorthand for -H "Cookie: ...")
    #[arg(long)]
    pub(crate) cookie: Option<String>,

    /// JSON cookie file (Chrome extension format: [{name, value, domain, ...}])
    #[arg(long)]
    pub(crate) cookie_file: Option<String>,

    /// Enable verbose logging
    #[arg(short, long)]
    pub(crate) verbose: bool,

    /// Compare against a previous JSON snapshot
    #[arg(long)]
    pub(crate) diff_with: Option<String>,

    /// Watch a URL for changes. Checks at the specified interval and reports diffs.
    #[arg(long)]
    pub(crate) watch: bool,

    /// Watch interval in seconds [default: 300]
    #[arg(long, default_value = "300")]
    pub(crate) watch_interval: u64,

    /// Command to run when changes are detected (receives diff JSON on stdin)
    #[arg(long)]
    pub(crate) on_change: Option<String>,

    /// Webhook URL: POST a JSON payload when an operation completes.
    /// Works with crawl, batch, watch (on change), and single URL modes.
    #[arg(long, env = "WEBCLAW_WEBHOOK_URL", hide_env_values = true)]
    pub(crate) webhook: Option<String>,

    /// Extract brand identity (colors, fonts, logo)
    #[arg(long)]
    pub(crate) brand: bool,

    // -- PDF options --
    /// PDF extraction mode: auto (error on empty) or fast (return whatever text is found)
    #[arg(long, default_value = "auto")]
    pub(crate) pdf_mode: PdfModeArg,

    // -- Crawl options --
    /// Enable recursive crawling of same-domain links
    #[arg(long)]
    pub(crate) crawl: bool,

    /// Max crawl depth [default: 1]
    #[arg(long, default_value = "1")]
    pub(crate) depth: usize,

    /// Max pages to crawl. `0` = no limit: crawl until the site is exhausted
    /// or you interrupt it [default: 20]
    #[arg(long, default_value = "20")]
    pub(crate) max_pages: usize,

    /// Max concurrent requests [default: 5]
    #[arg(long, default_value = "5")]
    pub(crate) concurrency: usize,

    /// Minimum time between two page requests to the same host in ms, shared
    /// by all workers; the first page waits this long after robots.txt and
    /// sitemaps. With --ignore-robots, redirect hops inside one fetch are not
    /// spaced. `0` = no spacing [default: 100]
    #[arg(long, default_value = "100")]
    pub(crate) delay: u64,

    /// Only crawl, or list with --map, URLs matching this path prefix
    #[arg(long)]
    pub(crate) path_prefix: Option<String>,

    /// Glob patterns for crawl and --map URL paths to include (comma-separated, e.g. "/api/*,/guides/**")
    #[arg(long)]
    pub(crate) include_paths: Option<String>,

    /// Glob patterns for crawl and --map URL paths to exclude (comma-separated, e.g. "/changelog/*,/blog/*")
    #[arg(long)]
    pub(crate) exclude_paths: Option<String>,

    /// Path to save/resume crawl state. On Ctrl+C: saves progress. On start: resumes if file exists.
    #[arg(long)]
    pub(crate) crawl_state: Option<PathBuf>,

    /// Crawl URLs that robots.txt disallows, and ignore its Crawl-delay
    #[arg(long)]
    pub(crate) ignore_robots: bool,

    /// With --crawl --query, stop once a page rated at least 0.8 has been
    /// found and the next 8 pages rated no higher, instead of always crawling
    /// up to --max-pages
    #[arg(long, requires_all = ["crawl", "query"])]
    pub(crate) stop_when_answered: bool,

    /// Seed crawl frontier from sitemap discovery (robots.txt + /sitemap.xml)
    #[arg(long)]
    pub(crate) sitemap: bool,

    /// Discover URLs from sitemap and print them (one per line; JSON array with --format json)
    #[arg(long)]
    pub(crate) map: bool,

    /// Max pages for --map's crawl fallback when the sitemap is thin [default: 150]
    #[arg(long)]
    pub(crate) map_pages: Option<usize>,

    /// Disable --map's crawl fallback (sitemap-only discovery)
    #[arg(long)]
    pub(crate) no_map_crawl: bool,

    /// Cap the number of URLs --map returns, at least 1 (default: uncapped)
    #[arg(long, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..))]
    pub(crate) map_limit: Option<usize>,

    /// Where --map looks for URLs, comma-separated: sitemap (the default, with
    /// the crawl fallback) and cc, the public Common Crawl index of the pages
    /// it captured on the site. E.g. sitemap,cc
    #[arg(long, value_name = "LIST", requires = "map")]
    pub(crate) map_source: Option<String>,

    /// With --map-source cc, also keep Common Crawl captures that were not
    /// HTML pages answering 200 (redirects, errors, PDFs, images)
    #[arg(long, requires = "map_source")]
    pub(crate) map_all_captures: bool,

    // -- LLM options --
    /// Extract structured JSON using LLM (pass a JSON schema string or @file)
    #[arg(long)]
    pub(crate) extract_json: Option<String>,

    /// Extract using natural language prompt
    #[arg(long)]
    pub(crate) extract_prompt: Option<String>,

    /// Summarize content using LLM (optional: number of sentences, default 3)
    #[arg(long, num_args = 0..=1, default_missing_value = "3")]
    pub(crate) summarize: Option<usize>,

    /// Force a specific LLM provider (ollama, openai, atlascloud, anthropic, orcarouter)
    #[arg(long, env = "WEBCLAW_LLM_PROVIDER")]
    pub(crate) llm_provider: Option<String>,

    /// Override the LLM model name
    #[arg(long, env = "WEBCLAW_LLM_MODEL")]
    pub(crate) llm_model: Option<String>,

    /// Override the LLM base URL (Ollama, OpenAI-compatible, or Anthropic-compatible)
    #[arg(long, env = "WEBCLAW_LLM_BASE_URL", hide_env_values = true)]
    pub(crate) llm_base_url: Option<String>,

    // -- Cloud API options --
    /// Webclaw Cloud API key for automatic fallback on bot-protected or JS-rendered sites
    #[arg(long, env = "WEBCLAW_API_KEY", hide_env_values = true)]
    pub(crate) api_key: Option<String>,

    /// Force all requests through the cloud API (skip local extraction)
    #[arg(long)]
    pub(crate) cloud: bool,

    /// Run deep research on a topic via the cloud API. Requires --api-key.
    /// Saves full result (report + sources + findings) to a JSON file.
    #[arg(long)]
    pub(crate) research: Option<String>,

    /// Enable deep research mode (longer, more thorough report). Used with --research.
    #[arg(long)]
    pub(crate) deep: bool,

    /// Output directory: save each page to a separate file instead of stdout.
    /// Works with --crawl, batch (multiple URLs), and single URL mode.
    /// Filenames are derived from URL paths (e.g. /docs/api -> docs/api.md).
    #[arg(long)]
    pub(crate) output_dir: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum Commands {
    /// Per-URL extraction micro-benchmark: compares raw HTML vs. the
    /// webclaw --format llm output on token count, bytes, and
    /// extraction time. Uses an approximate tokenizer (see `--help`).
    Bench {
        /// URL to benchmark.
        url: String,

        /// Emit a single JSON line instead of the ASCII table.
        /// Machine-readable shape stable across releases.
        #[arg(long)]
        json: bool,

        /// Optional path to a facts.json (same schema as the repo's
        /// benchmarks/facts.json) for a fidelity column.
        #[arg(long)]
        facts: Option<PathBuf>,
    },

    /// List all vertical extractors in the catalog.
    ///
    /// Each entry has a stable `name` (usable with `webclaw vertical <name>`),
    /// a human-friendly label, a one-line description, and the URL
    /// patterns it claims. The same data is served by `/v1/extractors`
    /// when running the REST API.
    Extractors {
        /// Emit JSON instead of a human-friendly table.
        #[arg(long)]
        json: bool,
    },

    /// Run a vertical extractor by name. Returns typed JSON with fields
    /// specific to the target site (title, price, author, rating, etc.)
    /// rather than generic markdown.
    ///
    /// Use `webclaw extractors` to see the full list. Example:
    /// `webclaw vertical reddit https://www.reddit.com/r/rust/comments/abc/`.
    Vertical {
        /// Vertical name (e.g. `reddit`, `github_repo`, `trustpilot_reviews`).
        name: String,
        /// URL to extract.
        url: String,
        /// Emit compact JSON (single line). Default is pretty-printed.
        #[arg(long)]
        raw: bool,
    },

    /// Web search via Serper.dev using YOUR OWN API key.
    ///
    /// Returns Google organic results (title, link, snippet). With
    /// `--scrape`, each result page is fetched and extracted to markdown.
    /// Get a free key at serper.dev, then pass `--serper-key` or set
    /// `SERPER_API_KEY`.
    ///
    /// Example: `webclaw search "rust async runtime" --num 5 --scrape`.
    Search {
        /// Search query.
        query: String,

        /// Serper.dev API key. Falls back to the `SERPER_API_KEY` env var.
        #[arg(long, env = "SERPER_API_KEY", hide_env_values = true)]
        serper_key: Option<String>,

        /// Number of results to return (1-10).
        #[arg(long, default_value = "5")]
        num: usize,

        /// Country code for localization (e.g. "us", "gb", "it").
        #[arg(long)]
        country: Option<String>,

        /// Language code for localization (e.g. "en", "it").
        #[arg(long)]
        lang: Option<String>,

        /// Fetch + extract each result page and include its markdown.
        #[arg(long)]
        scrape: bool,

        /// Output format: `markdown` (human-readable, default) or `json`.
        #[arg(short, long, default_value = "markdown")]
        format: OutputFormat,
    },
}

#[derive(Clone, ValueEnum)]
pub(crate) enum OutputFormat {
    Markdown,
    Json,
    /// One compact JSON object per line. Crawls stream each page as it finishes.
    Jsonl,
    Text,
    Llm,
    Html,
}

#[derive(Clone, Copy, PartialEq, ValueEnum)]
pub(crate) enum RenderMode {
    Auto,
    Always,
    Never,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum PaperArg {
    Letter,
    A4,
}

#[derive(Clone, ValueEnum)]
pub(crate) enum Browser {
    Chrome,
    ChromeMacos,
    Firefox,
    Safari,
    Edge,
    /// Safari iOS 26. Pair with a country-matched residential proxy for sites
    /// that reject non-mobile profiles.
    SafariIos,
    #[value(name = "chrome-149")]
    Chrome149,
    #[value(name = "chrome-macos-149")]
    ChromeMacos149,
    #[value(name = "edge-149")]
    Edge149,
    #[value(name = "firefox-151")]
    Firefox151,
    #[value(name = "safari-26")]
    Safari26,
    Random,
}

#[derive(Clone, ValueEnum, Default)]
pub(crate) enum PdfModeArg {
    /// Error if the PDF yields no non-whitespace text
    #[default]
    Auto,
    /// Return whatever text is found, even if empty
    Fast,
}

impl From<PdfModeArg> for PdfMode {
    fn from(arg: PdfModeArg) -> Self {
        match arg {
            PdfModeArg::Auto => PdfMode::Auto,
            PdfModeArg::Fast => PdfMode::Fast,
        }
    }
}

impl From<Browser> for BrowserProfile {
    fn from(b: Browser) -> Self {
        match b {
            Browser::Chrome => BrowserProfile::Chrome,
            Browser::ChromeMacos => BrowserProfile::ChromeMacos,
            Browser::Firefox => BrowserProfile::Firefox,
            Browser::Safari => BrowserProfile::Safari,
            Browser::Edge => BrowserProfile::Edge,
            Browser::SafariIos => BrowserProfile::SafariIos,
            Browser::Chrome149 => BrowserProfile::Chrome149,
            Browser::ChromeMacos149 => BrowserProfile::ChromeMacos149,
            Browser::Edge149 => BrowserProfile::Edge149,
            Browser::Firefox151 => BrowserProfile::Firefox151,
            Browser::Safari26 => BrowserProfile::Safari26,
            Browser::Random => BrowserProfile::Random,
        }
    }
}

pub(crate) fn pdf_scale(text: &str) -> Result<f64, String> {
    text.parse()
        .ok()
        .filter(|scale| (0.1..=2.0).contains(scale))
        .ok_or_else(|| format!("{text} is not a number from 0.1 to 2"))
}

pub(crate) fn path_globs(list: Option<&str>) -> Vec<String> {
    list.map(|s| s.split(',').map(|p| p.trim().to_string()).collect())
        .unwrap_or_default()
}
