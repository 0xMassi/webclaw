# Webclaw

Rust workspace: CLI + MCP server for web content extraction into LLM-optimized formats.

## Architecture

```
webclaw/
  crates/
    webclaw-core/     # Pure extraction engine. WASM-safe. Zero network deps.
                      # + ExtractionOptions (include/exclude CSS selectors)
                      # + diff engine (change tracking)
                      # + brand extraction (DOM/CSS analysis)
    webclaw-fetch/    # HTTP client via wreq (BoringSSL). Crawler. Sitemap discovery. Batch ops.
                      # + proxy pool rotation (per-request)
                      # + PDF content-type detection
                      # + document parsing (DOCX, XLSX, CSV)
                      # + layered URL discovery (map) + Serper web search (BYO key)
    webclaw-llm/      # LLM provider chain (Ollama -> OpenAI -> Gemini -> Anthropic)
                      # + JSON schema extraction, prompt extraction, summarization
    webclaw-pdf/      # PDF text extraction via pdf-extract
    webclaw-mcp/      # MCP server (Model Context Protocol) for AI agents
    webclaw-cli/      # CLI binary
    webclaw-server/   # Minimal axum REST API (self-hosting; OSS counterpart
                      # of api.webclaw.io, without anti-bot / JS / jobs / auth)
```

Three binaries: `webclaw` (CLI), `webclaw-mcp` (MCP server), `webclaw-server` (REST API for self-hosting).

### Core Modules (`webclaw-core`)
- `extractor.rs` + `extractor/` (`recovery.rs`, `scoring.rs`) — Readability-style scoring: single-pass subtree text/link density, semantic tags, and post-extraction recovery (announcements, hero paragraphs, section headings, footer CTAs/sitemaps)
- `noise.rs` — Shared noise filter: tags, ARIA roles, class/ID patterns. Tailwind-safe.
- `data_island.rs` — JSON data island extraction for React SPAs, Next.js, Contentful CMS
- `structured_data.rs` — JSON-LD, Next.js `__NEXT_DATA__`, SvelteKit, product meta, and Magento gallery extraction
- `js_eval.rs` — QuickJS sandbox (rquickjs) that runs inline `<script>` tags to recover JS-assigned blobs (`window.__PRELOADED_STATE__`, Next.js `self.__next_f`) the static path can't see. Behind the default `quickjs` feature, gated `cfg(not(target_arch = "wasm32"))` — rquickjs links a C lib and won't build for wasm. Never ungate it (see Hard Rules). Runtime-gated for speed: the VM is skipped entirely when the page has no JS-candidate markers (`has_js_candidate_data`), and it reuses the already-parsed document instead of re-parsing.
- `endpoints.rs` — API surface discovery: REST paths, GraphQL, and WebSocket endpoints mined from inline scripts + JS bundle text (regex over string literals, DoS-bounded). Pure: caller passes raw text.
- `markdown.rs` + `markdown/` (`lang.rs`, `strip.rs`) — HTML to markdown with URL resolution, asset collection, language/srcset detection, and whitespace/markdown stripping
- `llm/` — directory module (`mod` + `body`/`cleanup`/`sanitize`/`images`/`links`/`metadata`): 9-step LLM optimization pipeline (image strip, emphasis strip, link dedup, stat merge, boilerplate sanitization, whitespace collapse)
- `domain.rs` — Domain detection from URL patterns + DOM heuristics
- `metadata.rs` — OG, Twitter Card, standard meta tag extraction
- `types.rs` — Core data structures (`ExtractionResult`, `Metadata`, `Content`, plus `ExtractionOptions` with builder methods for include/exclude CSS selectors — applied in `extractor.rs`; there is no `filter.rs`)
- `cancel.rs` — Cooperative `CancelToken` for aborting slow HTML parses/extractions early
- `chunk.rs` — Token-budgeted markdown chunking with overlap (`chunk`)
- `citations.rs` — Footnote-style link citation conversion (`to_citations`, `to_citations_after`)
- `diff.rs` — Content change tracking engine (snapshot diffing)
- `select.rs` / `xpath.rs` — CSS selector (`select` / `select_records`) and XPath (`select_xpath` / `select_xpath_records`) APIs; `href`/`src` come back absolute. Back CLI `--select`/`--xpath`/`--field` and the MCP `select` tool.
- `find.rs` — Text/regex search (`find_text`) and structural sibling discovery (`find_similar`)
- `tables.rs` — Structured HTML table extraction (`tables`)
- `focus.rs` — Question-focused extraction (`focus` / `focus_extraction`): BM25 over markdown blocks with heading context. Backs CLI `--query` and the MCP `query` option. Kept outside `ExtractionOptions` because the hosted server constructs that struct field by field.
- `quality.rs` — Conservative empty-page, consent-wall, and error-screen checks (`allows_empty_content` / `allows_empty_content_doc`), plus `visible_word_count` used by the render settle wait.
- `brand.rs` + `brand/` (`colors.rs`, `fonts.rs`, `media.rs`) — Brand identity extraction from DOM structure and CSS
- `text.rs` — zero-allocation ASCII case-insensitive string search helpers (`find_ascii_ci`, `rfind_ascii_ci`, `contains_ascii_ci`, `contains_any_ascii_ci`, `ends_with_ascii_ci`) shared across hot DOM/HTML paths
- `macros.rs` — literal-only `static_regex!`, `static_selector!`, and `selector!` helpers backing crate-wide `unwrap_used`/`expect_used` denials
- `reddit.rs` — Reddit over its public Atom feeds: a thread feed becomes `{url, post, comments}` + markdown, a listing or search feed becomes markdown. Feeds carry no scores or comment nesting, so comments are flat; `apply_comment_scores` fills comment scores from the server-rendered comment tree (`/svc/shreddit/comments/r/<sub>/t3_<id>`, first page only), which the `reddit` vertical fetches after the feed. The post score stays null. Recorded feeds (usernames anonymised) under `testdata/reddit-feed/` are `exclude`d from the published crate (Cargo.toml).
- `youtube.rs` — `ytInitialPlayerResponse` parser, structured markdown for `youtube.com/watch` URLs (title, channel, views, published, duration, description). Produces the legacy markdown shape — for transcripts and a structured `YoutubeData` block see the production server's `youtube_transcript.rs` short-circuit (yt-dlp via proxy pool).

### Fetch Modules (`webclaw-fetch`)
- `client.rs` + `client/` (`extract.rs`, `response.rs`) — `FetchClient` with wreq BoringSSL TLS impersonation, capped streaming body reads, sniffing/extraction adapters, and `spawn_blocking` CPU offloading inside `extract_page`; also implements batch (`BatchResult`/`BatchExtractResult`). Implements the public `Fetcher` trait so callers (incl. server adapters) can swap implementations.
- `fetcher.rs` — the public `Fetcher` trait (`Send + Sync`). Vertical extractors take `&dyn Fetcher`, not `&FetchClient`. `post_json` is for POST-only JSON APIs (the YouTube player API); its default refuses, so an implementer that does not forward it makes those extractors fall back.
- `browser.rs` — `BrowserProfile`/`BrowserVariant` enums only (Chrome, ChromeMacos, Firefox, Safari, SafariIos26, Edge, plus Chrome149, ChromeMacos149, Edge149, Firefox151, Safari26). Fingerprints live in `tls.rs`.
- `tls.rs` — the real fingerprint builder: per-variant wreq `Emulation` (cipher/sigalg/curve lists, TLS extension order, HTTP/2 SETTINGS, header wire-order). Browser versions are set HERE. The default profiles (Chrome 145, Firefox 135, Edge 145, Safari 18.3.1, Safari iOS 26) stay byte-for-byte as they are because sites that work today depend on them; the current-browser profiles live under new names: Chrome149/ChromeMacos149/Edge149 (Chrome's hello with the TCP ALPN `h2,http/1.1` and client hints from `chrome_client_hints`), Firefox151 and Safari26 (TLS + HTTP/2 from `wreq_util::Profile::{Firefox151, Safari26_4}`). Chrome 150+ cannot be claimed: it sends ML-DSA sigalgs and trust_anchors, which the pinned stack can't. SafariIos26 composes on top of `wreq_util::Profile::SafariIos26`. SSRF-safe redirect policy lives here too.
- `extractors/` — ~29 vertical site extractors (Amazon, eBay, GitHub, Instagram, LinkedIn, Reddit, YouTube, npm, PyPI, HuggingFace, Etsy, Shopify, WooCommerce, Trustpilot, arXiv, Hacker News, StackOverflow, Chronopost, ...). `extractors/mod.rs` defines the single-source `define_verticals!` registry (generating `list`, `dispatch_by_url`, and `dispatch_by_name`). Only add an extractor to `auto_dispatch` when its `matches()` is strict enough that it cannot steal a generic URL. All reach the network through `&dyn Fetcher`. Shared helpers (not verticals themselves): `extractors/common.rs` (`host_of`, `html_decode`, `collapse_whitespace`, `strip_schema_prefix`, `fetch_json_api`), `extractors/og.rs` (single-pass Open Graph `og:*` parser + `html_unescape`), `extractors/github_common.rs` (shared GitHub API fetch with optional `GITHUB_TOKEN` auth + status handling), and `extractors/jsonld_product.rs` (shared JSON-LD Schema.org product/article walkers reused by Amazon, eBay, Etsy, generic e-commerce, and Substack).
- `reddit.rs` / `linkedin.rs` — top-level fetch-side verticals (distinct from `extractors/` and from `webclaw-core`'s parsers): `reddit.rs` maps every Reddit URL to its www.reddit.com `.rss` feed (HTML, `*.json` and old.reddit.com are blocked or login-walled for logged-out clients; threads ask for `?limit=500` comments) so `webclaw-core::reddit` can parse it; `linkedin.rs` reconstructs post + comments from the SPA's HTML-escaped JSON in `<code>` tags (the `included` typed-entity array).
- `stylesheets.rs` — SSRF-safe, bounded-concurrency external CSS enrichment (`enrich_html_with_stylesheets`) reused by CLI, MCP, and REST server brand extraction.
- `progress.rs` — wraps a slow fetch future in `tokio::select!` against an interval, emitting a periodic `# webclaw: still fetching <URL> (Ns)` line to STDERR.
- `crawler.rs` + `crawler/` (`types.rs`, `frontier.rs`) — same-origin crawler: worker pool with per-host delay, robots.txt (`respect_robots`), include/exclude patterns, best-first query frontier, and checkpoint resume
- `robots.rs` — robots.txt rules per RFC 9309
- `render.rs` + `render/` (`network.rs`, `export.rs`, `profile.rs`, `solve.rs`, `ssrf.rs`) — local JavaScript rendering, network capture, challenge solving, and screenshot/PDF/MHTML export in Chrome over CDP (`chromey`), behind the off-by-default `browser` cargo feature. `RenderPool` shares one browser per process, renders pages that need it (per-host memory after three renders), and blocks private and loopback addresses for every page request.
- `actions.rs` / `block.rs` — scripted page actions and resource-type blocking for browser rendering.
- `cache.rs` / `warc.rs` / `xml.rs` — disk response cache, WARC 1.1 archive recording, and XML helpers.
- `transfer.rs` — optional observation of decoded response bytes (not wire metering)
- `sitemap.rs` — Sitemap discovery and parsing (sitemap.xml, robots.txt; gzip `.xml.gz` supported via `decode_sitemap_body`, sitemap-index recursion)
- `map.rs` — layered URL discovery (`discover_urls` / `MapOptions`): sitemaps first, then a bounded same-origin crawl fallback when the sitemap is thin, harvesting links from fetched pages + the unfetched frontier (deduped against the sitemap set)
- `search.rs` — web search via Serper.dev with the caller's own key (`search` / `SearchOptions` / `SearchResult`; pure `parse_serper_organic`). Plain wreq client (JSON API, no fingerprinting) with capped body reads; optional bounded concurrent fetch+extract of result pages. Powers the CLI `search` subcommand, the MCP `search` tool, and the OSS server `POST /v1/search`.
- `proxy.rs` — Proxy pool with per-request rotation
- `document.rs` — Document parsing: DOCX, XLSX, CSV auto-detection and extraction
- `cloud.rs` — `CloudClient` for hosted antibot escalation (capped response reads, `From<CloudError> for FetchError`), exposed via `Fetcher::cloud()`
- `locale.rs` — Accept-Language by TLD (`accept_language_for_tld` / `_for_url`)
- `url_security.rs` — SSRF guards + SSRF-safe redirect policy. `is_blocked_ip` is the one range check (URL validation, the wreq DNS resolver in `tls.rs`, and `render/ssrf.rs` all call it); `WEBCLAW_ALLOW_CIDRS` lifts it for listed ranges, never for loopback/unspecified/link-local/multicast/broadcast or the metadata addresses

### LLM Modules (`webclaw-llm`)
- Provider chain (`chain.rs`): Ollama (local-first, always added; availability checked at call time) -> OpenAI -> Gemini -> Anthropic -> Atlas Cloud / OrcaRouter. Gemini sits ahead of Anthropic so Google Cloud credits are preferred; Anthropic is the last-resort fallback. Atlas Cloud is opt-in and added last — only when `ATLASCLOUD_API_KEY` is set — so it never preempts an already-configured provider (`ATLASCLOUD_MODEL` / `ATLASCLOUD_BASE_URL` override its model/endpoint). Each provider lives in `providers/` (`ollama.rs`, `openai.rs`, `gemini.rs`, `anthropic.rs`, `atlascloud.rs`, `orcarouter.rs`) and shares a single `reqwest::Client` pool (`providers::shared_http_client`).
- JSON schema extraction, prompt-based extraction, summarization

### CLI Modules (`webclaw-cli`)
- `main.rs` — entry point and command dispatch; zero direct `reqwest` or `regex` dependencies (all target-site HTTP goes through `webclaw-fetch::FetchClient`)
- `args.rs` — `Cli`, `Commands`, and value enums (`OutputFormat`, `RenderMode`, `Browser`, `PaperArg`, `PdfModeArg`)
- `browser_cmd.rs` — browser-backed CLI commands (`--render`, `--screenshot`, `--capture-network`, `--save-pdf`, `--save-mhtml`, page actions, and browser pool lifecycle)
- `output.rs` — output formatting, YAML frontmatter, chunking, citations, empty-page diagnostics, and safe file output
- `warc_io.rs` — WARC archive I/O, cache directory resolution, and cookie file parsing
- `watch.rs` — `--watch` change polling, shell trigger execution, and SSRF-safe webhook delivery via `FetchClient`
- `llm_cmd.rs` — `--summarize`, `--extract-prompt`, `--extract-json`, and `--research` flows
- `bench.rs` — `webclaw bench` token/bytes/latency comparison harness

### PDF Modules (`webclaw-pdf`)
- PDF text extraction via pdf-extract crate

### MCP Server (`webclaw-mcp`)
- `main.rs` + `server.rs` + `server/` (`config.rs`, `formatting.rs`, `research_store.rs`) + `tools.rs` + `handshake_guard.rs` + `hosted.rs`
- Model Context Protocol server over stdio, or streamable HTTP with `--http [ADDR]` (bearer token in `WEBCLAW_MCP_TOKEN`, required unless `--no-auth`)
- 16 tools: scrape, select, screenshot, crawl, map, batch, extract, summarize, diff, brand, research, research_status, search, list_extractors, vertical_scrape, usage. `screenshot` and rendering need a build with `--features browser`. `search` is local-first via the caller's `SERPER_API_KEY` (falls back to the hosted API when unset); `research`, `research_status` and `usage` (the account's credit balance, `GET /v1/usage`) are hosted-only (require `WEBCLAW_API_KEY`). The rest run locally.
- Works with Claude Desktop, Claude Code, and any MCP client
- Uses `rmcp` crate (official Rust MCP SDK)

### REST API Server (`webclaw-server`)
- Axum 0.8, stateless, no database, no job queue
- 10 POST routes (incl. `POST /v1/scrape/{vertical}` and `POST /v1/search`) +
  `GET /v1/extractors` + `GET /health`. JSON shapes mirror api.webclaw.io
  where the capability exists in OSS. The vertical surface
  (`routes/structured.rs`) mirrors the MCP `list_extractors` /
  `vertical_scrape` tools. `POST /v1/search` is gated on `SERPER_API_KEY`
  (returns 501 when unset).
- Constant-time bearer-token auth via `subtle::ConstantTimeEq` when
  `--api-key` / `WEBCLAW_API_KEY` is set; otherwise open mode
- Hard caps: crawl ≤ 500 pages (`0` means 500) and depth ≤ 10, batch ≤ 100
  URLs, 20 requests at once (`WEBCLAW_MAX_CONCURRENCY`), 300 s per request.
  Refuses to start open (no key) on a non-loopback address unless
  `WEBCLAW_ALLOW_OPEN_PUBLIC=1`, and refuses an empty `WEBCLAW_API_KEY`
- Does NOT include: anti-bot bypass, JS rendering, async jobs,
  multi-tenant auth, billing, proxy rotation, research/watch/
  agent-scrape. Those live behind api.webclaw.io and are closed-source.
  (Web search IS available here as a bring-your-own-Serper-key path.)

## Hard Rules

- **Core has ZERO network dependencies** — takes `&str` HTML, returns structured output. Keep it WASM-compatible. The `quickjs` feature (default ON) pulls in rquickjs, which links a C lib and can't target wasm32; it's gated `cfg(not(target_arch = "wasm32"))` in `lib.rs`. CI compiles webclaw-core for wasm32 both with AND without default features — never ungate that.
- **webclaw-fetch pins wreq exactly**: `wreq = "=6.0.0-rc.29"` + `wreq-util = "=3.0.0-rc.14"` (BoringSSL). The `=` pin is deliberate — these are release candidates with no semver stability between rc.N builds. No `[patch.crates-io]` forks needed; wreq handles TLS internally.
- **No build flags in `.cargo/config.toml`** (it is comments-only) — don't add any locally. BUT CI (`.github/workflows/ci.yml`) DOES export `RUSTFLAGS: "--cfg reqwest_unstable"` for the wreq path; don't remove it from CI.
- **webclaw-llm uses plain reqwest**. LLM APIs don't need TLS fingerprinting, so no wreq dep. `webclaw-fetch` also carries a reqwest dep, but only for `cloud.rs` (`CloudClient` → api.webclaw.io) — every *target-site* fetch must go through the wreq `FetchClient`. Don't reach for reqwest in the fetch path.
- **Vertical extractors take `&dyn Fetcher`**, not `&FetchClient`. This lets other deployments, such as the hosted service, plug in their own `Fetcher` on top of the same wreq client.
- **Deterministic workspace lints & architecture checks**: `[workspace.lints.clippy]` denies `await_holding_lock`, `dbg_macro`, `todo`, and `unimplemented` across every crate. All 7 crates deny `clippy::panic`, `clippy::unwrap_used`, and `clippy::expect_used` in non-test code (with literal-only `static_regex!`/`static_selector!`/`cached_regex!` macros in `macros.rs`), and all 4 library crates additionally deny `clippy::exit`. `./scripts/check-architecture.sh` runs in CI to enforce 9 deterministic invariants: network-free core, zero `reqwest`/`regex` in `webclaw-cli`, `reqwest::` isolation to `cloud.rs`, complete `define_verticals!` registration, zero `process::exit` in libraries, zero lint bypasses or macro-hidden unwraps outside `macros.rs`, zero `push_str(&format!(...))` allocations, and UTF-8 slicing safety.
- **qwen3 thinking tags** (`<think>`) are stripped at both provider and consumer levels.

## Build & Test

```bash
cargo build --release           # All three binaries (webclaw, webclaw-mcp, webclaw-server)
cargo test --workspace          # All tests (see the bench_1k caveat below)
cargo test -p webclaw-core      # Core only
cargo test -p webclaw-llm       # LLM only

# Single test / one module — tests are inline `#[cfg(test)]` mods, so filter by name:
cargo test -p webclaw-core noise            # every test whose name contains "noise"
cargo test -p webclaw-core -- --exact <module>::tests::<fn_name>   # exactly one test
cargo test -p webclaw-fetch --lib -- --nocapture   # unit tests only, print stdout
```

Integration tests live under `crates/*/tests/` (`webclaw-core/tests/content_contract.rs`, `webclaw-cli/tests/{block,browser_profile,chunk,raw_html}.rs`, `webclaw-fetch/tests/`). `crates/webclaw-fetch/tests/bench_1k.rs::bench_1k_sites` fetches every URL in the tracked `targets_1000.txt` and is `#[ignore]`d, so `cargo test --workspace` skips it — it asserts nothing and its result depends on the network, so it is a measurement rather than a test. Run it deliberately:
`cargo test -p webclaw-fetch --test bench_1k --release -- --ignored --nocapture`
(honors `TARGETS_FILE` and the proxy env vars). Note the `--ignored`; without
it the benchmark is skipped.

CI (`.github/workflows/ci.yml`, with `RUSTFLAGS=--cfg reqwest_unstable`) runs four jobs — match them locally before pushing:
- `cargo test --workspace`
- `cargo fmt --check --all` + `cargo clippy --all -- -D warnings` (warnings fail CI)
- `cargo check --target wasm32-unknown-unknown -p webclaw-core` **with and without** `--no-default-features` (guards the WASM-safe rule)
- `cargo doc --no-deps --workspace`

## Repo Layout & Packaging

Workspace is version **0.7.11** (single source of truth: `[workspace.package] version` in the root `Cargo.toml`; all crates inherit it), edition **2024**, license **AGPL-3.0-only** (matters for the public-OSS scrubbing rules). No crate declares `rust-version`, so MSRV is implicit — edition 2024 floors it at Rust 1.85+; CI pins `dtolnay/rust-toolchain@stable`.

Artifacts outside `crates/` that need separate attention:
- `packages/create-webclaw/` — `npx create-webclaw` Node scaffolder that installs/configures the MCP server for AI agents (Claude, Cursor, Windsurf, ...). Versioned independently (own `package.json`) — bump it separately when MCP setup changes.
- `smithery.yaml` + `glama.json` — MCP-registry manifests (Smithery stdio config spawning `webclaw-mcp` with optional `WEBCLAW_API_KEY`; Glama). Update when the MCP launch command or env changes.
- `examples/` — runnable demos (cloudflare-diagnostics, firecrawl-compatible-api, html-to-markdown-rag, mcp-web-scraping, proxy-backed-crawling).
- `Dockerfile` / `Dockerfile.ci` / `docker-compose.yml`, `benchmarks/` (`/benchmark` skill).
- The Claude Code / agent skill is NOT in this repo — it lives in its own skills.sh repo `github.com/0xMassi/webclaw-skill` (`skills/webclaw` + `skills/lead-enrichment`), installed via `npx skills add 0xMassi/webclaw-skill`.

## CLI

```bash
# Basic extraction
webclaw https://example.com
webclaw https://example.com --format llm

# Content filtering
webclaw https://example.com --include "article" --exclude "nav,footer"
webclaw https://example.com --only-main-content

# Batch + proxy rotation
webclaw url1 url2 url3 --proxy-file proxies.txt
webclaw --urls-file urls.txt --concurrency 10

# URL discovery (--map): sitemaps first, bounded crawl fallback when the sitemap is thin
webclaw https://docs.example.com --map
webclaw https://news.ycombinator.com --map --map-pages 150 --map-limit 500
webclaw https://docs.example.com --map --no-map-crawl   # sitemap-only (no crawl fallback)

# Crawling (with sitemap seeding)
webclaw https://docs.example.com --crawl --depth 2 --max-pages 50 --sitemap

# Web search via Serper.dev (bring your own key: --serper-key or SERPER_API_KEY)
webclaw search "rust async runtime" --num 5
webclaw search "best web scraper" --scrape -f json   # also fetch + extract result pages

# Change tracking
webclaw https://example.com -f json > snap.json
webclaw https://example.com --diff-with snap.json

# Brand extraction
webclaw https://example.com --brand

# LLM features (Ollama local-first)
webclaw https://example.com --summarize
webclaw https://example.com --extract-prompt "Get all pricing tiers"
webclaw https://example.com --extract-json '{"type":"object","properties":{"title":{"type":"string"}}}'

# PDF (auto-detected via Content-Type)
webclaw https://example.com/report.pdf

# Browser impersonation: chrome (default), firefox, random
webclaw https://example.com --browser firefox

# Local file / stdin
webclaw --file page.html
cat page.html | webclaw --stdin
```

The bare-URL form above is the default path (`command: Option<Commands>` is
`None`, and the flag-based flow runs). There are also four **subcommands** for
flows that don't fit that model (`Commands` enum in `webclaw-cli/src/args.rs`):

```bash
webclaw extractors --json                  # catalog of vertical extractors (same data as GET /v1/extractors)
webclaw vertical reddit <url> --raw        # run one vertical by name → typed JSON
webclaw search "<query>" --num 5 --scrape  # Serper.dev search (BYO key)
webclaw bench <url> --json --facts benchmarks/facts.json   # token/bytes/time vs raw HTML
```

## Key Thresholds

- Scoring minimum: 50 chars text length
- Semantic bonus: +50 for `<article>`/`<main>`, +25 for content class/ID
- Link density (generic divs): >50% = 0.1x score, >30% = 0.5x. Semantic nodes (article/main/role=main) get a milder curve: >70% = 0.3x, >50% = 0.5x (`extractor.rs`)
- Data island fallback triggers when DOM word count < 500 (`SPARSE_THRESHOLD` in `data_island.rs`)
- Eyebrow text max: 80 chars

## MCP Setup

Add to Claude Desktop config (`~/Library/Application Support/Claude/claude_desktop_config.json`):
```json
{
  "mcpServers": {
    "webclaw": {
      "command": "npx",
      "args": ["-y", "@webclaw/mcp"]
    }
  }
}
```

## Skills

Repo-local, under `.claude/skills/`:

- `/scrape <url>` — extract content from a URL
- `/crawl <url>` — crawl a website
- `/research <url>` — deep web research via crawl + extraction
- `/benchmark [url]` — extraction quality benchmarks (webclaw vs. WebFetch)
- `/commit` — conventional commit with change analysis
- `/add-site` — debug + fix extraction for a site webclaw handles poorly
- `/noise-debug` — investigate false positives/negatives in `noise.rs`
- `/test-extraction` — quick single-URL quality check after touching the extractor

## Release

Cutting a release is a **tag push** — `.github/workflows/release.yml` does the rest.
Bump `[workspace.package] version` in the root `Cargo.toml`, commit, then push
`vX.Y.Z`. Jobs, in order:

1. `build` — cross-compiles 7 targets. Linux gnu targets are pinned to
   `ubuntu-22.04` on purpose (glibc 2.35 — building on 24.04 emits a
   `GLIBC_2.38` requirement that won't start on Debian 12 / Ubuntu 22.04, see
   issue #73). Don't bump those to `ubuntu-latest`. musl targets build with
   cargo-zigbuild and are glibc-independent.
2. `release` — publishes the GitHub release + binary assets.
3. `npm`, `docker`, `homebrew` — consume the release assets.

`workflow_dispatch` with an existing tag re-runs only `docker` (+ `homebrew`)
against already-published assets — use it to re-push an image without cutting a
version.

`packages/create-webclaw/` has its **own** `package.json` version (currently
0.1.8) and is bumped separately from the workspace.

## Git

- Remote: `git@github.com:0xMassi/webclaw.git`
- Three long-lived branches: `dev` → `staging` → `main`. Promote up, never
  sideways; never push straight to `main`, and never delete `dev`/`staging`.
  Ship via PR (open → check → merge).
- **Downstream consumers pin core by git tag**, not branch (`tag = "vX.Y.Z"`).
  So core's `dev`/`staging` branches are a local workflow convention only —
  anything a consumer needs must land on `main` **and be tagged**. (Note the
  name collision: `crates/webclaw-server` here is the OSS self-host binary; the
  hosted api.webclaw.io service is a separate private repo that depends on this
  one.)
- Use the `/commit` skill for commits.
- Before pushing to this repo, scan the diff — it's public-OSS-bound (AGPL-3.0-only).
  No proxy/provider names, antibot mechanics, VPS/Tailscale details, keys, or
  private roadmap notes. Use generic user-facing wording in `CHANGELOG.md`.
