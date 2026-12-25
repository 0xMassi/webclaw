/// Sitemap parsing and URL discovery.
///
/// Discovers URLs from a site's sitemaps using a 3-step process:
/// 1. Parse robots.txt for `Sitemap:` directives
/// 2. Try common sitemap paths as fallback
/// 3. Recursively resolve sitemap index files
///
/// All HTTP requests go through FetchClient to inherit TLS fingerprinting.
use std::collections::{HashMap, HashSet, VecDeque};

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;

use quick_xml::Reader;
use quick_xml::events::Event;
use serde::Serialize;
use tracing::{debug, warn};

use crate::client::FetchClient;
use crate::crawler::without_fragment;
use crate::error::FetchError;
use crate::url_security::validate_http_url;

/// Maximum depth when recursively fetching sitemap index files.
/// Prevents infinite loops from circular sitemap references.
///
/// Raised 3→5: large sites (gov.uk, news publishers) nest sitemap indexes
/// more than three levels deep — a top index → per-section index →
/// per-month index → urlset is already four hops. Three cut those off.
const MAX_RECURSION_DEPTH: usize = 5;
const MAX_SITEMAP_INFLATED_BYTES: u64 = 50 * 1024 * 1024;
const SITEMAP_CONCURRENCY: usize = 8;

/// Common sitemap paths to try when robots.txt doesn't list any.
const FALLBACK_SITEMAP_PATHS: &[&str] = &[
    "/sitemap.xml",
    "/sitemap_index.xml",
    "/sitemap-index.xml",
    "/sitemap1.xml",
    "/sitemaps.xml",
    "/sitemap/index.xml",
    "/wp-sitemap.xml",
    "/sitemap/sitemap-index.xml",
];

/// A single URL discovered from a sitemap.
#[derive(Debug, Clone, Serialize)]
pub struct SitemapEntry {
    pub url: String,
    pub last_modified: Option<String>,
    pub priority: Option<f64>,
    pub change_freq: Option<String>,
}

/// Discover all URLs from a site's sitemaps.
///
/// Discovery order:
/// 1. Fetch /robots.txt, parse `Sitemap:` directives
/// 2. Try common sitemap paths as fallback (skipping any already found)
/// 3. If sitemap index, recursively fetch child sitemaps, each URL once
/// 4. Deduplicate by URL
///
/// Returns an empty vec (not an error) if no sitemaps are found.
pub async fn discover(
    client: &FetchClient,
    base_url: &str,
) -> Result<Vec<SitemapEntry>, FetchError> {
    discover_within(client, base_url, None).await
}

/// Like [`discover`], but stops walking once `budget` has elapsed and returns
/// whatever was parsed so far.
///
/// Callers used to wrap `discover` in `tokio::time::timeout`. That cancels the
/// future mid-walk and drops its local `entries` vec, so a site whose sitemaps
/// were 90% parsed returned ZERO urls -- contiki.com discarded ~5,400 already-
/// parsed entries this way on every call, which is also why its `url_index`
/// row count sat at 14 instead of thousands. Checking the clock between fetches
/// keeps the work.
pub async fn discover_within(
    client: &FetchClient,
    base_url: &str,
    budget: Option<std::time::Duration>,
) -> Result<Vec<SitemapEntry>, FetchError> {
    let deadline = budget.map(|b| std::time::Instant::now() + b);
    let base = base_url.trim_end_matches('/');
    let mut sitemap_urls: Vec<String> = Vec::new();

    // Step 1: Try robots.txt
    let robots_url = format!("{base}/robots.txt");
    debug!(url = %robots_url, "fetching robots.txt");

    match client.fetch(&robots_url).await {
        Ok(result) if result.status == 200 => {
            let found = parse_robots_txt(&result.html);
            debug!(count = found.len(), "sitemap URLs from robots.txt");
            sitemap_urls.extend(found);
        }
        Ok(result) => {
            debug!(status = result.status, "robots.txt not found");
        }
        Err(e) => {
            debug!(error = %e, "failed to fetch robots.txt");
        }
    }

    // Step 2: Guess common sitemap paths -- but only when robots.txt gave us
    // nothing. The guesses are a fallback for sites that do not declare their
    // sitemaps, and running them anyway costs real budget for no gain: on
    // contiki.com, which declares 11 sitemaps in robots.txt, the 8 probes took
    // 3 of the caller's 15 seconds and 5 of them 404'd or redirected. That is
    // 20% of the budget spent re-discovering what robots.txt already said.
    if sitemap_urls.is_empty() {
        for path in FALLBACK_SITEMAP_PATHS {
            sitemap_urls.push(format!("{base}{path}"));
        }
    } else {
        debug!(
            count = sitemap_urls.len(),
            "robots.txt declared sitemaps, skipping fallback path probes"
        );
    }

    // Step 3: Fetch and parse each sitemap, handling indexes recursively
    let entries = fetch_sitemaps(client, &sitemap_urls, deadline).await;

    debug!(total = entries.len(), "sitemap discovery complete");
    Ok(entries)
}

async fn fetch_sitemaps(
    client: &FetchClient,
    roots: &[String],
    deadline: Option<std::time::Instant>,
) -> Vec<SitemapEntry> {
    let roots: Vec<String> = roots.iter().map(|url| request_url(url)).collect();
    let mut pending: VecDeque<(String, usize)> = roots.iter().map(|url| (url.clone(), 0)).collect();
    let mut in_flight = FuturesUnordered::new();
    let mut depths: HashMap<String, usize> = HashMap::new();
    let mut indexes: HashMap<String, Vec<String>> = HashMap::new();
    let mut urlsets: HashMap<String, Vec<SitemapEntry>> = HashMap::new();

    loop {
        while in_flight.len() < SITEMAP_CONCURRENCY
            && let Some((url, depth)) = pending.pop_front()
        {
            if depth > MAX_RECURSION_DEPTH {
                warn!(depth, "sitemap recursion limit reached, stopping");
                continue;
            }
            if let Some(known) = depths.get_mut(&url) {
                if depth < *known {
                    *known = depth;
                    let children = indexes.get(&url).into_iter().flatten();
                    pending.extend(children.map(|child| (child.clone(), depth + 1)));
                }
                continue;
            }
            depths.insert(url.clone(), depth);
            in_flight.push(async move {
                let xml = fetch_sitemap_xml(client, &url, deadline).await;
                (url, xml)
            });
        }
        let Some((url, xml)) = in_flight.next().await else {
            break;
        };
        let Some(xml) = xml else {
            continue;
        };
        match detect_sitemap_type(&xml) {
            SitemapType::UrlSet => {
                urlsets.insert(url, parse_urlset(&xml));
            }
            SitemapType::Index => {
                let depth = depths[&url];
                let children: Vec<String> = parse_sitemap_index(&xml)
                    .iter()
                    .map(|child| request_url(child))
                    .collect();
                debug!(
                    count = children.len(),
                    depth, "found child sitemaps in index"
                );
                pending.extend(children.iter().map(|child| (child.clone(), depth + 1)));
                indexes.insert(url, children);
            }
            SitemapType::Unknown => debug!("unrecognized sitemap format, skipping"),
        }
    }

    in_listed_order(&roots, &indexes, urlsets)
}

fn in_listed_order(
    roots: &[String],
    indexes: &HashMap<String, Vec<String>>,
    mut urlsets: HashMap<String, Vec<SitemapEntry>>,
) -> Vec<SitemapEntry> {
    let mut entries = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    let mut walked: HashSet<(&String, usize)> = HashSet::new();
    let mut stack: Vec<(&String, usize)> = roots.iter().rev().map(|url| (url, 0)).collect();
    while let Some((url, depth)) = stack.pop() {
        if depth > MAX_RECURSION_DEPTH || !walked.insert((url, depth)) {
            continue;
        }
        let found = urlsets.remove(url).unwrap_or_default();
        entries.extend(
            found
                .into_iter()
                .filter(|entry| seen_urls.insert(entry.url.clone())),
        );
        let children = indexes.get(url).into_iter().flatten().rev();
        stack.extend(children.map(|child| (child, depth + 1)));
    }
    entries
}

fn request_url(url: &str) -> String {
    validate_http_url(url).map_or_else(|_| url.to_string(), |parsed| without_fragment(&parsed))
}

async fn fetch_sitemap_xml(
    client: &FetchClient,
    url: &str,
    deadline: Option<std::time::Instant>,
) -> Option<String> {
    if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
        debug!(url, "sitemap budget spent, skipping");
        return None;
    }
    let body = match client.fetch_raw_with_retries(url).await {
        Ok((200, body)) => body,
        Ok((status, _)) => {
            debug!(url, status, "sitemap not found");
            return None;
        }
        Err(e) => {
            debug!(url, error = %e, "failed to fetch sitemap");
            return None;
        }
    };
    let xml = decode_sitemap_body(&body);
    if xml.is_none() {
        debug!(url, "failed to decode sitemap body, skipping");
    }
    xml
}

/// Decode a raw sitemap body into a UTF-8 XML string.
///
/// Sitemaps are commonly served gzipped (`.xml.gz`) with
/// `Content-Type: application/gzip` and *no* `Content-Encoding`, so the HTTP
/// layer never inflates them. We detect the gzip magic bytes (`0x1f 0x8b`)
/// and gunzip in-process; otherwise the body is treated as plain XML.
///
/// Returns `None` if a gzip stream fails to inflate. Plain (non-gzip) bodies
/// always succeed via lossy UTF-8 decode, mirroring the previous behaviour.
pub(crate) fn decode_sitemap_body(body: &[u8]) -> Option<String> {
    if body.starts_with(&[0x1f, 0x8b]) {
        use std::io::Read;

        let mut buf = Vec::new();
        match flate2::read::GzDecoder::new(body)
            .take(MAX_SITEMAP_INFLATED_BYTES + 1)
            .read_to_end(&mut buf)
        {
            Ok(_) if buf.len() as u64 > MAX_SITEMAP_INFLATED_BYTES => {
                warn!("gzipped sitemap inflates past {MAX_SITEMAP_INFLATED_BYTES} bytes");
                None
            }
            Ok(_) => Some(match String::from_utf8(buf) {
                Ok(s) => s,
                Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
            }),
            Err(e) => {
                warn!(error = %e, "failed to gunzip sitemap body");
                None
            }
        }
    } else {
        Some(String::from_utf8_lossy(body).into_owned())
    }
}

// ---------------------------------------------------------------------------
// Pure parsing functions (no I/O, fully testable)
// ---------------------------------------------------------------------------

/// Extract `Sitemap:` directive URLs from robots.txt content.
///
/// Handles case-insensitive directive names, optional whitespace before
/// the colon, and strips inline `# ...` comments. Rejects values without
/// a URL scheme (`://`) so a malformed directive doesn't turn an empty
/// or garbage string into a "sitemap URL".
pub fn parse_robots_txt(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            // Strip inline `#...` comments (robots.txt convention).
            let line = match line.split_once('#') {
                Some((before, _)) => before,
                None => line,
            };
            let trimmed = line.trim();
            // Find the colon that terminates the directive name; reject
            // lines that don't have one. Anything between the start and
            // the colon that matches "sitemap" case-insensitively is a hit.
            let colon = trimmed.find(':')?;
            let (name, rest) = trimmed.split_at(colon);
            if !name.trim().eq_ignore_ascii_case("sitemap") {
                return None;
            }
            // Skip the colon itself, then trim.
            let url = rest[1..].trim();
            if url.is_empty() || !url.contains("://") {
                return None;
            }
            Some(url.to_string())
        })
        .collect()
}

/// Parse a sitemap XML string. Handles both `<urlset>` and `<sitemapindex>`.
/// Returns entries from urlsets and recursion targets from indexes.
pub fn parse_sitemap_xml(xml: &str) -> Vec<SitemapEntry> {
    match detect_sitemap_type(xml) {
        SitemapType::UrlSet => parse_urlset(xml),
        SitemapType::Index => {
            // For the public parsing API, convert index <loc> entries into
            // SitemapEntry with just the URL. The async `discover` function
            // handles actual recursive fetching.
            parse_sitemap_index(xml)
                .into_iter()
                .map(|url| SitemapEntry {
                    url,
                    last_modified: None,
                    priority: None,
                    change_freq: None,
                })
                .collect()
        }
        SitemapType::Unknown => Vec::new(),
    }
}

#[derive(Debug, PartialEq)]
enum SitemapType {
    UrlSet,
    Index,
    Unknown,
}

/// Peek at the first element to determine if this is a urlset or sitemapindex.
fn detect_sitemap_type(xml: &str) -> SitemapType {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                let name = e.local_name();
                return match name.as_ref() {
                    b"urlset" => SitemapType::UrlSet,
                    b"sitemapindex" => SitemapType::Index,
                    _ => continue, // skip processing instructions, comments
                };
            }
            Ok(Event::Eof) => return SitemapType::Unknown,
            Err(_) => return SitemapType::Unknown,
            _ => continue,
        }
    }
}

/// Parse `<url>` entries from a `<urlset>` sitemap.
fn parse_urlset(xml: &str) -> Vec<SitemapEntry> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut entries = Vec::new();

    // State for current <url> element being parsed
    let mut depth: usize = 0;
    let mut url_depth = None;
    let mut current_tag: Option<UrlTag> = None;
    let mut loc: Option<String> = None;
    let mut lastmod: Option<String> = None;
    let mut priority: Option<String> = None;
    let mut changefreq: Option<String> = None;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                depth += 1;
                let is_url_child = url_depth == Some(depth - 1);
                let name = e.local_name();
                match name.as_ref() {
                    b"url" if url_depth.is_none() => {
                        url_depth = Some(depth);
                        current_tag = None;
                        loc = None;
                        lastmod = None;
                        priority = None;
                        changefreq = None;
                    }
                    b"loc" if is_url_child => current_tag = Some(UrlTag::Loc),
                    b"lastmod" if is_url_child => current_tag = Some(UrlTag::LastMod),
                    b"priority" if is_url_child => current_tag = Some(UrlTag::Priority),
                    b"changefreq" if is_url_child => current_tag = Some(UrlTag::ChangeFreq),
                    _ => current_tag = None,
                }
            }
            Ok(Event::Text(ref e)) => {
                if let Some(ref tag) = current_tag
                    && let Some(text) = crate::xml::decode_text(e)
                {
                    append_url_text(
                        tag,
                        &text,
                        &mut loc,
                        &mut lastmod,
                        &mut priority,
                        &mut changefreq,
                    );
                }
            }
            Ok(Event::CData(ref e)) => {
                if let Some(ref tag) = current_tag
                    && let Ok(text) = e.xml10_content()
                {
                    append_url_text(
                        tag,
                        &text,
                        &mut loc,
                        &mut lastmod,
                        &mut priority,
                        &mut changefreq,
                    );
                }
            }
            Ok(Event::GeneralRef(ref e)) => {
                if let Some(ref tag) = current_tag
                    && let Some(text) = crate::xml::decode_reference(e)
                {
                    append_url_text(
                        tag,
                        &text,
                        &mut loc,
                        &mut lastmod,
                        &mut priority,
                        &mut changefreq,
                    );
                }
            }
            Ok(Event::End(ref e)) => {
                let name = e.local_name();
                if name.as_ref() == b"url" && url_depth == Some(depth) {
                    if let Some(url) = loc.take().map(|value| value.trim().to_string())
                        && !url.is_empty()
                    {
                        entries.push(SitemapEntry {
                            url,
                            last_modified: lastmod.take().map(|value| value.trim().to_string()),
                            priority: priority.take().and_then(|value| value.trim().parse().ok()),
                            change_freq: changefreq.take().map(|value| value.trim().to_string()),
                        });
                    }
                    url_depth = None;
                }
                current_tag = None;
                depth = depth.saturating_sub(1);
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                warn!(error = %e, "XML parse error in sitemap, returning partial results");
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    entries
}

#[derive(Debug)]
enum UrlTag {
    Loc,
    LastMod,
    Priority,
    ChangeFreq,
}

fn append_url_text(
    tag: &UrlTag,
    text: &str,
    loc: &mut Option<String>,
    lastmod: &mut Option<String>,
    priority: &mut Option<String>,
    changefreq: &mut Option<String>,
) {
    let field = match tag {
        UrlTag::Loc => loc,
        UrlTag::LastMod => lastmod,
        UrlTag::Priority => priority,
        UrlTag::ChangeFreq => changefreq,
    };
    field.get_or_insert_with(String::new).push_str(text);
}

/// Parse `<sitemap>` entries from a `<sitemapindex>`, returning child sitemap URLs.
fn parse_sitemap_index(xml: &str) -> Vec<String> {
    let mut reader = Reader::from_str(xml);
    let mut buf = Vec::new();
    let mut urls = Vec::new();

    let mut in_sitemap = false;
    let mut in_loc = false;
    let mut current_loc = String::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"sitemap" => in_sitemap = true,
                    b"loc" if in_sitemap => {
                        in_loc = true;
                        current_loc.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(ref e)) => {
                if in_loc && let Some(text) = crate::xml::decode_text(e) {
                    current_loc.push_str(&text);
                }
            }
            Ok(Event::CData(ref e)) => {
                if in_loc && let Ok(text) = e.xml10_content() {
                    current_loc.push_str(&text);
                }
            }
            Ok(Event::GeneralRef(ref e)) => {
                if in_loc && let Some(text) = crate::xml::decode_reference(e) {
                    current_loc.push_str(&text);
                }
            }
            Ok(Event::End(ref e)) => {
                let name = e.local_name();
                match name.as_ref() {
                    b"sitemap" => {
                        in_sitemap = false;
                        in_loc = false;
                    }
                    b"loc" => {
                        let url = current_loc.trim();
                        if in_loc && !url.is_empty() {
                            urls.push(url.to_string());
                        }
                        in_loc = false;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                warn!(error = %e, "XML parse error in sitemap index, returning partial results");
                break;
            }
            _ => {}
        }
        buf.clear();
    }

    urls
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robots_txt_basic() {
        let t = "User-agent: *\nSitemap: https://example.com/sitemap.xml\n";
        assert_eq!(
            parse_robots_txt(t),
            vec!["https://example.com/sitemap.xml".to_string()]
        );
    }

    #[test]
    fn robots_txt_case_insensitive() {
        let t = "SITEMAP: https://a.example.com/s.xml\nsitemap: https://b.example.com/s.xml\n";
        let got = parse_robots_txt(t);
        assert_eq!(got.len(), 2);
        assert!(got.contains(&"https://a.example.com/s.xml".to_string()));
        assert!(got.contains(&"https://b.example.com/s.xml".to_string()));
    }

    #[test]
    fn robots_txt_tolerates_space_before_colon() {
        // Some malformed generators emit `Sitemap :` with a space.
        let t = "Sitemap : https://example.com/sitemap.xml\n";
        assert_eq!(
            parse_robots_txt(t),
            vec!["https://example.com/sitemap.xml".to_string()]
        );
    }

    #[test]
    fn robots_txt_strips_inline_comments() {
        let t = "Sitemap: https://example.com/s.xml # main sitemap\n";
        assert_eq!(
            parse_robots_txt(t),
            vec!["https://example.com/s.xml".to_string()]
        );
    }

    #[test]
    fn robots_txt_rejects_empty_value() {
        let t = "Sitemap:\nSitemap:   \n";
        assert!(parse_robots_txt(t).is_empty());
    }

    #[test]
    fn robots_txt_rejects_non_url_value() {
        // "Sitemap: /relative/path" has no scheme; don't blindly accept.
        let t = "Sitemap: /sitemap.xml\nSitemap: junk text\n";
        assert!(parse_robots_txt(t).is_empty());
    }

    #[test]
    fn robots_txt_ignores_non_sitemap_directives() {
        let t = "User-agent: *\nDisallow: /admin\nAllow: /\n";
        assert!(parse_robots_txt(t).is_empty());
    }

    #[test]
    fn test_parse_urlset() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/</loc>
    <lastmod>2026-01-15</lastmod>
    <changefreq>daily</changefreq>
    <priority>1.0</priority>
  </url>
  <url>
    <loc>https://example.com/about</loc>
    <lastmod>2026-01-10</lastmod>
    <changefreq>monthly</changefreq>
    <priority>0.8</priority>
  </url>
  <url>
    <loc>https://example.com/blog/post-1</loc>
  </url>
</urlset>"#;

        let entries = parse_urlset(xml);
        assert_eq!(entries.len(), 3);

        assert_eq!(entries[0].url, "https://example.com/");
        assert_eq!(entries[0].last_modified.as_deref(), Some("2026-01-15"));
        assert_eq!(entries[0].change_freq.as_deref(), Some("daily"));
        assert_eq!(entries[0].priority, Some(1.0));

        assert_eq!(entries[1].url, "https://example.com/about");
        assert_eq!(entries[1].priority, Some(0.8));

        assert_eq!(entries[2].url, "https://example.com/blog/post-1");
        assert_eq!(entries[2].last_modified, None);
        assert_eq!(entries[2].priority, None);
        assert_eq!(entries[2].change_freq, None);
    }

    #[test]
    fn test_parse_sitemap_index() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap>
    <loc>https://example.com/sitemap-posts.xml</loc>
    <lastmod>2026-03-01</lastmod>
  </sitemap>
  <sitemap>
    <loc>https://example.com/sitemap-pages.xml</loc>
  </sitemap>
</sitemapindex>"#;

        let urls = parse_sitemap_index(xml);
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], "https://example.com/sitemap-posts.xml");
        assert_eq!(urls[1], "https://example.com/sitemap-pages.xml");
    }

    #[test]
    fn test_parsers_preserve_entities_across_xml_events() {
        let urlset = r#"<urlset><url><loc>https://example.com/?a=1&amp;b=2</loc></url></urlset>"#;
        assert_eq!(parse_urlset(urlset)[0].url, "https://example.com/?a=1&b=2");

        let index = r#"<sitemapindex><sitemap><loc>https://example.com/sitemap?a=1&amp;b=2</loc></sitemap></sitemapindex>"#;
        assert_eq!(
            parse_sitemap_index(index),
            ["https://example.com/sitemap?a=1&b=2"]
        );
    }

    #[test]
    fn urlset_preserves_cdata_and_adjacent_text() {
        let xml = r#"<urlset><url>
<loc>https://example.com/<![CDATA[search?a=1&b=2]]>&amp;c=3</loc>
<lastmod><![CDATA[2026-11-17]]></lastmod>
<priority><![CDATA[0.8]]></priority>
<changefreq><![CDATA[daily]]></changefreq>
</url></urlset>"#;
        let entries = parse_sitemap_xml(xml);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com/search?a=1&b=2&c=3");
        assert_eq!(entries[0].last_modified.as_deref(), Some("2026-11-17"));
        assert_eq!(entries[0].priority, Some(0.8));
        assert_eq!(entries[0].change_freq.as_deref(), Some("daily"));
    }

    #[test]
    fn urlset_ignores_nested_extension_fields() {
        for image_loc in [
            "https://example.com/image?a=1&amp;b=2",
            "<![CDATA[https://example.com/image?a=1&b=2]]>",
        ] {
            let xml = format!(
                r#"<urlset xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
<url>
<loc>https://example.com/page?a=1&amp;b=2</loc>
<lastmod>2026-11-17</lastmod>
<priority>0.8</priority>
<changefreq>daily</changefreq>
<image:image>
<image:loc>{image_loc}</image:loc>
<lastmod><![CDATA[2000-01-01]]></lastmod>
<priority>0.1</priority>
<changefreq>never</changefreq>
</image:image>
</url>
<url><loc><![CDATA[https://example.com/next]]></loc></url>
</urlset>"#
            );
            let entries = parse_sitemap_xml(&xml);
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].url, "https://example.com/page?a=1&b=2");
            assert_eq!(entries[0].last_modified.as_deref(), Some("2026-11-17"));
            assert_eq!(entries[0].priority, Some(0.8));
            assert_eq!(entries[0].change_freq.as_deref(), Some("daily"));
            assert_eq!(entries[1].url, "https://example.com/next");
            assert_eq!(entries[1].last_modified, None);
        }
    }

    #[test]
    fn sitemap_index_preserves_cdata_urls() {
        let xml = r#"<sitemapindex><sitemap>
<loc><![CDATA[https://example.com/sitemap?a=1&b=2&amp;c=3]]></loc>
</sitemap></sitemapindex>"#;
        let entries = parse_sitemap_xml(xml);
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].url,
            "https://example.com/sitemap?a=1&b=2&amp;c=3"
        );
    }

    #[test]
    fn test_parse_sitemap_xml_dispatches_urlset() {
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/page</loc></url>
</urlset>"#;

        let entries = parse_sitemap_xml(xml);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com/page");
    }

    #[test]
    fn test_parse_sitemap_xml_dispatches_index() {
        let xml = r#"<?xml version="1.0"?>
<sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <sitemap><loc>https://example.com/sitemap-1.xml</loc></sitemap>
</sitemapindex>"#;

        let entries = parse_sitemap_xml(xml);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com/sitemap-1.xml");
        // Index entries have no metadata when parsed through the public API
        assert_eq!(entries[0].priority, None);
    }

    #[test]
    fn test_parse_robots_txt() {
        let robots = "User-agent: *\n\
                       Disallow: /admin/\n\
                       \n\
                       Sitemap: https://example.com/sitemap.xml\n\
                       sitemap: https://example.com/sitemap-news.xml\n\
                       SITEMAP: https://example.com/sitemap-images.xml\n\
                       \n\
                       User-agent: Googlebot\n\
                       Allow: /\n";

        let urls = parse_robots_txt(robots);
        assert_eq!(urls.len(), 3);
        assert_eq!(urls[0], "https://example.com/sitemap.xml");
        assert_eq!(urls[1], "https://example.com/sitemap-news.xml");
        assert_eq!(urls[2], "https://example.com/sitemap-images.xml");
    }

    #[test]
    fn test_parse_robots_txt_empty_value() {
        // "Sitemap:" with no URL should be skipped
        let robots = "Sitemap:\nSitemap:   \nSitemap: https://example.com/s.xml\n";
        let urls = parse_robots_txt(robots);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://example.com/s.xml");
    }

    #[test]
    fn test_deduplicate() {
        // parse_sitemap_xml deduplicates via the discover() path, but
        // we can verify that parsing the same URL twice produces entries
        // that the HashSet in discover() would collapse.
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/page</loc></url>
  <url><loc>https://example.com/page</loc></url>
  <url><loc>https://example.com/other</loc></url>
</urlset>"#;

        let entries = parse_urlset(xml);
        assert_eq!(entries.len(), 3, "parser returns all entries");

        // Simulate the dedup that discover() does
        let mut seen = HashSet::new();
        let deduped: Vec<_> = entries
            .into_iter()
            .filter(|e| seen.insert(e.url.clone()))
            .collect();
        assert_eq!(deduped.len(), 2, "dedup collapses duplicates");
    }

    #[test]
    fn test_empty_sitemap() {
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
</urlset>"#;

        let entries = parse_urlset(xml);
        assert!(entries.is_empty());
    }

    #[test]
    fn test_malformed_xml() {
        let xml = "this is not xml at all <><><";
        let entries = parse_sitemap_xml(xml);
        assert!(entries.is_empty(), "malformed XML returns empty vec");
    }

    #[test]
    fn test_malformed_xml_partial() {
        // Partial XML that starts valid but breaks mid-stream
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/good</loc></url>
  <url><loc>broken
"#;
        let entries = parse_sitemap_xml(xml);
        // Should return at least the successfully parsed entry
        assert!(!entries.is_empty());
        assert_eq!(entries[0].url, "https://example.com/good");
    }

    #[test]
    fn test_missing_loc() {
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <lastmod>2026-01-01</lastmod>
    <priority>0.5</priority>
  </url>
  <url>
    <loc>https://example.com/valid</loc>
  </url>
</urlset>"#;

        let entries = parse_urlset(xml);
        assert_eq!(entries.len(), 1, "entry without <loc> is skipped");
        assert_eq!(entries[0].url, "https://example.com/valid");
    }

    #[test]
    fn test_priority_parsing() {
        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url>
    <loc>https://example.com/high</loc>
    <priority>1.0</priority>
  </url>
  <url>
    <loc>https://example.com/mid</loc>
    <priority>0.5</priority>
  </url>
  <url>
    <loc>https://example.com/low</loc>
    <priority>0.1</priority>
  </url>
  <url>
    <loc>https://example.com/invalid</loc>
    <priority>not-a-number</priority>
  </url>
</urlset>"#;

        let entries = parse_urlset(xml);
        assert_eq!(entries.len(), 4);

        assert_eq!(entries[0].priority, Some(1.0));
        assert_eq!(entries[1].priority, Some(0.5));
        assert_eq!(entries[2].priority, Some(0.1));
        assert_eq!(entries[3].priority, None, "invalid priority parses as None");
    }

    #[test]
    fn test_detect_sitemap_type() {
        let urlset = r#"<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"></urlset>"#;
        assert_eq!(detect_sitemap_type(urlset), SitemapType::UrlSet);

        let index = r#"<?xml version="1.0"?><sitemapindex xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"></sitemapindex>"#;
        assert_eq!(detect_sitemap_type(index), SitemapType::Index);

        assert_eq!(detect_sitemap_type("garbage"), SitemapType::Unknown);
        assert_eq!(detect_sitemap_type(""), SitemapType::Unknown);
    }

    #[test]
    fn test_fallback_paths_constant() {
        // Verify the constant has the expected paths
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap_index.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/wp-sitemap.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap/sitemap-index.xml"));
        // Paths added for robustness (item 3).
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap-index.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap1.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemaps.xml"));
        assert!(FALLBACK_SITEMAP_PATHS.contains(&"/sitemap/index.xml"));
    }

    #[test]
    fn decode_plain_xml_body() {
        let xml = r#"<?xml version="1.0"?><urlset></urlset>"#;
        let got = decode_sitemap_body(xml.as_bytes()).expect("plain body decodes");
        assert_eq!(got, xml);
    }

    #[test]
    fn decode_gzipped_body() {
        use std::io::Write;

        let xml = r#"<?xml version="1.0"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
  <url><loc>https://example.com/gz-page</loc></url>
</urlset>"#;

        // Gzip-compress the XML, then confirm decode_sitemap_body inflates it
        // and the parser finds the URL.
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(xml.as_bytes()).unwrap();
        let gz = encoder.finish().unwrap();

        assert_eq!(&gz[..2], &[0x1f, 0x8b], "gzip magic present");

        let decoded = decode_sitemap_body(&gz).expect("gzip body inflates");
        let entries = parse_urlset(&decoded);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].url, "https://example.com/gz-page");
    }

    #[test]
    fn gzip_bomb_is_refused_at_the_inflate_cap() {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder
            .write_all(&vec![b' '; MAX_SITEMAP_INFLATED_BYTES as usize + 1])
            .unwrap();
        let gz = encoder.finish().unwrap();
        assert!(gz.len() < 2 * 1024 * 1024);
        assert!(decode_sitemap_body(&gz).is_none());
    }

    #[test]
    fn decode_corrupt_gzip_returns_none() {
        // Starts with gzip magic but the rest is garbage -> inflate fails.
        let bad = [0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef];
        assert!(decode_sitemap_body(&bad).is_none());
    }

    async fn serve_sitemaps(robots: &'static str) -> FetchClient {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buffer = Vec::new();
                    while !buffer.ends_with(b"\r\n\r\n") {
                        let mut chunk = [0; 1024];
                        let n = socket.read(&mut chunk).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buffer.extend_from_slice(&chunk[..n]);
                    }
                    let request = String::from_utf8_lossy(&buffer).to_string();
                    let target = request.split_whitespace().nth(1).unwrap_or("/");
                    let path = target.strip_prefix("http://example.com").unwrap_or(target);
                    let body = match path {
                        "/robots.txt" => robots.to_string(),
                        "/index.xml" => format!(
                            "<sitemapindex><sitemap><loc>http://example.com/stall-child.xml</loc></sitemap>{}</sitemapindex>",
                            (0..12)
                                .map(|n| format!(
                                    "<sitemap><loc>http://example.com/child-{n}.xml</loc></sitemap>"
                                ))
                                .collect::<String>()
                        ),
                        stall if stall.starts_with("/stall") => {
                            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                            String::new()
                        }
                        child => {
                            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
                            let n = child.trim_start_matches("/child-").trim_end_matches(".xml");
                            format!(
                                "<urlset><url><loc>http://example.com/page-{n}</loc></url></urlset>"
                            )
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        FetchClient::new(crate::FetchConfig {
            proxy: Some(proxy),
            ..Default::default()
        })
        .unwrap()
    }

    fn pages(entries: &[SitemapEntry]) -> Vec<String> {
        entries.iter().map(|e| e.url.clone()).collect()
    }

    fn expected_pages() -> Vec<String> {
        (0..12)
            .map(|n| format!("http://example.com/page-{n}"))
            .collect()
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn child_sitemaps_load_in_parallel_past_a_stalled_sibling() {
        let client = serve_sitemaps("Sitemap: http://example.com/index.xml\n").await;
        let entries = discover_within(
            &client,
            "http://example.com",
            Some(std::time::Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert_eq!(pages(&entries), expected_pages());
    }

    #[tokio::test]
    #[ignore = "requires local TCP sockets and public DNS"]
    async fn a_stalled_root_sitemap_leaves_time_for_an_index_children() {
        let client = serve_sitemaps(
            "Sitemap: http://example.com/stall.xml\nSitemap: http://example.com/index.xml\n",
        )
        .await;
        let entries = discover_within(
            &client,
            "http://example.com",
            Some(std::time::Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert_eq!(pages(&entries), expected_pages());
    }

    type Hits = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    async fn serve(
        answer: impl Fn(&str, usize) -> Option<(u16, String)> + Send + Sync + 'static,
    ) -> (FetchClient, Hits) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let hits = Hits::default();
        let seen = hits.clone();
        let answer = std::sync::Arc::new(answer);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (seen, answer) = (seen.clone(), answer.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        let mut chunk = [0; 1024];
                        match socket.read(&mut chunk).await {
                            Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
                            _ => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head.split(' ').nth(1).unwrap().replacen(SITE, "", 1);
                    let nth = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(path.clone());
                        seen.iter().filter(|hit| **hit == path).count()
                    };
                    if path.starts_with("/slow") {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                    let Some((status, body)) = answer(&path, nth) else {
                        return;
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nLocation: {body}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        let client = FetchClient::new(crate::FetchConfig {
            proxy: Some(proxy),
            ..Default::default()
        })
        .unwrap();
        (client, hits)
    }

    const SITE: &str = "http://93.184.215.14";

    fn robots(sitemaps: &[&str]) -> Option<(u16, String)> {
        let lines = sitemaps
            .iter()
            .map(|path| format!("Sitemap: {SITE}{path}\n"));
        Some((200, lines.collect()))
    }

    fn index<T: std::fmt::Display>(children: impl IntoIterator<Item = T>) -> Option<(u16, String)> {
        let children = children.into_iter();
        let body: String = children
            .map(|path| format!("<sitemap><loc>{SITE}{path}</loc></sitemap>"))
            .collect();
        Some((200, format!("<sitemapindex>{body}</sitemapindex>")))
    }

    fn urlset(pages: &[&str], lastmod: &str) -> Option<(u16, String)> {
        let body: String = pages
            .iter()
            .map(|page| format!("<url><loc>{page}</loc><lastmod>{lastmod}</lastmod></url>"))
            .collect();
        Some((200, format!("<urlset>{body}</urlset>")))
    }

    fn missing() -> Option<(u16, String)> {
        Some((404, String::new()))
    }

    async fn discovered(client: &FetchClient) -> Vec<String> {
        pages(&discover(client, SITE).await.unwrap())
    }

    fn sorted(hits: &Hits) -> Vec<String> {
        let mut hits = hits.lock().unwrap().clone();
        hits.sort();
        hits
    }

    #[tokio::test]
    async fn indexes_that_list_each_other_are_requested_once() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => robots(&["/index-0"]),
            "/index-0" | "/index-1" | "/index-2" | "/index-3" => {
                let own = path.replace("index", "pages");
                let all = (0..4).map(|n| format!("/index-{n}"));
                index(all.chain([own]))
            }
            _ => urlset(&[&path.replace("pages", "page")], "2026-01-01"),
        })
        .await;
        assert_eq!(
            discovered(&client).await,
            ["/page-0", "/page-1", "/page-2", "/page-3"]
        );
        assert_eq!(hits.lock().unwrap().len(), 9);
    }

    #[tokio::test]
    async fn guessed_paths_with_the_same_index_share_its_children() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => missing(),
            _ if path.starts_with("/child-") => urlset(&[&format!("/page{path}")], "2026-01-01"),
            _ => index((0..50).map(|n| format!("/child-{n}"))),
        })
        .await;
        assert_eq!(discovered(&client).await.len(), 50);
        assert_eq!(hits.lock().unwrap().len(), 1 + 8 + 50);
    }

    #[tokio::test]
    async fn one_index_costs_one_request_per_child() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => robots(&["/index"]),
            "/index" => index((0..50).map(|n| format!("/child-{n}"))),
            _ => urlset(&[&format!("/page{path}")], "2026-01-01"),
        })
        .await;
        let expected: Vec<String> = (0..50).map(|n| format!("/page/child-{n}")).collect();
        assert_eq!(discovered(&client).await, expected);
        assert_eq!(hits.lock().unwrap().len(), 1 + 1 + 50);
    }

    #[tokio::test]
    async fn a_repeated_sitemap_keeps_the_place_and_values_of_its_first_listing() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => robots(&["/slow-index", "/shared", "/late"]),
            "/slow-index" => index(["/early", "/shared"]),
            "/early" => urlset(&["/a"], "early"),
            "/shared" => urlset(&["/a", "/b", "/c"], "shared"),
            _ => urlset(&["/c", "/d"], "late"),
        })
        .await;
        let entries = discover(&client, SITE).await.unwrap();
        let listed: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| (e.url.as_str(), e.last_modified.as_deref().unwrap()))
            .collect();
        assert_eq!(
            listed,
            [
                ("/a", "early"),
                ("/b", "shared"),
                ("/c", "shared"),
                ("/d", "late")
            ]
        );
        assert_eq!(hits.lock().unwrap().len(), 5);
    }

    #[tokio::test]
    async fn a_sitemap_first_seen_at_the_depth_limit_still_opens_when_listed_nearer() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => robots(&["/slow-index", "/deep-1"]),
            "/slow-index" => index(["/deep-6"]),
            "/deep-6" => index(["/pages"]),
            "/pages" => urlset(&["/found"], "2026-01-01"),
            _ => {
                let n: usize = path.trim_start_matches("/deep-").parse().unwrap();
                index([format!("/deep-{}", n + 1)])
            }
        })
        .await;
        assert_eq!(discovered(&client).await, ["/found"]);
        assert_eq!(hits.lock().unwrap().len(), 9);
    }

    #[tokio::test]
    async fn only_urls_that_send_the_same_request_count_as_one_sitemap() {
        let (client, hits) = serve(|path, _| match path {
            "/robots.txt" => robots(&["/a", "/a#top", "/x/../a", "/a/", "/A", "/a?p=1", "/moved"]),
            "/moved" => Some((302, format!("{SITE}/a"))),
            _ => urlset(&[path], "2026-01-01"),
        })
        .await;
        assert_eq!(discovered(&client).await, ["/a", "/a/", "/A", "/a?p=1"]);
        assert_eq!(
            sorted(&hits),
            ["/A", "/a", "/a", "/a/", "/a?p=1", "/moved", "/robots.txt"]
        );
    }

    #[tokio::test]
    async fn a_sitemap_that_fails_once_is_retried_and_not_lost() {
        let (client, hits) = serve(|path, nth| match (path, nth) {
            ("/robots.txt", _) => robots(&["/busy", "/dropped", "/busy", "/dropped"]),
            ("/busy", 1) => Some((503, String::new())),
            ("/dropped", 1) => None,
            _ => urlset(&[path], "2026-01-01"),
        })
        .await;
        assert_eq!(discovered(&client).await, ["/busy", "/dropped"]);
        assert_eq!(
            sorted(&hits),
            ["/busy", "/busy", "/dropped", "/dropped", "/robots.txt"]
        );
    }

    #[test]
    fn decode_sitemap_body_handles_non_utf8_gzip_lossily() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;

        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(b"<urlset><url><loc>https://example.com/\xff</loc></url></urlset>")
            .unwrap();
        let compressed = gz.finish().unwrap();

        let decoded = decode_sitemap_body(&compressed).expect("lossy UTF-8 gzip should decode");
        assert!(decoded.contains("https://example.com/"));
    }
}
