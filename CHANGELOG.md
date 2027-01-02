# Changelog

All notable changes to webclaw are documented here.
Format follows [Keep a Changelog](https://keepachangelog.com/).

## [Unreleased]

## [1.1.0] - 2027-01-02

### Fixed
- **Scraping a YouTube video returns its transcript again.** Since 1.0.0 a scrape of a watch page or `youtu.be` link returned only the title, channel and description. The transcript now follows them under a `## Transcript` heading, in the video's spoken language (French captions for a French video, not an auto-translation), with a timestamp every minute. It applies to the MCP `scrape` and `batch` tools, the CLI and the self-hosted server, for markdown, text, llm and json output without CSS selectors. When YouTube refuses the local request and `WEBCLAW_API_KEY` is set, the MCP server gets the transcript from the hosted API.
- **Amazon's "Continue shopping" page counts as blocked.** The CLI and the MCP `scrape` tool returned it as an ordinary page with no product in it. Now it fails like other block pages, and with `WEBCLAW_API_KEY` set the request goes to the hosted API instead.
- **MCP `search` through the hosted API costs 1 credit.** It also made the API read every result page, at one credit each, and then left that text out of its answer. Titles, links and snippets are unchanged.
- **Hosted fallback waits for the API's answer.** When the CLI or MCP server hands a protected page to the hosted API, it now waits up to 150 s instead of 120 s. A slow bot-challenge solve can take the hosted API up to about 135 s, and the client used to give up first and report a generic timeout instead of the API's actual result.
- **Tables keep every cell in `llm` output.** Repeated cells and separator rows were merged away as if they were repeated prose, which shifted columns. Table rows now pass through unchanged.

### Added
- **A credit cap for the hosted fallback.** Set `WEBCLAW_CLOUD_CREDIT_CAP` to the most credits one run of the MCP server, CLI or self-hosted server may spend on the hosted API. `0` turns the fallback off. Calls past the cap are refused before they are sent: a protected page returns an error that names the cap, and the MCP `scrape` tool still returns the local content of a page that only needed JavaScript. After each hosted call `scrape` says how much of the cap is used, and the `usage` tool shows it too.
- **Webhooks for MCP research jobs.** The `research` tool takes `webhook_url` and an optional `webhook_secret`. The hosted API sends one signed POST with the report when the job completes, or with the error when it fails, so a client does not have to poll.
- **[US Amazon product data](examples/amazon-us-product/)** example: set a US delivery ZIP with page actions so Amazon shows US prices.

## [1.0.0] - 2026-12-27

The first stable release. `scrape` now covers almost everything that used to need its own endpoint or tool, large pages and long runs finish faster, and the site-specific extractor commands are gone.

### Removed
- **Site-specific extractors.** The `webclaw extractors` and `webclaw vertical` commands, the MCP tools `list_extractors` and `vertical_scrape`, and the self-hosted routes `GET /v1/extractors` and `POST /v1/scrape/{name}` no longer exist. Scrape the page URL instead: Reddit, LinkedIn and YouTube pages keep their own handling inside a normal scrape, and product, job, question and article pages return their structured data. For typed fields of your choice, use `extract` with a schema.

### Added
- **One `scrape` call returns more kinds of result.** The MCP `scrape` tool also takes the formats `brand`, `summary` and `endpoints`. On the self-hosted server, `POST /v1/scrape` takes `markdown`, `text`, `llm`, `html`, `rawHtml`, `json`, `links`, `brand`, `summary`, `endpoints`, `extract` and `diff`, several at once, and a `urls` list for a batch. The separate `/v1/batch`, `/v1/extract`, `/v1/summarize`, `/v1/diff` and `/v1/brand` routes still work.
- **The self-hosted server accepts camelCase names** for scrape and crawl options, such as `onlyMainContent`, `includeTags`, `maxDepth` and `includePaths`, next to the snake_case ones.
- **More structured data from pages.** Job postings, question pages, discussions, how-tos, products and FAQs described in JSON-LD are read more fully, and so is data that pages embed for their own scripts. A page whose text has no main heading gets its `<title>` as one.

### Changed
- **Several URLs with `--summarize`, `--extract-prompt` or `--extract-json` follow `--concurrency`.** The flag was accepted and ignored. Without it, the LLM still gets one request at a time. 40 URLs at `--concurrency 10` went from 32 s to 3.3 s against a local test server.
- **`--output-dir` saves each page as soon as it is done.** One slow URL no longer holds back the rest, and Ctrl-C keeps what was already fetched. Files are renamed into place, so a stopped run leaves no half-written file.
- **`--only-main-content` picks one clear region.** It prefers `<main>`, and uses an `<article>` only when the page has a single outer one, so a teaser card ahead of the story or a list of cards is no longer taken for the page.
- **Faster on large pages.** Long transcripts, pages with hundreds of headings or embedded records, `--include` on pages with many `<noscript>` tags, and comparisons of rewritten tables took time that grew with the square of the page. They now grow in line with it.
- **Batches and crawls start sooner on the self-hosted server.** The hosts of a batch are checked at the same time, and a crawl that follows links to other hosts reads their robots.txt files side by side.
- **Each sitemap is requested once per discovery.** Sites whose sitemaps list each other no longer cause hundreds of repeated requests.
- **`npx create-webclaw` is careful with your settings.** It refuses to touch a settings file it cannot parse, replaces files in one step, keeps them private to your account, and writes to your user settings only.

### Security
- Text taken from a page can no longer send control sequences to your terminal or add lines to the header that `-f llm` output starts with, and more private IPv6 address forms are refused.
- Dependency updates that clear published advisories, including the ZIP library used for Office files.

### Fixed
- **Batches over many hosts no longer run out of open files.** The CLI, MCP server and self-hosted server raise their own limit when they start. At the macOS default of 256, a batch of 400 hosts lost 153 pages.
- **A rendered page is read even when its load event never comes.** One image, frame or script that never answered used to cost the whole page after the full timeout. This concerns builds with the `browser` feature.
- **`--watch` stops at once on Ctrl-C.** It used to wait for the next check, up to five minutes with the default interval. Webhooks already on their way are still delivered.
- **An Ollama that accepts connections but never answers no longer holds things up.** The MCP server starts straight away, and the self-hosted server waits for it once instead of on every request.
- **Spreadsheets with a stray cell far from the data stay small.** A run of blank rows or columns is written as one. A 32 KB file of this kind used to return 62 MB of text.
- **`--research` uses the API address you set.** It always went to the default one, so `WEBCLAW_API_URL` had no effect on it.
- **PDFs with many large pictures are read.** The size limit on unpacked PDF data also counted pictures, which are never used for text, so a 75-page paper with 1 MB of text was refused. Pictures are now dropped before the check, and the limit stays at 100 MB for everything else. Papers with embedded pictures also keep their line breaks and headings more often, because picture data is no longer read as page content.
- **Brand extraction no longer returns escaped or partial font names.** Font names written with CSS escapes come back as plain text (`Source Sans 3`, `Söhne`), names inside entity-escaped styles are read correctly, and leftover fragments such as stray quotes, entities or font-service URL parameters are no longer listed as fonts.
- **Reddit pages load again in the MCP `scrape`, `extract` and `summarize` tools, `--raw-html` and `search --scrape`.** They now read Reddit the same way as a normal CLI scrape. With a proxy pool, one attempt at a Reddit page uses one proxy from start to finish. When Reddit answers with its verification page, the result is an HTTP 403 error instead of a successful scrape of that page, and the page is not stored in the response cache.
- **Company pages under `/cmp/` are no longer reported as cookie-consent walls.** Any URL with `/cmp/` in its path, such as an Indeed company profile, was treated as a consent wall whatever the page held. `/cmp/` is no longer a signal, and a `/consent/` path now counts only when the page has under 200 words. Known consent hosts are unchanged.
- **`plain_text` no longer keeps link targets around citations and parenthesised URLs.** A link whose text holds a bracket, such as a Wikipedia citation `[[1]](#cite_note-1)`, stayed whole in `plain_text`, and a target like `Mars_(planet)` left `)` behind. With a page URL those targets became full URLs, so `plain_text` from a URL ran about a quarter longer than from the same HTML read with `--file`.
- **`--include` keeps the element it names.** Selecting `aside`, `footer`, `header`, `nav` or a sidebar class returned nothing, because the selected element was itself dropped as page furniture. It is kept now, and furniture inside it (a menu in a sidebar) is still removed. `--include "header, main, aside, footer"` returns every region of a page.
- **`--file` and `--stdin` keep relative links from headers, sidebars and footers.** Those links were kept only once a page URL made them absolute, so local runs listed fewer links than runs on a URL. Fragment-only links (`#`, `#top`) are now left out either way.
- **Images without a usable `src` no longer point at the page itself.** An `<img>` with no `src`, an empty one, or a `data:` placeholder was resolved against the page URL, so lazy galleries came out as dozens of `![](page-url)` lines. The converter now tries `data-src`, `data-lazy-src`, `data-original`, `srcset`, `data-srcset` and the `<source srcset>` of a surrounding `<picture>`, and drops the image when none of them has a URL.
- **Star ratings drawn as icons now reach the markdown.** A `role="img"` element's `aria-label` (for example "4.6 stars out of 5 with 252 reviews") is written as text, so product listings keep their ratings next to the review counts.
- **Reddit thread links work without their title.** A link that stops at the post id, or carries an old title or another subreddit, now returns the thread instead of "no content found".
- **Brand extraction finds inline SVG logos.** An `<svg>` inside a home link (including localized ones such as `/it`), or labelled as a logo in the header or navigation, becomes `logo_url` as a `data:image/svg+xml` URI. It replaces the old `(inline-svg)` placeholder in `logos`, and links to other sites no longer count as home links.
- **Pages whose body is only loading placeholders are now rendered.** A shop page with a full menu around empty skeletons looked complete, so it came back without its products. It now counts as needing JavaScript.
- **Crawls and `--map` follow image maps.** Links in `<area>` tags were skipped, so a site whose menu is one clickable image looked like it had almost no pages.
- **Font names no longer keep a build hash.** `Sohne-lxja1gkt.woff2` gives `Sohne`.

## [0.7.11] - 2026-12-16

### Added
- **MCP `usage` tool.** It shows the cloud account behind `WEBCLAW_API_KEY`: plan, credits used and remaining this period, bonus and purchased credits, and research runs.
- **MCP `scrape` says when a call went through the cloud API.** A call that the cloud API served, and so spent credits, ends with a note saying so. Local calls are unchanged.
- **`include_paths` and `exclude_paths` on the MCP `crawl` and `map` tools**, with the same glob rules as the CLI's `--include-paths` and `--exclude-paths`.

### Fixed
- **MCP `scrape` and `screenshot` no longer require `actions`.** Their published input schemas listed `actions` as required, so strict MCP clients refused calls without it. Only `url` is required now.
- **A proxy pool now retries through a different proxy.** With `--proxy-file` (or any `proxy_pool`), a fetch that fails on a network error, a 403, a 408 or 429, or a 500/502-504/520-524/530 is retried straight away through up to two other proxies from the pool before webclaw gives up. A single exit still retries once after a pause and keeps a 403, which the same address would only get again. Sitemap downloads, which had no retry, now follow the same rule; `FetchClient::fetch_raw` itself stays a single attempt for callers that run their own fallback. The classification is public as `webclaw_fetch::Failure`, so other callers can apply the same rule.
- **YouTube transcripts come back in the video's spoken language.** On videos with dubbed audio tracks every caption track is auto-generated, and the `youtube_video` extractor took the first one, often Arabic. It now follows the caption track YouTube pairs with the default audio track, and falls back to the first manual track, then the first track.

## [0.7.10] - 2026-12-16

Security release. It also carries the hardening tagged as v0.7.9, which was never published.

### Security
- **Size caps on compressed documents.** The parts webclaw reads from DOCX and XLSX files, gzip sitemaps and PDF streams compressed only with Flate (up to four stacked layers, each capped, and truncated streams counted up to where they fail) are measured as they inflate and refused past a fixed cap, and PDF extracted text is capped too. PDFs that stay encrypted after the empty-password attempt are refused instead of parsed.
- **Bounded work on hostile HTML.** Table padding and rowspans are capped, and several scans that grew with the square of the page size are now linear.
- **The CLI and MCP server no longer load `.env` or `proxies.txt` from the current directory.** They read `~/.webclaw/.env`, or the file named in `WEBCLAW_ENV_FILE`. `setup.sh` writes its config there, and refuses a config folder that another account could change or replace.
- **Self-hosted REST server limits.** Crawls stop at 500 pages and depth 10, batches at 100 URLs, at most `WEBCLAW_MAX_CONCURRENCY` requests run at once, and each request has a 300 s deadline. Streamed batch responses hold their slot until they finish, the client disconnects, or the deadline cuts them off, whether or not the client keeps reading. The server refuses to start without an API key on a non-loopback address unless `WEBCLAW_ALLOW_OPEN_PUBLIC=1`.
- **Browser sessions in the MCP server need an operator opt-in** (`WEBCLAW_ALLOW_SESSION_ACCESS=1`) before they run page scripts or keep credential headers.
- **`npx @webclaw/mcp` verifies the binary checksum** and refuses to run when it cannot. A cached binary for the pinned release is re-checked on every run; with `WEBCLAW_MCP_VERSION` set to another release, the downloaded archive is checked against that release's published checksums. A binary named by `WEBCLAW_MCP_BIN` is run as given, without a checksum check.
- **Inline script evaluation is opt-in** in `webclaw-server` (`WEBCLAW_ALLOW_INLINE_JS=1`).
- **Local rendering blocks non-HTTP schemes** and re-checks the final URL after page actions.
- **LLM provider responses are read under a byte cap**, and page content is clipped before it is sent.
- **Self-hosting templates bind to loopback** and run the container as a non-root user.
- Dependency updates, including `calamine` 0.39.

## [0.7.8] - 2026-12-14

### Fixed
- Reddit thread extraction now preserves full permalinks when a feed is unavailable, normalizes JSON links, and checks that the returned post matches the requested thread. Deleted comments are marked more consistently.

## [0.7.7] - 2026-12-08

### Changed
- **Updated default browser TLS profiles with browser-accurate header ordering.** `webclaw-fetch` now preserves browser header wire order across all profiles and updates the default Chrome, Firefox, and Safari profiles to current browser versions.
- **SSRF DNS checks share a short-TTL validated IP cache.** `url_security::validate_public_http_url` and `wreq`'s `PublicDnsResolver` now share one SSRF-validated lookup per host instead of resolving DNS twice on every request.
- **Faster pure HTML extraction with lower allocation overhead.** `webclaw-core` now runs inline on Unix without cloning the HTML buffer or spawning an 8 MB thread per call (keeping a zero-clone scoped 8 MB thread on Windows), writes markdown through a single `MdBuf` buffer, skips redundant ancestor noise checks during top-down traversal, and uses allocation-free ASCII case-insensitive noise matching.

### Fixed
- **Improved HTTP reliability on publishers that reject direct navigations.** `fetch_smart` now retries eligible HTTP 403 responses before failing.
- **CJK word counts and minimal-page shells extract accurately.** `word_count` now counts CJK/Kana/Hangul characters individually instead of treating unspaced paragraphs as one word, and unscoped pages without `<main>`/`<article>` that yield under 20 words recover short visible `<header>`/`<footer>` copy.
- **Binary files fail fast instead of downloading in full.** Scraping a URL that serves an installer, archive, image or other binary file used to download the whole file before rejecting it, which could take longer than the caller's timeout on large files. webclaw now stops as soon as the response is clearly an image, audio, video or font file, or its first kilobyte holds binary data, with "the target is a binary file (<type>), not a page or document". PDFs, Word, Excel and CSV files are still extracted as before.
- **PDFs with a slightly off cross-reference offset open.** Some PDFs point their cross-reference table at the line break just before it. These failed with "invalid file trailer"; webclaw now corrects the offset and reads the text.
## [0.7.6] - 2026-12-02

### Added
- **The MCP `research` tool returns a job ID right away.** It used to wait up to ten minutes inside one tool call, so MCP clients timed out and lost the job. `research` now returns `{job_id, status: "running"}`, and the new `research_status` tool reports the job's progress and returns the report once it is done.
- **A running extraction can be stopped.** `ExtractionOptions::cancel` takes a `webclaw_core::CancelToken`. Call `cancel()` on a clone from any thread and the extraction returns `ExtractError::Cancelled` instead of running to the end. A service can now drop the work of a request whose client already left. `ExtractionOptions` gained this field, so struct literals need `cancel: None` or `..Default::default()`.

### Fixed
- **The MCP server reads PDFs and other documents.** `scrape`, `extract` and `summarize` failed with "Extraction failed: no content found" on every local PDF. They now extract the document the same way the CLI does.
- **The MCP server uses `WEBCLAW_API_KEY` for sites behind bot protection.** The Trustpilot, Amazon, Etsy, eBay and Substack extractors asked for the key even when it was set. They now fall back to the cloud API as `webclaw vertical` does.
- **Letter-spaced PDF headings come out as words.** A heading set with tracking read "P U BL I S HED : D E C EMBER"; it now reads "PUBLISHED: DECEMBER". Body text is unchanged, and horizontally compressed text keeps its word gaps.
- **Crawl and map path filters match sections deep in the site.** A pattern without wildcards, such as `/reasonable-adjustments`, or one that starts with `*`, such as `*reasonable-adjustments*`, now matches anywhere in the path. Both used to return zero pages when the section sat several folders deep. Anchored patterns such as `/docs/**` and `/api/*` match as before.
- **The crawler skips malformed links.** Links such as `http://:name@example.org`, with a username, a password or no host, are no longer queued and fetched.
- **Reddit pages that refuse the request report the block.** A blocked Reddit page came back as HTTP 404, so callers treated it as missing and never retried another way. It now comes back as the block it is, and a page that is really gone still returns 404. Fallback fetches of `/top/?t=all` and `/search?q=...` also keep their query instead of landing on the default listing.
- **Seers cookie banners are removed.** With main content on, some pages returned only the Seers consent banner. The banner is now dropped, and its headings no longer come back during heading recovery.
- **Cancelling an extraction also stops HTML parsing.** With a `CancelToken` in `ExtractionOptions`, the page is parsed in 16 KB pieces and the token is checked between them. A cancelled extraction of a deeply nested page used to finish the whole parse first, which can take minutes. Without a token, parsing is unchanged.
- **The converter's work on deeply nested or unclosed tags now grows with the page instead of exploding.** Tables, lists, content scoring, the noise filter, heading and footer recovery, `<noscript>` fallbacks and JSON-LD parsing each re-read large parts of the page for every element. A 400 KB body with thousands of unclosed tags, such as a JSON API response that escapes its end tags as `<\/td>`, took minutes and gigabytes of memory, and deeply nested lists or links overflowed the stack. On 302 saved real pages, 295 extract byte-for-byte as before; the other 7 drop text the old recovery steps added by mistake: cookie-consent vendor names turned into `##` headings, and paragraphs copied in italics above a later heading. HTML parsing itself is still slow on extreme nesting (about 1 s for 16,000 unclosed levels); a cancelled extraction now stops it.
- **JSON responses come back as JSON.** A body served as `application/json` or `+json` is returned as sent, in a fenced block, instead of being parsed as an HTML page.

## [0.7.5] - 2026-11-23

### Added
- **The MCP `scrape` tool returns a page's full HTML with `format: "raw_html"`.** Markdown leaves out what sits outside the readable content: meta tags, JSON-LD and data in inline scripts, such as a product price in a meta tag or a gallery in script JSON. `raw_html` returns the fetched or rendered page source instead, from a local fetch, a browser render or the hosted API. `citations` and `chunk` work on markdown, so the tool rejects them with `raw_html`. `webclaw_fetch::cloud::smart_fetch` now fills `content.raw_html` with the whole page when `"rawHtml"` is among the requested formats, and with no API key it returns that page source instead of an error when the page has no readable text.
- **`webclaw_core::is_consent_wall` tells a GDPR/cookie consent page apart from the page you asked for.** It reads the final URL (`consent.google.com` and other known consent hosts and paths) and, for short pages, the title. The CLI used to keep this check to itself; it now calls the shared function, so services built on `webclaw-core` can flag the same pages. CLI behaviour is unchanged.

### Fixed
- Sitemap URL lists preserve CDATA URLs and metadata, and indexes preserve CDATA URLs, including literal ampersands. Nested extension fields no longer alter page entries.
- **`only_main_content` keeps every item on listing pages.** It took the first `<article>` on the page, so a catalogue that wraps each product in its own `<article>` (books.toscrape.com, for one) came back with 1 of 20 items. A `<main>` or `role="main"` element now wins when the page has one; otherwise several `<article>` elements are extracted together through their closest shared container. A page with a single `<article>` extracts as before.
- **Sitemap discovery loads child sitemaps 8 at a time.** It fetched them one by one, so a large sitemap index or a site without a `Sitemap:` line in robots.txt ran out of time after a few sitemaps and returned a handful of URLs. The URLs found are the same; they arrive several times faster.
- **Collapsed sections that hold a data table are extracted again.** Since 0.7.0 webclaw drops content a page hides, so hidden text can't slip instructions into what an LLM reads. That also dropped collapsed sections such as a download list behind a closed tab, so extraction from those pages came back empty. A hidden block now stays when it holds a table with at least three rows of filled cells. Hidden text, menus, single rows and empty template tables are still dropped.

## [0.7.4] - 2026-11-11

### Security
- **The self-hosted REST server refuses requests from other websites when it runs without an API key.** A web page could call a `webclaw-server` running on your machine in open mode, directly or through DNS rebinding, and read the responses. In open mode the server now answers 403 when a request's `Origin` is not a localhost address, or when its `Host` is not localhost while the server listens on loopback, and CORS allows only localhost origins. Nothing changes when `WEBCLAW_API_KEY` is set. If you run an open-mode server behind a reverse proxy under your own domain, set an API key. Thanks to Liam Giannini for the report.

## [0.7.3] - 2026-11-10

### Fixed
- **MCP tools load in Claude Code when the server starts slowly.** Claude Code first asks the server what it supports and falls back to the classic handshake when the answer comes late, which `npx` on Windows can cause. The server then refused the tool list with "request _meta is missing or has malformed required fields". It now accepts both, so the tools load either way.
- **Large files on slow connections finish downloading.** A response that was still arriving when the time budget ran out was cut off and reported as unreachable. A download now keeps going as long as data keeps arriving, up to 60 seconds in total. A server that sends nothing still times out at the usual budget.
- **PDF extraction uses less memory.** webclaw kept two parsed copies of a PDF while reading its text and now keeps one. Peak memory on large PDFs dropped by a third or more in our tests.

## [0.7.2] - 2026-11-04

### Fixed
- **The MCP `scrape` tool says when a page needs JavaScript.** In a `webclaw-mcp` built without the `browser` feature and run without `WEBCLAW_API_KEY`, a page that builds its content with scripts still comes back as fetched, followed by a one-line notice that it needs JavaScript and how to get it rendered.
- **The prebuilt MCP server renders through the hosted API.** The prebuilt `webclaw-mcp` binaries have no local browser, so `render: "always"`, `wait_for`, `solve` and `actions` on `scrape` and the `screenshot` tool used to fail with a build error even when `WEBCLAW_API_KEY` was set. With a key they now run through the hosted API; `screenshot` returns PNG images that way. Without a key they return one error that says how to get rendering. `capture_network`, cookies on a rendered page, JPEG, PDF and MHTML captures, and the `nth`, `all`, `repeat` and scroll `selector` step options still need a build with `--features browser`, and the error says so.

## [0.7.1] - 2026-11-03

### Fixed
- **Claude replies work with current models.** The Anthropic client reads the first text block of a reply and no longer sends `temperature`, which current Claude models reject.
- **Reddit works again.** Threads, subreddits, listings and search are read from Reddit's public feeds. Threads return the post and up to 500 comments. Scores and reply nesting are not available this way, so `score` is `null` and comments come back as a flat list.
- **Substack posts come back whole.** The `substack_post` vertical's `body_text` was only the first paragraph; it is now the text of the whole post.
- **Fake-IP DNS no longer blocks every page.** `WEBCLAW_ALLOW_CIDRS` (comma-separated CIDRs or addresses) lets webclaw fetch private or reserved ranges you list, such as `198.18.0.0/15` handed out by TUN-mode proxies, in the CLI, the MCP server and the self-hosted server. Loopback, link-local, multicast and cloud metadata addresses stay blocked whatever it lists. Unset, nothing changes.
- **YouTube transcripts.** The `youtube_video` vertical returns `transcript` (`lang`, timed `segments`, joined `text`). The caption URLs in YouTube's web page answer with an empty body, so `caption_tracks` now lists URLs from YouTube's app player API, which can be fetched. When that API does not answer, `transcript` is `null` and the page's URLs are kept.
- **Reddit comment scores.** The `reddit` vertical fills `score` for the first page of a thread's comments from Reddit's server-rendered comment tree. Comments past the first page and the post itself still have `score: null`.
- **Pages streamed by React servers keep their content.** Sites built with streaming server rendering send the page body in hidden blocks that the browser reveals right away. Since 0.7.0 those blocks were dropped as hidden text, so such pages came back empty or missing their main section.
- **A rate-limited page gets its retry again.** Since 0.7.0 a 429 or 5xx whose `Retry-After` did not fit the time budget came back with no retry. It now retries after the short pause, as 0.6 did, and still waits the full `Retry-After` when it fits.

## [0.7.0] - 2026-10-19

### Added
- **Local JavaScript rendering.** Built with the `browser` feature (`cargo build --release --features browser`), webclaw renders pages in your local Chrome when the HTTP response has no content yet. `--render auto|always|never`, `--wait-for <css>` and `--cdp-url` for a browser that is already running. Rendering works in single pages, batches, crawls and the MCP `scrape`, `crawl` and `batch` tools, with one shared browser per run. `webclaw --version` shows `+browser` when the feature is built in. The prebuilt release binaries are built without it.
- **Page actions.** `--actions` (JSON inline or `@FILE`) runs ordered steps in the rendered page before webclaw reads it: `click`, `type`, `press`, `scroll`, `wait`, `waitForSelector` and `executeJavascript`, whose values come back as `js_results`. `click` and `scroll` take `repeat` for "load more" buttons and infinite scroll, and `--scroll` scrolls to the end. The MCP `scrape` and `screenshot` tools take the same `actions`.
- **Screenshots, PDFs and MHTML.** `--screenshot FILE` (PNG or JPEG, `--full-page`), `--save-pdf FILE` (`--paper`, `--landscape`, `--print-background`, `--scale`) and `--save-mhtml FILE`. The new MCP `screenshot` tool returns images, and PDF or MHTML with `format`.
- **Network capture.** `--capture-network[=PATTERN]` returns the XHR and fetch responses a rendered page loads, so you get the JSON an app reads from its API. Credential headers and query parameters are redacted unless you pass `--capture-credentials`. MCP: `capture_network` on `scrape`.
- **Persistent browser profile.** `--browser-profile DIR` (MCP: `WEBCLAW_BROWSER_PROFILE`) keeps cookies, local storage and IndexedDB between runs, so a login made once holds. A profile in use by another browser is refused with the owner named.
- **Cloudflare challenge pages in the local browser.** `--solve` (MCP: `solve` on `scrape`) loads pages that first show a Cloudflare challenge. The README covers how it works and its limits.
- **Resource blocking while rendering.** `--block images,fonts,media` (MCP: `block` on `scrape` and `crawl`).
- **Local renders use your Chrome's own User-Agent.**
- **CSS selectors and XPath.** `--select` and `--xpath` pick values from a page, and `--field NAME=SELECTOR` builds one JSON record per match. The new MCP `select` tool does the same. Both run without an LLM.
- **Data tables as JSON.** `--tables` returns each data table as `{caption, headers, rows}`, with spanning cells laid out like a browser does and layout tables skipped. MCP: `tables` on `select`.
- **Find by text, and find similar.** `--find-text`, `--find-regex` and `--similar`: give one example element and get every element like it, plus a CSS selector that picks them all. MCP: `text`, `regex` and `similar` on `select`.
- **Keep only what answers a question.** `--query "..."` returns the paragraphs that answer it under their headings instead of the whole page. MCP: `query` on `scrape`.
- **Question-guided crawls.** `--crawl --query "..."` fetches the links most likely to answer first and lists pages best match first, each with a `relevance`. `--stop-when-answered` ends the crawl once the answer looks found. MCP: `query` and `stop_when_answered` on `crawl`.
- **Chunks for retrieval.** `--chunk TOKENS` and `--chunk-overlap TOKENS` split pages into chunks that keep sentences, tables and code blocks whole, each with its heading path and a token estimate. MCP: `chunk` and `chunk_overlap` on `scrape` and `crawl`.
- **Markdown with numbered link citations.** `--citations` moves inline links into a numbered list at the end of the page. MCP: `citations` on `scrape`, `crawl` and `batch`.
- **WARC archives.** `--warc FILE` records the HTTP responses of one page, several, or a whole crawl in the format web archives use.
- **Opt-in disk cache.** `--cache` stores fetched pages in `WEBCLAW_CACHE_DIR` or `~/.cache/webclaw`, so a rerun answers from disk.
- **MCP over HTTP.** `webclaw-mcp --http [ADDR]` serves the tools to several agents or another machine. It requires a bearer token from `WEBCLAW_MCP_TOKEN` unless started with `--no-auth`.
- **Every browser profile by name.** `--browser` (MCP: `browser` on `scrape`) accepts `chrome`, `chrome-macos`, `firefox`, `safari`, `safari-ios`, `edge` and `random`.
- **More sources and filters for `--map`.** `--map-source sitemap,cc` adds URLs from the public Common Crawl index, and `--path-prefix`, `--include-paths`, `--exclude-paths` and `--query` now apply to `--map`. MCP: `source`, `limit` and `query` on `map`.
- **Crash-safe crawls.** `-f jsonl` streams one JSON object per page as it finishes, and `--crawl-state` checkpoints about once a second, so a killed crawl resumes where it stopped and keeps its page budget.
- **A Python package that bundles the CLI** in `python/`, built with maturin. It is not published yet.
- **Reproducible benchmarks.** Each script in `benchmarks/` reruns one comparison against open-source tools with a single command.

### Changed
- **Package metadata names the licence `AGPL-3.0-only`**, the current SPDX identifier. `AGPL-3.0` was retired and meant the same; the licence itself is unchanged.
- **Crawls respect robots.txt by default.** Disallowed URLs are skipped, redirects are checked again, and `Crawl-delay` spaces requests to its host. Opt out with `--ignore-robots` (MCP and the OSS server: `ignore_robots`). Results report `skipped_by_robots`.
- **`--delay` spaces requests per host.** It is the shortest time between two requests to the same host, shared by all crawl workers. Before, each worker slept on its own, so `--concurrency 4 --delay 500` still sent about six requests a second.
- **The crawler reaches more pages.** It runs a pool of workers instead of one depth level at a time, and follows links from the whole page, navigation included, not only from the extracted content.
- **Text a browser never shows is dropped.** `<template>`, the `hidden` attribute and inline `display:none` or `visibility:hidden` no longer reach the output, which keeps hidden prompt-injection text away from agents. Tab panels and `aria-hidden` content stay.
- **Every scrape retries the same way.** A 429 or 5xx response gets a second attempt that honors `Retry-After` when it fits the time budget, and the CLI prints a warning when it retries.
- **`--raw-html` exits 1 on HTTP errors.** It still prints the body.
- **The MCP server refuses an unknown browser name** instead of using Chrome, and lists the valid names.
- **`--screenshot` and `--save-pdf` refuse output flags they would ignore**, such as `-f`, `--query` and `--output-dir`.
- **The MCP server has 14 tools** with the new `select` and `screenshot`. The `webclaw-mcp` release binary grows from 23.9 MB to 26.6 MB.

### Fixed
- **The desktop Safari profile works again.** It refused every HTTP/2 response, and `random` picked it one time in five.
- **SOCKS proxies are refused with a clear message.** They were advertised but never connected.
- **Crawls keep pages whose links redirect to the same page** with a trailing slash added or the scheme changed. They were dropped while robots.txt was respected.
- **The MCP `map` tool finds URLs on sites without a sitemap**, with a short crawl as the CLI does. It returned 0 URLs.
- **The MCP `crawl` tool honors `WEBCLAW_PROXY`.**
- **Pages nested tens of thousands of elements deep no longer crash extraction.**

### Security
- **Rendered pages cannot reach private addresses.** Every request of every page, frame and worker, redirects and WebSockets included, goes through the same public-address check as the HTTP client.
- **Stopping the CLI or the MCP server closes its browser.** SIGTERM from a process manager or container runtime shuts down every Chrome webclaw launched and deletes its temporary profile.

## [0.6.24] - 2026-09-18

### Fixed
- **Cloud fallback keeps the data later steps need.** When a scrape runs through the cloud API and the command also asks for a diff, a summary or an extraction, the cloud request now asks for the full structured result instead of the display format, so those steps no longer fail on a response that never carried their input.
- **The cloud API base can be pointed elsewhere.** `WEBCLAW_API_URL` now applies when a key is supplied directly, not only when the client is built with an explicit base, so the CLI and the MCP server can run against a different endpoint.


## [0.6.23] - 2026-09-11

### Added
- **Content in `<noscript>` fallbacks is recovered.** When the selected region has almost no visible text, readable text from a `<noscript>` block inside it is used instead. Exclude selectors still apply, and the text appears once.

### Changed
- **Unusable pages fail with a reason.** When a target answers with an HTTP error status, returns no readable text, or serves a sign-in wall, an access check, or an error screen, extraction returns an error that names the cause instead of passing that screen off as the page. An explicit selection that matches no text still succeeds with empty content. With a webclaw API key configured, the CLI and the MCP server retry these pages through the cloud API. Library callers get two new `FetchError` variants, `UpstreamStatus` and `Content`, so an exhaustive `match` on `FetchError` needs new arms.
- **Selectors and main-content mode are final.** A short selected region no longer widens to the whole page, and text recovered from embedded page data, script state, or the Reddit and YouTube shortcuts no longer adds content from outside your selection. Main-content mode on a page without a main region still falls back to automatic extraction.
- **Windows installation is documented and tested.** The README walks through the prebuilt ZIP and a source build, and CI installs both on a hosted Windows runner and runs a smoke test.

### Removed
- **The MCP `lead` and `lead_batch` tools.** Lead enrichment is retired, so the MCP server no longer advertises these tools or their input schemas, and `create-webclaw` no longer lists them. The 12 remaining tools, including `research`, work as before.

### Fixed
- **Excluding one element keeps the page's hero.** An exclude selector aimed elsewhere no longer drops the recovered hero title and tagline.
- **Cookie banners, modals, and overlays stay out of recovered headings.** A class name that only contains "modal", such as `free-modal-container`, no longer hides a real hero section.
- **Translation tables and privacy settings embedded in scripts are not treated as page text.**
- **Plain text matches the markdown.** The plain-text format is derived from the final content, so it includes the same recovered sections and leaves out the same excluded ones.
- **JSON-LD with some non-ASCII characters parses whole.** Structured data containing characters whose lowercase form has a different byte length, such as `İ` or `ẞ`, is no longer cut at the wrong place.
- **The CLI cloud fallback prints the format you asked for.** `--format html` requests raw HTML from the cloud API, and text, LLM, and HTML output read the matching fields of the cloud response.

### Performance
- **Faster JSON-LD parsing on long pages.** Finding the end of each block no longer lowercases a copy of the rest of the page, work that grew with the number of blocks times the page size.

### Security
- **Release artifacts are checked before reuse.** The Docker and Homebrew release jobs verify every downloaded binary against the release `SHA256SUMS`, a release tag must match the workspace version, changelog, and launcher metadata before anything publishes, and every workflow pins its actions to a commit.

## [0.6.22] - 2026-08-30

### Added
- **An additional optional hosted model provider.** Extraction and summarization can use another OpenAI-compatible routing service when it is configured, without changing provider priority for existing users.
- **Cleaner managed-service model discovery.** Hosted deployments can now avoid probing local inference services that are not part of their configuration. Local CLI and self-hosted behavior is unchanged.

### Fixed
- **A request the MCP server understands but cannot serve yet now says so accurately.** A request arriving before the connection is set up was refused with "method not found", even when the server implements that method and the request was simply missing information the newest protocol revision requires. It now answers "invalid params" and names what was missing, so a caller is pointed at their own request rather than at a feature they think is unimplemented. A method the server genuinely does not have still answers "method not found".
- **Encoded characters survive document and sitemap parsing.** DOCX text, metadata, sitemap URLs, and attributes no longer lose decoded entity references.
- **Valid PDFs with a late header are accepted.** Files whose PDF marker appears near the end of the permitted prefix are no longer rejected at the boundary.

### Security
- **Document parsing is patched and bounded.** PDF, spreadsheet, and XML dependencies were upgraded, and pathological PDFs are rejected before page processing can grow without a practical limit.

## [0.6.21] - 2026-08-16

### Fixed
- **A single unreadable line no longer ends an MCP session.** One line the server could not parse, including a blank line, ended the connection and was reported as if the client had hung up — even when a perfectly valid request followed on the next line. Bad lines are now skipped and the session continues. A batched request, which the server does not accept, now answers with an explicit error instead of closing.

### Changed
- **The MCP server now speaks the current protocol revision (2026-07-28) with clients that ask for it.** Clients that negotiate an older revision are unaffected and continue to work exactly as before.

## [0.6.20] - 2026-08-16

### Fixed
- **The MCP server no longer exits when a client speaks before the handshake.** A request sent ahead of `initialize` ended the process without a reply, so the client saw a closed pipe instead of an error. Newer MCP clients open a connection by asking the server which protocol era it supports, then fall back to the classic handshake on that same connection — a server that exits takes the connection with it, so the fallback never runs and the client cannot connect at all. Such requests are now answered with JSON-RPC `-32601`, the same answer an unknown method already gets once connected, and the connection stays up. Stray notifications before the handshake are ignored rather than fatal. Nothing is executed early, and clients that connect the classic way are unaffected.

## [0.6.19] - 2026-08-10

### Performance
- **Sitemap discovery skips redundant probes.** A site that declares its sitemaps in `robots.txt` was still having 8 guessed paths probed on top, which cost real time for no gain: on one site declaring 11 sitemaps, the probes took 3 seconds of a 15-second budget and most of them 404'd. Discovery on such sites is now 1.6–1.9x faster with identical results. Sites that declare no sitemaps are unaffected and still use the fallback paths.
- **Partial sitemap results survive a timeout.** A caller that bounded discovery with a deadline previously got nothing back when the deadline passed, discarding everything already parsed. `discover_within` now returns what it found.

## [0.6.18] - 2026-08-06

### Added
- **Crawl without a page limit.** `CrawlConfig.max_pages` is now `Option<usize>`; `None` crawls until the site is exhausted or you cancel. Expose it as `--max-pages 0` on the CLI, `max_pages: 0` on the MCP `crawl` tool, and `max_pages: 0` on the self-host server, whose 500-page ceiling is gone. Defaults are unchanged, so a caller who says nothing still gets a bounded crawl.
- **Streaming batch.** `POST /v1/batch` accepts `"stream": true` and answers with NDJSON — one result per line, written as each URL finishes — so a batch of ten and a batch of ten thousand cost the same in memory. The maximum batch size is gone with it. Backed by a new `FetchClient::fetch_and_extract_batch_stream`, which keeps at most `concurrency` fetches in flight instead of starting one task per URL up front.
- **Crawl streaming mode.** `CrawlConfig.stream_only` drops each page after reporting it on `progress_tx` instead of collecting it, so peak memory stays flat regardless of page count. This is what makes an unbounded crawl practical; collecting callers are unaffected.
- **Chronopost parcel tracking extractor.** `webclaw vertical chronopost <tracking-url>` — also available as the `vertical_scrape` MCP tool and `POST /v1/scrape/chronopost` — returns the current status, the milestone progress bar, and the full scan-event history as typed JSON. The tracking page itself renders its content after load, so a plain fetch of it returns an empty document; this extractor reads the underlying data directly.

### Fixed
- **A fetch now honours one time budget instead of compounding several.** The HTTP client applies `timeout` twice per attempt — once for the response head, then again for the body — and the retry loop ran two attempts with a pause between them, so a 12-second timeout permitted 49 seconds of wall clock. A new `total_timeout` (default: twice `timeout`) bounds the whole operation, attempts included. A single slow-but-successful page is unaffected; a dead host stops costing four budgets.
- **Healthy Cloudflare-fronted pages are no longer mistaken for challenge pages.** Cloudflare adds a small JavaScript-detection snippet to ordinary, successfully served pages. webclaw matched on part of that snippet's path, so any page carrying it was treated as a bot challenge and needlessly escalated to the cloud API — which then reported an unsolvable challenge that was never there. Detection now keys on markers that only appear on a real interstitial, and covers both path forms the snippet is served under.

### Performance
- **Response bodies are no longer copied twice.** Decoding a fetched page to text handed the existing buffer to `String` rather than allocating a second one and copying into it: 500 KB pages went 337 µs → 55 µs, 16 MB went 5.3 ms → 1.5 ms, and peak memory per in-flight fetch halved. The connection pool also no longer caps itself below the client default, which was forcing reconnects on HTTP/1.1 origins under concurrency.

## [0.6.17] - 2026-08-03

Reconciles the repo with what the MCP registry has been advertising since
2026-07-22. The registry entry for 0.6.17 was published then, but no matching
tag was ever cut, so `0.6.16` remained the newest release while the registry
pointed at a version that did not exist.

### Changed
- **Dropped a competitor's name from the project description.** The MCP registry
  manifest was reworded in 0.6.17 (already live); the Chinese README still
  carried the same phrasing and is now aligned with the English one. Both now
  describe webclaw on its own terms: open source and self-hostable.

## [0.6.16] - 2026-07-22

### Added
- **`@webclaw/mcp` — zero-install MCP launcher.** `npx -y @webclaw/mcp` downloads the prebuilt `webclaw-mcp` binary once, verifies it against the release `SHA256SUMS`, caches it, and runs it as an MCP stdio server. This is now the canonical way to add webclaw to an MCP client (`{"command": "npx", "args": ["-y", "@webclaw/mcp"]}`) — no Rust build — and it makes the server introspectable in MCP registries (Glama, Smithery, the MCP registry). `create-webclaw` stays as the auto-detect installer.
- **Atlas Cloud provider in the LLM chain (opt-in).** Set `ATLASCLOUD_API_KEY` to add [Atlas Cloud](https://atlascloud.ai) as a provider for the LLM features (extraction, summarization). It's added at the end of the chain — Ollama → OpenAI → Gemini → Anthropic → Atlas Cloud — so it only runs when you configure it and never preempts an already-configured provider. Override the model with `ATLASCLOUD_MODEL` (default `qwen/qwen3.5-flash`) and the endpoint with `ATLASCLOUD_BASE_URL`.

### Fixed
- **`--urls-file` with a single URL now works.** A file containing exactly one URL (with no positional URL on the command line) was rejected with *"no input provided"*: it fell between the batch path, which skips single-entry files, and the single-URL path, which only reads positional arguments. A lone file URL is now treated exactly like `webclaw <url>`, so it works with stdout, `--output-dir`, `--brand`, `--diff-with`, `--crawl`, `--watch`, and the LLM paths.

## [0.6.15] - 2026-07-18

### Added
- **`lead` and `lead_batch` MCP tools.** Turn a company URL into an outreach-ready lead — founders and leadership with their LinkedIn and X, plus company summary, socials, tech stack, pricing, and public emails — straight from any MCP client (Claude Desktop, Cursor, Claude Code, …). `lead` enriches one company; `lead_batch` enriches up to 25 at once and blocks until the batch finishes. Both require `WEBCLAW_API_KEY`.

### Fixed
- **`webclaw --help` no longer prints secret environment values.** Secret env vars are masked in help output instead of being shown in the clear.

## [0.6.14] - 2026-06-27

A distribution release: the extraction engine is unchanged from 0.6.13, but the
Linux binaries now run on far more systems.

### Added
- **Static musl Linux binaries** (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`) that run on any Linux regardless of glibc — Alpine, Amazon Linux 2023, RHEL 9, and older distros. Built with cargo-zigbuild and shipped alongside the existing gnu binaries.

### Changed
- **gnu Linux binaries now run on older glibc.** They are built on Ubuntu 22.04 (glibc 2.35) instead of the latest runner (glibc 2.39), so they start on Debian 12, Ubuntu 22.04, and other LTS distros that previously failed with `version 'GLIBC_2.38' not found`.

### Fixed
- **`create-webclaw` install (`create-webclaw@0.1.5`)** failed on every platform: it looked up the wrong release-asset name and used `unzip` (absent on Windows), silently falling back to `cargo install`. It now downloads the correct versioned asset, extracts via PowerShell on Windows, lifts the binary out of the archive's versioned subdirectory, and surfaces GitHub API rate-limit errors instead of hiding them.
- **Self-hosting setup scripts** wrote `WEBCLAW_AUTH_KEY` into the generated `.env`, but the server reads `WEBCLAW_API_KEY` — on a public bind this made the server refuse to start. `setup.sh` and `deploy/hetzner.sh` now write the correct variable.

## [0.6.13] - 2026-06-17

### Performance
- Faster content extraction with byte-identical output. The markdown noise filter no longer recompiles its CSS selectors on every element; the vertical extractors share a single Open Graph meta parse instead of re-scanning the page per field; the JavaScript sandbox is skipped entirely when a page has no JS-assigned data (and reuses the already-parsed document instead of re-parsing); and the HTTP client now tunes its connection pool (connect timeout, idle-pool reuse, keep-alive) for better connection reuse across requests.

## [0.6.12] - 2026-06-17

### Added
- **Standalone web search** using your own [Serper.dev](https://serper.dev) key — no hosted webclaw account needed. Available across the CLI (`webclaw search "query" --num 5 --scrape`, key via `--serper-key` or `SERPER_API_KEY`), the MCP `search` tool (local-first when `SERPER_API_KEY` is set, hosted API otherwise), and the self-hosted REST server (`POST /v1/search`, enabled when started with `SERPER_API_KEY`). With `--scrape`, the top result pages are fetched and extracted to markdown.
- **Layered URL discovery for `--map`**: when a site has no sitemap or only a thin one, map now falls back to a bounded same-origin crawl and harvests links from every fetched page plus the unfetched frontier, returning far more URLs. Adds gzipped-sitemap (`.xml.gz`) support, deeper sitemap-index recursion, more fallback paths, and `--map-pages` / `--no-map-crawl` / `--map-limit` controls. Crawler logs now go to stderr so `--map --format json` stays machine-parseable.

### Fixed
- MCP tools now accept boolean arguments whether the client sends them as JSON booleans or as the strings `"true"`/`"false"` (case-insensitive). Some MCP clients (e.g. Claude Desktop) send booleans as strings, which previously failed the call with a deserialization error. Affects `scrape` (only_main_content), `crawl` (use_sitemap), `research` (deep), and `search` (scrape). This completes the earlier numeric-parameter fix.

## [0.6.11] - 2026-06-16

### Added
- New **Google Gemini** provider in the LLM provider chain. Set `GEMINI_API_KEY` (and optionally `GEMINI_MODEL`, default `gemini-2.5-flash`) to enable it; the chain tries Ollama → OpenAI → Gemini → Anthropic and uses the first available provider.

### Fixed
- The Anthropic provider's default model pointed at a retired model id that now returns `404`, which could fail extraction/summarization when falling back to Anthropic. It now defaults to a current model and is overridable via `ANTHROPIC_MODEL`.

## [0.6.10] - 2026-06-15

### Fixed
- MCP tools that take numeric arguments now accept those values whether the client sends them as numbers or as numeric strings. Some MCP clients (e.g. Claude Desktop) send `"5"` instead of `5`, which previously failed the call with a deserialization error. Affects `crawl` (depth, max_pages, concurrency), `batch` (concurrency), `search` (num_results), and `summarize` (max_sentences).

## [0.6.9] - 2026-06-10

### Fixed
- The multi-arch Docker image (linux/amd64 + linux/arm64) now publishes reliably on each release. The build moved to Buildx so registry pushes no longer fail intermittently, and the Homebrew formula update that depends on it is no longer skipped.

## [0.6.8] - 2026-06-10

### Fixed
- Pages with multibyte text (accented or CJK characters) no longer panic or get mangled during extraction. API-endpoint discovery now cuts oversized scripts on a character boundary instead of crashing mid-character, and structured-data parsing preserves non-ASCII string values instead of turning them into mojibake.
- LLM error messages from a provider no longer panic when the error body contains multibyte characters near the truncation point.
- LLM provider requests now have explicit connect and overall timeouts, so a stalled or unreachable provider fails fast instead of hanging.
- Batch extraction in the MCP server no longer aborts the whole batch when a single URL fails to resolve; bad URLs are reported as individual per-URL errors and the rest still run.
- CLI crawl and batch runs now wait for the completion webhook to actually send before exiting, replacing a fixed delay that could cut the request off or waste time.
- Homepage warm-up requests now include the port for hosts on a non-default port, so those sites are warmed correctly.

---

## [0.6.7] — 2026-06-09

### Changed
- Updated the HTTP/TLS engine (wreq 6.0.0-rc.29, wreq-util 3.0.0-rc.12). This pulls in upstream robustness fixes: no more panic on responses with non-UTF8 header values, a fix for short reads when decoding large compressed bodies, and the TCP nodelay setting is restored. Browser TLS fingerprints are unchanged.

---

## [0.6.6] — 2026-06-09

### Added
- Slow fetches now print a progress line to stderr every 10 seconds (`# webclaw: still fetching <url> (Ns)`) so a long request no longer looks like the CLI hung. Fast fetches stay silent and stdout is untouched.
- New `--url-encoded` flag plus a warning when a URL looks like the shell split it on `&` or `?`. The warning suggests quoting the URL; pass `--url-encoded` to silence it when the URL is intentional.

---

## [0.6.5] — 2026-06-04

### Changed
- Reddit threads extract reliably again. The old anonymous JSON endpoint is no longer available, so webclaw now reads old.reddit.com directly without an API key or JavaScript. You get the post plus the full nested comment tree, with authors, scores, timestamps, and reply nesting preserved. Comment text keeps its links and code blocks, hidden scores are reported as unknown rather than zero, and deleted comments stay in place so their replies aren't lost.

---

## [0.6.4] — 2026-05-19

### Added
- API surface discovery: a new module extracts the API endpoints embedded in a page's inline scripts and linked JavaScript bundles. It surfaces relative REST paths, absolute URLs, GraphQL operations, and WebSocket endpoints that a sitemap alone cannot reveal. A built-in noise filter drops schema.org and json-schema.org references, bare framework paths, and other non-API matches so the result stays focused on the real surface.

---

## [0.6.3] — 2026-05-19

### Fixed
- Hardened resource and path-safety limits across the CLI, MCP server, and self-hosted API: oversized or highly compressed responses are capped while streaming, deeply nested page data can no longer exhaust memory, output filenames stay inside the chosen directory, webhook URLs are validated like every other fetch, and multibyte search queries no longer crash slug generation.

---

## [0.6.2] — 2026-05-18

### Fixed
- Cleaned up `--format llm` output on noisy news and documentation pages. Comment-count links, bare page-number paragraphs, pagination leftovers such as `0 Next`, and duplicated JSON-LD article bodies are now removed before they reach the LLM context.
- The CLI now recognizes common cookie-consent redirects and prints a clearer warning when a page returns a consent wall instead of usable content.
- The CLI keeps noisy parser warnings from real-world malformed HTML out of stderr by default. `WEBCLAW_LOG` still lets advanced users opt into deeper parser logs.

Thanks to Nenad Oric (`@devnen`) for the report and patch work in PR #43.

---

## [0.6.1] — 2026-05-12

### Fixed
- Hardened URL safety across the CLI, MCP server, and self-hosted API paths so local and private network targets are rejected more consistently, including after DNS resolution and redirects.
- Added a timeout around inline JavaScript data extraction so hostile pages cannot keep the extractor busy forever.
- Tightened Amazon and eBay URL recognition so deceptive hosts are rejected while common international marketplaces still work.
- Avoided unnecessary decoding work on large responses during bot-challenge detection.
- Reduced release workflow token permissions so build jobs run with narrower GitHub access.

---

## [0.6.0] — 2026-05-10

### Fixed
- Improved `--format llm` output quality on modern news and documentation pages. Framework hydration blobs and low-value page chrome structured-data records are now filtered out before they can flood the LLM context, while content-bearing Schema.org records are preserved. Thanks and congrats to Nenad Oric (`@devnen`) for the contribution in PR #37.
- Fixed element-to-text spacing so adjacent inline nodes no longer smash words together, while punctuation stays attached on real pages such as docs, forums, and reference sites.
- Removed common screen-reader-only link chrome such as "opens new tab" from LLM body text and link labels without stripping ordinary prose that happens to mention external links.

---

## [0.5.9] — 2026-05-06

### Fixed
- LLM providers now support `ANTHROPIC_BASE_URL` for Anthropic-compatible proxies, plus an `OPENAI_RESPONSE_FORMAT_TYPE` override for OpenAI-compatible backends such as LM Studio. Thanks to Toti (`@Toti330`) for the report.

---

## [0.5.8] — 2026-05-04

### Added
- GitHub Releases now include a Windows x86_64 `.zip` with `webclaw.exe`, `webclaw-mcp.exe`, and `webclaw-server.exe`. Thanks to Suryansh Mishra (`@notrealsuryansh`) for the contribution.

### Fixed
- Improved brand extraction results for modern sites with large app shells. Brand colors, fonts, and logos are now less likely to be polluted by login widgets, customer-logo grids, icon fonts, or generated CSS noise.

### Docs
- Refreshed the README badges with a cleaner shieldcn style. Thanks to Justin Levine (`@jal-co`) for the contribution, and shout-out to his open-source [shieldcn](https://github.com/jal-co/shieldcn) project.

---

## [0.5.7] — 2026-04-30

### Security
- Hardened server-side URL fetching against SSRF by rejecting private/internal IP ranges and unsafe redirect targets across CLI, MCP, and the self-hosted REST server. Thanks to KairoKid (`@dodge1218`) for the responsible report.

### Docs
- README header now uses an `<h1>webclaw</h1>` instead of an `<h3>` slogan. The repo had no heading-level brand anchor before, only a banner image, so search engines indexing the README were missing the canonical brand signal. The new heading is what GitHub renders as the title of the page and what Google co-ranks with webclaw.io.

---

## [0.5.6] — 2026-04-23

### Added
- `FetchClient::fetch_smart(url)` applies per-site rescue logic and returns the same `FetchResult` shape as `fetch()`. Reddit URLs route to the `.json` API with an identifiable bot `User-Agent`, and Akamai-style challenge pages trigger a homepage cookie warmup plus a retry. Makes `/v1/scrape` on Reddit populate markdown again.

### Fixed
- Regression introduced in 0.5.4 where the production server's `/v1/scrape` bypassed the Reddit `.json` shortcut and Akamai cookie warmup that `fetch_and_extract` had been providing. Both helpers now live in `fetch_smart` and every caller path picks them up.
- Panic in the markdown converter (`markdown.rs:925`) on single-pipe `|` lines. A `[1..len-1]` slice on a 1-char input triggered `begin <= end`. Guarded.

---

## [0.5.5] — 2026-04-23

### Added
- `webclaw --browser safari-ios` on the CLI. Pairs with `--proxy` for DataDome-fronted sites that reject desktop profiles.

---

## [0.5.4] — 2026-04-23

### Added
- New `BrowserProfile::SafariIos` for Safari iOS 26 fingerprinting. Pairs with a country-matched residential proxy for sites that reject non-mobile profiles.
- `accept_language_for_url(url)` and `accept_language_for_tld(tld)` helpers. Returns a locale-appropriate `Accept-Language` based on the URL's TLD, with `en-US` as the fallback.

### Changed
- Chrome browser fingerprint refreshed for current Cloudflare bot management. Fixes 403 challenges on several e-commerce and jobs sites.
- Bumped `wreq-util` to `3.0.0-rc.10`.

---

## [0.5.2] — 2026-04-22

### Added
- **`webclaw vertical <name> <url>` subcommand on the CLI.** Runs a specific vertical extractor and prints typed JSON (pretty-printed by default, `--raw` for single-line). Example: `webclaw vertical reddit https://www.reddit.com/r/rust/comments/abc/` returns `{post: {title, author, points, ...}, comments: [...]}`. URL-mismatch errors surface cleanly as `"URL '...' does not match the '...' extractor"` on stderr with exit code 1.

- **`webclaw extractors` subcommand on the CLI.** Lists all 28 vertical extractors with name, label, and one URL pattern sample. `--json` emits the full catalog as JSON (same shape as `GET /v1/extractors`) for tooling. Covers discovery for users who don't know which vertical to pick.

- **`vertical_scrape` and `list_extractors` tools on `webclaw-mcp`.** Claude Desktop / Claude Code users can now call any of the 28 extractors by name from an MCP session. Tool count goes from 10 to 12. `list_extractors` takes no args and returns the full catalog; `vertical_scrape` takes `{name, url}` and returns the typed JSON payload. Antibot-gated verticals still auto-escalate to the webclaw cloud API when `WEBCLAW_API_KEY` is set.

### Changed
- Server-info instruction string in `webclaw-mcp` now lists all 12 tools (previously hard-coded 10). Also `webclaw --help` on the CLI now shows the three subcommands: `bench`, `extractors`, `vertical`.

---

## [0.5.1] — 2026-04-22

### Added
- **`webclaw_fetch::Fetcher` trait.** Vertical extractors now consume `&dyn Fetcher` instead of `&FetchClient` directly. The trait exposes three methods (`fetch`, `fetch_with_headers`, `cloud`) covering everything extractors need. Callers that already held a `FetchClient` keep working unchanged: `FetchClient` implements `Fetcher`, blanket impls cover `&T` and `Arc<T>`, so `&client` coerces to `&dyn Fetcher` automatically.

  The motivation is the split between OSS (wreq-backed, in-process TLS fingerprinting) and the production API server at api.webclaw.io (which cannot use in-process fingerprinting per the architecture rule, and must delegate HTTP through the Go tls-sidecar). Before this trait, adding vertical routes to the production server would have required importing wreq into its dependency graph, violating the separation. Now the production server can provide its own `TlsSidecarFetcher` implementation and pass it to the same extractor dispatcher the OSS server uses.

  Backwards compatible. No behavior change for CLI, MCP, or OSS self-host.

### Changed
- All 28 extractor `extract()` signatures migrated from `client: &FetchClient` to `client: &dyn Fetcher`. The dispatcher functions (`extractors::dispatch_by_url`, `extractors::dispatch_by_name`) and the cloud escalation helpers (`cloud::smart_fetch`, `cloud::smart_fetch_html`) follow the same change. Tests and call sites are unchanged because `&FetchClient` auto-coerces.

---

## [0.5.0] — 2026-04-22

### Added
- **28 vertical extractors that return typed JSON instead of generic markdown.** New `webclaw_fetch::extractors` module with one extractor per site. Dev: reddit, hackernews, github_repo / github_pr / github_issue / github_release, crates_io, pypi, npm. AI/ML: huggingface_model, huggingface_dataset, arxiv, docker_hub. Writing: dev_to, stackoverflow, youtube_video. Social: linkedin_post, instagram_post, instagram_profile. Ecommerce: shopify_product, shopify_collection, ecommerce_product (generic Schema.org), woocommerce_product, amazon_product, ebay_listing, etsy_listing. Reviews: trustpilot_reviews, substack_post. Each extractor claims a URL pattern via a public `matches()` fn and returns a typed JSON payload with the fields callers actually want (title, price, author, rating, review count, etc.) rather than a markdown blob.
- **`POST /v1/scrape/{vertical}` on `webclaw-server` for explicit vertical routing.** Picks the parser by name, validates the URL plausibly belongs to that vertical, returns the same shape as `POST /v1/scrape` but typed. 23 of 28 verticals also auto-dispatch from a plain `POST /v1/scrape` because their URL shapes are unique enough to claim safely; the remaining 5 (`shopify_product`, `shopify_collection`, `ecommerce_product`, `woocommerce_product`, `substack_post`) use patterns that non-target sites share, so callers opt in via the `{vertical}` route.
- **`GET /v1/extractors` on `webclaw-server`.** Returns the full catalog as `{"extractors": [{"name": "...", "label": "...", "description": "...", "url_patterns": [...]}, ...]}` so clients can build tooling / autocomplete / user-facing docs off a live source.
- **Antibot cloud-escalation for 5 ecommerce + reviews verticals.** Amazon, eBay, Etsy, Trustpilot, and Substack (as HTML fallback) go through `cloud::smart_fetch_html`: try local fetch first; on bot-protection detection (Cloudflare challenge, DataDome, AWS WAF "Verifying your connection", etc.) escalate to `api.webclaw.io/v1/scrape`. Without `WEBCLAW_API_KEY` / `WEBCLAW_CLOUD_API_KEY` the extractor returns a typed `CloudError::NotConfigured` with an actionable signup link. With a key set, escalation is automatic. Every extractor stamps a `data_source: "local" | "cloud"` field on the response so callers can tell which path ran.
- **`cloud::synthesize_html` for cloud-bypassed extraction.** `api.webclaw.io/v1/scrape` deliberately does not return raw HTML; it returns a parsed bundle (`structured_data` JSON-LD blocks + `metadata` OG/meta tags + `markdown`). The new helper reassembles that bundle back into a minimal synthetic HTML doc (JSON-LD as `<script>` tags, metadata as OG `<meta>` tags, markdown in a `<pre>`) so existing local parsers run unchanged across both paths. No per-extractor code path branches are needed for "came from cloud" vs "came from local".
- **Trustpilot 2025 schema parser.** Trustpilot replaced their single-Organization + aggregateRating shape with three separate JSON-LD blocks: a site-level Organization (Trustpilot itself), a Dataset with a csvw:Table `mainEntity` carrying the per-star distribution for the target business, and an aiSummary + aiSummaryReviews block with the AI-generated summary and recent reviews. The parser walks all three, skips the site-level Org, picks the Dataset by `about.@id` matching the target domain, parses each csvw:column for rating buckets, computes weighted-average rating + total from the distribution, extracts the aiSummary text, and returns recent reviews with author / country / date / rating / title / text / likes.
- **OG-tag fallback in `ecommerce_product` for sites with no JSON-LD and sites with JSON-LD but empty offers.** Three paths now: `jsonld` (Schema.org Product with offers), `jsonld+og` (Product JSON-LD plus OG product tags filling in missing price), and `og_fallback` (no JSON-LD at all, build minimal payload from `og:title`, `og:image`, `og:description`, `product:price:amount`, `product:price:currency`, `product:availability`, `product:brand`). `has_og_product_signal()` gates the fallback on `og:type=product` or a price tag so blog posts don't get mis-classified as products.
- **URL-slug title fallback in `etsy_listing` for delisted / blocked pages.** When Etsy serves a placeholder page (`"etsy.com"`, `"Etsy - Your place to buy..."`, `"This item is unavailable"`), humanise the URL slug (`/listing/123/personalized-stainless-steel-tumbler` becomes `"Personalized Stainless Steel Tumbler"`) so callers always get a meaningful title. Plus shop falls through `offers[].seller.name` then top-level `brand` because Etsy uses both schemas depending on listing age.
- **Force-cloud-escalation in `amazon_product` when local HTML lacks Product JSON-LD.** Amazon A/B-tests JSON-LD presence. When local fetch succeeds but has no `Product` block and a cloud client is configured, the extractor force-escalates to the cloud which reliably surfaces title + description via its render engine. Added OG meta-tag fallback so the cloud's synthesized HTML output (OG tags only, no Amazon DOM IDs) still yields title / image / description.
- **AWS WAF "Verifying your connection" detector in `cloud::is_bot_protected`.** Trustpilot serves a `~565` byte interstitial with an `interstitial-spinner` CSS class. The detector now fires on that pattern with a `< 10_000` byte size gate to avoid false positives on real articles that happen to mention the phrase.

### Changed
- **`webclaw-fetch::FetchClient` gained an optional `cloud` field** via `with_cloud(CloudClient)`. Extractors reach it through `client.cloud()` to decide whether to escalate. `webclaw-server::AppState` reads `WEBCLAW_CLOUD_API_KEY` (preferred) or falls back to `WEBCLAW_API_KEY` only when inbound auth is not configured (open mode).
- **Consolidated `CloudClient` into `webclaw-fetch`.** Previously duplicated between `webclaw-mcp/src/cloud.rs` (302 LOC) and `webclaw-cli/src/cloud.rs` (80 LOC). Single canonical home with typed `CloudError` (`NotConfigured`, `Unauthorized`, `InsufficientPlan`, `RateLimited`, `ServerError`, `Network`, `ParseFailed`) that Display with actionable URLs; `From<CloudError> for String` bridge keeps pre-existing CLI / MCP call sites compiling unchanged during migration.

### Tests
- 215 unit tests passing in `webclaw-fetch` (100+ new, covering every extractor's matcher, URL parser, JSON-LD / OG fallback paths, and the cloud synthesis helper). `cargo clippy --workspace --release --no-deps` clean.

---

## [0.4.0] — 2026-04-22

### Added
- **`webclaw bench <url>` — per-URL extraction micro-benchmark (#26).** New subcommand. Fetches a URL once, runs the same extraction pipeline as `--format llm`, and prints a small ASCII table comparing raw-HTML tokens vs. llm-output tokens, bytes, and extraction time. Pass `--json` for a single-line JSON object (stable shape, easy to append to ndjson in CI). Pass `--facts <path>` with a file in the same schema as `benchmarks/facts.json` to get a fidelity column ("4/5 facts preserved"); URLs absent from the facts file produce no fidelity row, so uncurated sites aren't shown as 0/0. v1 uses an approximate tokenizer (`chars/4` for Latin text, `chars/2` when CJK dominates) — off by ±10% vs. a real BPE tokenizer, but the signal ("the LLM pipeline dropped 93% of the raw bytes") is the point. Output clearly labels counts as `≈ tokens` so nobody confuses them with a real tiktoken run. Swapping in `tiktoken-rs` later is a one-function change in `bench.rs`. Adding this as a `clap` subcommand rather than a flag also lays the groundwork for future subcommands without breaking the existing flag-based flow — `webclaw <url> --format llm` still works exactly as before.

- **`webclaw-server` — new OSS binary for self-hosting a REST API (#29).** Until now, `docs/self-hosting` promised a `webclaw-server` binary that only existed in the hosted-platform repo (closed source). The Docker image shipped two binaries while the docs advertised three, which sent self-hosters into a bug loop. This release closes the gap: a new crate at `crates/webclaw-server/` builds a minimal, stateless axum server that exposes the OSS extraction pipeline over HTTP with the same JSON shapes as api.webclaw.io. Endpoints: `GET /health`, `POST /v1/{scrape,crawl,map,batch,extract,summarize,diff,brand}`. Run with `webclaw-server --port 3000 [--host 0.0.0.0] [--api-key <bearer>]` or the matching `WEBCLAW_PORT` / `WEBCLAW_HOST` / `WEBCLAW_API_KEY` env vars. Bearer auth is constant-time (via `subtle::ConstantTimeEq`); open mode (no key) is allowed on `127.0.0.1` for local development.

  What self-hosting gives you: the full extraction pipeline, Crawler, sitemap discovery, brand/diff, LLM extract/summarize (via Ollama or your own OpenAI/Anthropic key). What it does *not* give you: anti-bot bypass (Cloudflare, DataDome, WAFs), headless JS rendering, async job queues, multi-tenant auth/billing, domain-hints and proxy routing — those require the hosted backend at api.webclaw.io and are intentionally not open-source. The self-hosting docs have been updated to reflect this split honestly.

- **`crawl` endpoint runs synchronously and hard-caps at 500 pages / 20 concurrency.** No job queue, no background workers — a naive caller can't OOM the process. `batch` caps at 100 URLs / 20 concurrency for the same reason. For unbounded crawls use the hosted API.

### Changed
- **Docker image now ships three binaries**, not two. `Dockerfile` and `Dockerfile.ci` both add `webclaw-server` to `/usr/local/bin/` and `EXPOSE 3000` for documentation. The entrypoint shim is unchanged: `docker run IMAGE webclaw-server --port 3000` Just Works, and the CLI/URL pass-through from v0.3.19 is preserved.

### Docs
- Rewrote `docs/self-hosting` on the landing site to differentiate OSS (self-hosted REST) from the hosted platform. Added a capability matrix so new users don't have to read the repo to figure out why Cloudflare-protected sites still 403 when pointing at their own box.

### Fixed
- **Dead-code warning on `cargo install webclaw-mcp` (#30).** `rmcp` 1.3.x changed how the `#[tool_handler]` macro reads the `tool_router` struct field — it now goes through a derived trait impl instead of referencing the field by name, so rustc's dead-code lint no longer sees it. The field is still essential (dropping it unregisters every MCP tool), just invisible to the lint. Annotated with `#[allow(dead_code)]` and a comment explaining why. No behaviour change. Warning disappears on the next `cargo install`.

---

## [0.3.19] — 2026-04-17

### Fixed
- **Docker image can be used as a FROM base again.** v0.3.13 switched the Docker `CMD` to `ENTRYPOINT ["webclaw"]` so that `docker run IMAGE https://example.com` would pass the URL through as expected. That change trapped a different use case: downstream Dockerfiles that `FROM ghcr.io/0xmassi/webclaw` and set their own `CMD ["./setup.sh"]` — the child's `./setup.sh` became the first arg to `webclaw`, which tried to fetch it as a URL and failed with `error sending request for uri (https://./setup.sh)`. Both `Dockerfile` and `Dockerfile.ci` now use a small `docker-entrypoint.sh` shim that forwards flags (`-*`) and URLs (`http://`, `https://`) to `webclaw`, but `exec`s anything else directly. All four use cases now work: `docker run IMAGE https://example.com`, `docker run IMAGE --help`, child-image `CMD ["./setup.sh"]`, and `docker run IMAGE bash` for debugging. Default `CMD` is `["webclaw", "--help"]`.

---

## [0.3.18] — 2026-04-16

### Fixed
- **UTF-8 char boundary panic in `webclaw-core::extractor::find_content_position` (#16).** After rejecting a match that fell inside image syntax (`![...](...)`), the scan advanced `search_from` by a single byte. If the rejected match started on a multi-byte character (Cyrillic, CJK, accented Latin, emoji), the next `markdown[search_from..]` slice landed mid-char and panicked with `byte index N is not a char boundary; it is inside 'X'`. Repro was `webclaw https://bruler.ru/about_brand -f json`. Now advances by `needle.len()` — always a valid char boundary, and faster because it skips the whole rejected match instead of re-scanning inside it. Two regression tests cover multi-byte rejected matches and all-rejected cycles in Cyrillic text.

---

## [0.3.17] — 2026-04-16

### Changed
- **`webclaw-fetch::sitemap::parse_robots_txt` now does proper directive parsing.** The previous `trimmed[..8].eq_ignore_ascii_case("sitemap:")` slice couldn't handle "Sitemap :" (space before colon) from bad generators, didn't strip inline `# ...` comments, and would have returned empty/garbage values if a directive line had no URL. Now splits on the first colon, matches any-case `sitemap` as the directive name, strips comments, and requires the value to contain `://` before accepting it. Eight new unit tests cover case variants, space-before-colon, inline comments, non-URL values, and non-sitemap directives.
- **`webclaw-fetch::crawler::is_cancelled` uses `Ordering::Acquire`** (was `Relaxed`). Technically equivalent on x86/arm64 for single-word loads, but the explicit ordering documents the synchronization intent for readers and the compiler.

### Added
- **`webclaw-mcp` caches the Firefox FetchClient lazily.** Tool calls that repeatedly request the Firefox profile without cookies used to build a fresh reqwest pool + TLS stack per call; a single `OnceLock` keeps the client alive for the life of the server. Chrome (default) and Random (by design per-call) are unaffected.

---

## [0.3.16] — 2026-04-16

### Hardened
- **Response body caps across fetch + LLM providers (P2).** Every HTTP response buffered from the network is now rejected if it exceeds a hard size cap. `webclaw-fetch::Response::from_wreq` caps HTML/doc responses at 50 MB (before the allocation pays for anything and as a belt-and-braces check after `bytes().await`); `webclaw-llm` providers (anthropic / openai / ollama) cap JSON responses at 5 MB via a shared `response_json_capped` helper. Previously an adversarial or runaway upstream could push unbounded memory into the process. Closes the DoS-via-giant-body class of bugs noted in the audit.
- **Crawler frontier cap (P2).** After each depth level the frontier is truncated to `max(max_pages × 10, 100)` entries, keeping the most recently discovered links. Dense pages (tag clouds, search results) used to push the frontier into the tens of thousands even after `max_pages` halted new fetches, keeping string allocations alive long after the crawl was effectively done.
- **Glob pattern validation (P2).** User-supplied `include_patterns` / `exclude_patterns` passed to the crawler are now rejected if they contain more than 4 `**` wildcards or exceed 1024 chars. The backtracking matcher degrades exponentially on deeply-nested `**` against long paths; this keeps adversarial config files from weaponising it.

### Cleanup
- **Removed blanket `#![allow(dead_code)]` in `webclaw-cli/src/main.rs`.** No dead code surfaced; the suppression was obsolete.
- **`.gitignore`: replaced overbroad `*.json` with specific local-artifact patterns.** The previous rule would have swallowed `package.json` / `components.json` / `.smithery/*.json` if they were ever modified.

---

## [0.3.15] — 2026-04-16

### Fixed
- **Batch/crawl no longer panics on semaphore close (P1).** Three `permit.acquire().await.expect("semaphore closed")` call sites in `webclaw-fetch` (`client::fetch_batch`, `client::fetch_and_extract_batch_with_options`, `crawler` inner loop) now surface a typed `FetchError::Build("semaphore closed before acquire")` or a failed `PageResult` instead of panicking the spawned task. Under normal operation nothing changes; under shutdown-race or adversarial runtime state, the caller sees one failed entry in the batch instead of losing the task silently to the runtime's panic handler. Surfaced by the 2026-04-16 workspace audit.

---

## [0.3.14] — 2026-04-16

### Security
- **`--on-change` command injection closed (P0).** The `--on-change` flag on `webclaw watch` and its multi-URL variant used to pipe the whole user-supplied string through `sh -c`. Anyone (or any LLM driving the MCP surface, or any config file parsed on the user's behalf) that could influence the flag value could execute arbitrary shell. The command is now tokenized with `shlex` and executed directly via `Command::new(prog).args(args)`, so metacharacters like `;`, `&&`, `|`, `$()`, `<(...)`, and env expansion no longer fire. A `WEBCLAW_ALLOW_SHELL=1` escape hatch is available for users who genuinely need pipelines; it logs a warning on every invocation so it can't slip in silently. Surfaced by the 2026-04-16 workspace audit.

---

## [0.3.13] — 2026-04-10

### Fixed
- **Docker CMD replaced with ENTRYPOINT**: both `Dockerfile` and `Dockerfile.ci` now use `ENTRYPOINT ["webclaw"]` instead of `CMD ["webclaw"]`. CLI arguments (e.g. `docker run webclaw https://example.com`) now pass through correctly instead of being ignored.

---

## [0.3.12] — 2026-04-10

### Added
- **Crawl scope control**: new `allow_subdomains` and `allow_external_links` fields on `CrawlConfig`. By default crawls stay same-origin. Enable `allow_subdomains` to follow sibling/child subdomains (e.g. blog.example.com from example.com), or `allow_external_links` for full cross-origin crawling. Root domain extraction uses a heuristic that handles two-part TLDs (co.uk, com.au).

---

## [0.3.11] — 2026-04-10

### Added
- **Sitemap fallback paths**: discovery now tries `/sitemap_index.xml`, `/wp-sitemap.xml`, and `/sitemap/sitemap-index.xml` in addition to the standard `/sitemap.xml`. Sites using WordPress or non-standard sitemap locations are now discovered without needing external search.

---

## [0.3.10] — 2026-04-10

### Changed
- **Fetch timeout reduced from 30s to 12s**: prevents cascading slowdowns when proxies are unresponsive. Worst-case per-URL drops from ~94s to ~25s.
- **Retry attempts reduced from 3 to 2**: combined with shorter timeout, total worst-case is 12s + 1s delay + 12s = 25s instead of 30s + 1s + 30s + 3s + 30s = 94s.

---

## [0.3.9] — 2026-04-04

### Fixed
- **Layout tables rendered as sections**: tables used for page layout (containing block elements like `<p>`, `<div>`, `<hr>`) are now rendered as standalone sections instead of pipe-delimited markdown tables. Fixes Drudge Report and similar sites where all content was flattened into a single unreadable line. (by [@devnen](https://github.com/devnen) in #14)
- **Stack overflow on deeply nested HTML**: pages with 200+ DOM nesting levels (e.g., Express.co.uk live blogs) no longer overflow the stack. Two-layer fix: depth guard in markdown.rs falls back to iterator-based text collection at depth 200, and `extract_with_options()` spawns an 8 MB worker thread for safety on Windows. (by [@devnen](https://github.com/devnen) in #14)
- **Noise filter swallowing content in malformed HTML**: `<form>` tags no longer unconditionally treated as noise — ASP.NET page-wrapping forms (>500 chars) are preserved. Safety valve prevents unclosed noise containers (header/footer with >5000 chars) from absorbing entire page content. (by [@devnen](https://github.com/devnen) in #14)

### Changed
- **Bold/italic block passthrough**: `<b>`/`<strong>`/`<em>`/`<i>` tags containing block-level children (e.g., Drudge wrapping columns in `<b>`) now act as transparent containers instead of collapsing everything into inline bold/italic. (by [@devnen](https://github.com/devnen) in #14)

---

## [0.3.8] — 2026-04-03

### Fixed
- **MCP research token overflow**: research results are now saved to `~/.webclaw/research/` and the MCP tool returns file paths + findings instead of the full report. Prevents "exceeds maximum allowed tokens" errors in Claude/Cursor.
- **Research caching**: same query returns cached result instantly without spending credits.
- **Anthropic rate limit throttling**: 60s delay between LLM calls in research to stay under Tier 1 limits (50K input tokens/min).

### Added
- **`dirs` dependency** for `~/.webclaw/research/` path resolution.

---
## [0.3.7] — 2026-04-03

### Added
- **`--research` CLI flag**: run deep research via the cloud API. Prints report to stdout and saves full result (report + sources + findings) to a JSON file. Supports `--deep` for longer reports.
- **MCP extract/summarize cloud fallback**: when no local LLM is available, these tools now fall back to the cloud API instead of erroring. Set `WEBCLAW_API_KEY` for automatic fallback.
- **MCP research structured output**: the research tool now returns structured JSON (report + sources + findings + metadata) instead of raw text, so agents can reference individual findings and source URLs.

---

## [0.3.6] — 2026-04-02

### Added
- **Structured data in markdown/LLM output**: `__NEXT_DATA__`, SvelteKit, and JSON-LD data now appears as a `## Structured Data` section with a JSON code block at the end of `-f markdown` and `-f llm` output. Works with `--only-main-content` and all other flags.

### Fixed
- **Homebrew CI**: formula now updates all 4 platform checksums after Docker build completes, preventing SHA mismatch on Linux installs (#12).

---

## [0.3.5] — 2026-04-02

### Added
- **`__NEXT_DATA__` extraction**: Next.js pages now have their `pageProps` JSON extracted into `structured_data`. Contains prices, product info, page state, and other data that isn't in the visible HTML. Tested on 45 sites — 13 now return rich structured data (BBC, Forbes, Nike, Stripe, TripAdvisor, Glassdoor, NASA, etc.).

---

## [0.3.4] — 2026-04-01

### Added
- **SvelteKit data island extraction**: extracts structured JSON from `kit.start()` data arrays. Handles unquoted JS object keys by converting to valid JSON before parsing. Data appears in the `structured_data` field.

### Changed
- **License changed from MIT to AGPL-3.0**.

---

## [0.3.3] — 2026-04-01

### Changed
- **Replaced custom TLS stack with wreq**: migrated from webclaw-tls (patched rustls/h2/hyper/reqwest) to [wreq](https://github.com/0x676e67/wreq) by [@0x676e67](https://github.com/0x676e67). wreq uses BoringSSL for TLS and the [http2](https://github.com/0x676e67/http2) crate for HTTP/2 fingerprinting — both battle-tested with 60+ browser profiles.
- **Removed all `[patch.crates-io]` entries**: consumers no longer need to patch rustls, h2, hyper, hyper-util, or reqwest. Just depend on webclaw normally.
- **Browser profiles rebuilt on wreq's Emulation API**: Chrome 145, Firefox 135, Safari 18, Edge 145 with correct TLS options (cipher suites, curves, GREASE, ECH, PSK session resumption), HTTP/2 SETTINGS ordering, pseudo-header order, and header wire order.
- **Better TLS compatibility**: BoringSSL handles more server configurations than patched rustls (e.g. servers that previously returned IllegalParameter alerts).

### Removed
- webclaw-tls dependency and all 5 forked crates (webclaw-rustls, webclaw-h2, webclaw-hyper, webclaw-hyper-util, webclaw-reqwest).

### Acknowledgments
- TLS and HTTP/2 fingerprinting powered by [wreq](https://github.com/0x676e67/wreq) and [http2](https://github.com/0x676e67/http2) by [@0x676e67](https://github.com/0x676e67), who pioneered browser-grade HTTP/2 fingerprinting in Rust.

---

## [0.3.2] — 2026-03-31

### Added
- **`--cookie-file` flag**: load cookies from JSON files exported by browser extensions (EditThisCookie, Cookie-Editor). Format: `[{name, value, domain, ...}]`.
- **MCP `cookies` parameter**: the `scrape` tool now accepts a `cookies` array for authenticated scraping.
- **Combined cookies**: `--cookie` and `--cookie-file` can be used together and merge automatically.

---

## [0.3.1] — 2026-03-30

### Added
- **Cookie warmup fallback**: when a fetch returns an Akamai challenge page, automatically visits the homepage first to collect `_abck`/`bm_sz` cookies, then retries the original URL. Enables extraction of Akamai-protected subpages (e.g. fansale ticket pages) without JS rendering.

### Changed
- Fixed HTTP header wire order (accept/user-agent were in wrong positions) and added H2 PRIORITY flag in HEADERS frames.
- `FetchResult.headers` now uses `http::HeaderMap` instead of `HashMap<String, String>` — avoids per-response allocation, preserves multi-value headers.

## [0.3.0] — 2026-03-29

### Changed
- **Replaced primp with webclaw-tls**: switched to custom TLS fingerprinting stack.
- **Browser profiles**: Chrome 146 (Win/Mac), Firefox 135+, Safari 18, Edge 146 — captured from real browsers.
- **HTTP/2 fingerprinting**: SETTINGS frame ordering and pseudo-header ordering based on concepts pioneered by [@0x676e67](https://github.com/0x676e67).

### Fixed
- **HTTPS completely broken (#5)**: primp's forked rustls rejected valid certificates (UnknownIssuer on cross-signed chains like example.com). Fixed by using native OS root CAs alongside Mozilla bundle.
- **Unknown certificate extensions**: servers returning SCT in certificate entries no longer cause TLS errors.

### Added
- **Native root CA support**: uses OS trust store (macOS Keychain, Windows cert store) in addition to webpki-roots.
- **HTTP/2 fingerprinting**: SETTINGS frame ordering and pseudo-header ordering match real browsers.
- **Per-browser header ordering**: HTTP headers sent in browser-specific wire order.
- **Bandwidth tracking**: atomic byte counters shared across cloned clients.

---

## [0.2.2] — 2026-03-27

### Fixed
- **`cargo install` broken with primp 1.2.0**: added missing `reqwest` patch to `[patch.crates-io]`. primp moved to reqwest 0.13 which requires a patched fork.
- **Weekly dependency check**: CI now runs every Monday to catch primp patch drift before users hit it.

---

## [0.2.1] — 2026-03-27

### Added
- **Docker image on GHCR**: `docker run ghcr.io/0xmassi/webclaw` — auto-built on every release
- **QuickJS data island extraction**: inline `<script>` execution catches `window.__PRELOADED_STATE__`, Next.js hydration data, and other JS-embedded content

### Fixed
- Docker CI now runs as part of the release workflow (was missing, image was never published)

---

## [0.2.0] — 2026-03-26

### Added
- **DOCX extraction**: auto-detected by Content-Type or URL extension, outputs markdown with headings
- **XLSX/XLS extraction**: spreadsheets converted to markdown tables, multi-sheet support via calamine
- **CSV extraction**: parsed with quoted field handling, output as markdown table
- **HTML output format**: `-f html` returns sanitized HTML from the extracted content
- **Multi-URL watch**: `--watch` now works with `--urls-file` to monitor multiple URLs in parallel
- **Batch + LLM extraction**: `--extract-prompt` and `--extract-json` now work with multiple URLs
- **Scheduled batch watch**: watch multiple URLs with aggregate change reports and per-URL diffs

---

## [0.1.7] — 2026-03-26

### Fixed
- `--only-main-content`, `--include`, and `--exclude` now work in batch mode (#3)

---

## [0.1.6] — 2026-03-26

### Added
- `--watch`: monitor a URL for changes at a configurable interval with diff output
- `--watch-interval`: seconds between checks (default: 300)
- `--on-change`: run a command when changes are detected (diff JSON piped to stdin)
- `--webhook`: POST JSON notifications on crawl/batch complete and watch changes. Auto-formats for Discord and Slack webhooks

---

## [0.1.5] — 2026-03-26

### Added
- `--output-dir`: save each page to a separate file instead of stdout. Works with single URL, crawl, and batch modes
- CSV input with custom filenames: `url,filename` format in `--urls-file`
- Root URLs use `hostname/index.ext` to avoid collisions in batch mode
- Subdirectories created automatically from URL path structure

---

## [0.1.4] — 2026-03-26

### Added
- QuickJS integration for extracting data from inline JavaScript (NYTimes +168%, Wired +580% more content)
- Executes inline `<script>` tags in a sandboxed runtime to capture `window.__*` data blobs
- Parses Next.js RSC flight data (`self.__next_f`) for App Router sites
- Smart text filtering rejects CSS, base64, file paths, and code — only keeps readable prose
- Feature-gated with `quickjs` feature flag (enabled by default, disable for WASM builds)

---

## [0.1.3] — 2026-03-25

### Added
- Crawl streaming: real-time progress on stderr as pages complete (`[2/50] OK https://... (234ms, 1523 words)`)
- Crawl resume/cancel: `--crawl-state <path>` saves progress on Ctrl+C and resumes from where it left off
- MCP server proxy support via `WEBCLAW_PROXY` and `WEBCLAW_PROXY_FILE` env vars

### Changed
- Crawl results now expose visited set and remaining frontier for accurate state persistence

---

## [0.1.2] — 2026-03-25

### Changed
- Default TLS profile switched from Chrome145/Win to Safari26/Mac (highest pass rate across CF-protected sites)
- Plain client fallback: when impersonated TLS gets connection error or 403, automatically retries without impersonation (fixes ycombinator.com, producthunt.com, and similar sites)

### Fixed
- Reddit scraping: use plain HTTP client for `.json` endpoint (TLS fingerprinting was getting blocked)

### Added
- YouTube transcript extraction infrastructure in webclaw-core (caption track parsing, timed text XML parser) — wired up when cloud API launches

---

## [0.1.1] — 2026-03-24

### Fixed
- MCP server now identifies as `webclaw-mcp` instead of `rmcp` in the MCP handshake
- Research tool polling caps at 200 iterations (~10 min) instead of looping forever
- CLI returns non-zero exit codes on errors (invalid format, fetch failures, missing LLM)
- Text format output strips markdown table syntax (`| --- |` pipes)
- All MCP tools validate URLs before network calls with clear error messages
- Cloud API HTTP client has 60s timeout instead of no timeout
- Local fetch calls timeout after 30s to prevent hanging on slow servers
- Diff cloud fallback computes actual diff instead of returning raw scrape JSON
- FetchClient startup failure logs and exits gracefully instead of panicking

### Added
- Upper bounds: batch capped at 100 URLs, crawl capped at 500 pages

---

## [0.1.0] — 2026-03-18

First public release. Full-featured web content extraction toolkit for LLMs.

### Core Extraction
- Readability-style content scoring with text density, semantic tags, and link density penalties
- Exact CSS class token noise filtering with body-force fallback for SPAs
- HTML → markdown conversion with URL resolution, image alt text, srcset optimization
- 9-step LLM text optimization pipeline (67% token reduction vs raw HTML)
- JSON data island extraction (React, Next.js, Contentful CMS)
- YouTube transcript extraction (title, channel, views, duration, description)
- Lazy-loaded image detection (data-src, data-lazy-src, data-original)
- Brand identity extraction (name, colors, fonts, logos, OG image)
- Content change tracking / diff engine
- CSS selector filtering (include/exclude)

### Fetching & Crawling
- TLS fingerprint impersonation via Impit (Chrome 142, Firefox 144, random mode)
- BFS same-origin crawler with configurable depth, concurrency, and delay
- Sitemap.xml and robots.txt discovery
- Batch multi-URL concurrent extraction
- Per-request proxy rotation from pool file
- Reddit JSON API and LinkedIn post extractors

### LLM Integration
- Provider chain: Ollama (local-first) → OpenAI → Anthropic
- JSON schema extraction (structured data from pages)
- Natural language prompt extraction
- Page summarization with configurable sentence count

### PDF
- PDF text extraction via pdf-extract
- Auto-detection by Content-Type header

### MCP Server
- 8 tools: scrape, crawl, map, batch, extract, summarize, diff, brand
- stdio transport for Claude Desktop, Claude Code, and any MCP client
- Smart Fetch: local extraction first, cloud API fallback

### CLI
- 4 output formats: markdown, JSON, plain text, LLM-optimized
- CSS selector filtering, crawling, sitemap discovery
- Brand extraction, content diffing, LLM features
- Browser profile selection, proxy support, stdin/file input

### Infrastructure
- Docker multi-stage build with Ollama sidecar
- Deploy script for Hetzner VPS
