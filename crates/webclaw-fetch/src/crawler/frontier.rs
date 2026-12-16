//! Crawl frontier priority queue, query-stop heuristics, URL normalization, and path globs.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use url::Url;

use crate::error::FetchError;

pub(super) struct Ask {
    pub(super) question: webclaw_core::Question,
    pub(super) query: String,
}

impl Ask {
    pub(super) fn new(query: Option<&str>) -> Option<Arc<Self>> {
        let query = query?;
        Some(Arc::new(Self {
            question: webclaw_core::Question::new(query)?,
            query: query.to_string(),
        }))
    }
}

pub(super) const ANSWERED_RELEVANCE: f64 = 0.8;
pub(super) const ANSWERED_AFTER: usize = 8;

#[derive(Default)]
pub(super) struct Quiet {
    pub(super) best: f64,
    pub(super) since: usize,
}

impl Quiet {
    pub(super) fn answered(&mut self, relevance: f64) -> bool {
        if relevance > self.best {
            self.best = relevance;
            self.since = 0;
        } else {
            self.since += 1;
        }
        self.best >= ANSWERED_RELEVANCE && self.since >= ANSWERED_AFTER
    }
}

pub(super) type FrontierKey = (Reverse<u64>, usize, i64);

#[derive(Default)]
pub(super) struct Frontier {
    pub(super) queue: BTreeMap<FrontierKey, String>,
    pub(super) hosts: HashMap<String, BTreeSet<FrontierKey>>,
    pub(super) back: i64,
    pub(super) front: i64,
    pub(super) evict: bool,
}

impl Frontier {
    pub(super) fn key(score: f64, depth: usize, seq: i64) -> FrontierKey {
        let score = if score.is_finite() && score > 0.0 {
            score
        } else {
            0.0
        };
        (Reverse(score.to_bits()), depth, seq)
    }

    pub(super) fn insert(&mut self, key: FrontierKey, url: String) {
        self.hosts
            .entry(pace_key(&url).unwrap_or_default())
            .or_default()
            .insert(key);
        self.queue.insert(key, url);
    }

    pub(super) fn remove(&mut self, key: &FrontierKey) -> Option<String> {
        let url = self.queue.remove(key)?;
        let host = pace_key(&url).unwrap_or_default();
        if let Some(keys) = self.hosts.get_mut(&host) {
            keys.remove(key);
            if keys.is_empty() {
                self.hosts.remove(&host);
            }
        }
        Some(url)
    }

    pub(super) fn push_back(&mut self, url: String, depth: usize, score: f64) {
        self.insert(Self::key(score, depth, self.back), url);
        self.back += 1;
    }

    pub(super) fn push_front(&mut self, url: String, depth: usize, score: f64) {
        self.front -= 1;
        self.insert(Self::key(score, depth, self.front), url);
    }

    pub(super) fn push_capped(
        &mut self,
        url: String,
        depth: usize,
        score: f64,
        cap: usize,
    ) -> bool {
        if self.queue.len() >= cap {
            let key = Self::key(score, depth, self.back);
            match self.queue.last_key_value() {
                Some((&last, _)) if self.evict && key < last => {
                    self.remove(&last);
                }
                _ => return false,
            }
        }
        self.push_back(url, depth, score);
        true
    }

    // ponytail: each pop looks at the head of every queued host; keep the heads in a heap if a crawl queues thousands of hosts at once.
    pub(super) fn pop(
        &mut self,
        deepest_allowed: usize,
        mut ready: impl FnMut(&str) -> bool,
    ) -> Option<(String, usize, f64)> {
        let key = self
            .hosts
            .iter()
            .filter_map(|(host, keys)| {
                keys.first()
                    .filter(|(_, depth, _)| *depth <= deepest_allowed)
                    .filter(|_| ready(host))
            })
            .min()
            .copied()?;
        let url = self.remove(&key)?;
        let (Reverse(score), depth, _) = key;
        Some((url, depth, f64::from_bits(score)))
    }

    pub(super) fn len(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn snapshot(&self) -> Vec<(String, (usize, f64))> {
        self.queue
            .iter()
            .map(|((Reverse(score), depth, _), url)| {
                (url.clone(), (*depth, f64::from_bits(*score)))
            })
            .collect()
    }

    pub(super) fn into_vec(self) -> Vec<(String, usize)> {
        self.queue
            .into_iter()
            .map(|((_, depth, _), url)| (url, depth))
            .collect()
    }
}

pub(super) struct Page {
    pub(super) extraction: Result<webclaw_core::ExtractionResult, String>,
    pub(super) links: Vec<webclaw_core::Anchor>,
    pub(super) redirect: Option<String>,
    pub(super) words: Option<webclaw_core::PageWords>,
}

impl Page {
    pub(super) fn failed(error: String) -> Self {
        Self {
            extraction: Err(error),
            links: Vec::new(),
            redirect: None,
            words: None,
        }
    }

    pub(super) fn read(mut self, ask: &Ask) -> Self {
        if let Ok(e) = &mut self.extraction {
            self.words = Some(ask.question.read(&e.content.markdown, &self.links));
            webclaw_core::focus_extraction(e, &ask.query);
        }
        self
    }
}

/// Canonical origin string for comparing same-origin: "scheme://host[:port]".
pub(crate) fn origin_key(url: &Url) -> String {
    let port_suffix = match url.port() {
        Some(p) => format!(":{p}"),
        None => String::new(),
    };
    let host = url.host_str().unwrap_or("");
    let host = host.strip_prefix("www.").unwrap_or(host);
    format!("{}://{}{}", url.scheme(), host, port_suffix)
}

/// Extract the root domain from a URL for subdomain comparison.
/// "blog.docs.example.com" -> "example.com", "example.co.uk" -> "example.co.uk" (best-effort).
///
/// Uses a simple heuristic: take the last two labels, or three if the second-to-last
/// is short (<=3 chars, likely a country SLD like "co.uk", "com.au").
pub(super) fn root_domain(url: &Url) -> String {
    let host = url.host_str().unwrap_or("");
    let host = host.strip_prefix("www.").unwrap_or(host);
    let labels: Vec<&str> = host.split('.').collect();

    if labels.len() <= 2 {
        return host.to_ascii_lowercase();
    }

    // Heuristic for two-part TLDs (co.uk, com.au, org.br, etc.)
    let sld = labels[labels.len() - 2];
    if labels.len() >= 3 && sld.len() <= 3 {
        labels[labels.len() - 3..].join(".").to_ascii_lowercase()
    } else {
        labels[labels.len() - 2..].join(".").to_ascii_lowercase()
    }
}

/// Normalize a URL for dedup: strip fragment, remove trailing slash (except root "/"),
/// lowercase scheme + host. Preserves query params and path case.
pub(super) fn without_fragment(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.to_string()
}

pub(super) fn dedup_key(url: &str) -> String {
    Url::parse(url).map_or_else(|_| url.to_string(), |u| page_key(&u))
}

pub(super) fn page_key(url: &Url) -> String {
    normalize(&as_https(url))
}

pub(crate) fn as_https(url: &Url) -> Url {
    let mut url = url.clone();
    if url.scheme() == "http" {
        let _ = url.set_scheme("https");
    }
    url
}

pub(super) fn pace_key(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .map(|u| as_https(&u).origin().ascii_serialization())
}

pub(crate) fn normalize(url: &Url) -> String {
    let scheme = url.scheme();
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    let port_suffix = match url.port() {
        Some(p) => format!(":{p}"),
        None => String::new(),
    };

    let mut path = url.path().to_string();
    if path.len() > 1 && path.ends_with('/') {
        path.pop();
    }

    let query = match url.query() {
        Some(q) => format!("?{q}"),
        None => String::new(),
    };

    // Fragment intentionally omitted
    format!("{scheme}://{host}{port_suffix}{path}{query}")
}

/// Maximum number of `**` wildcards allowed in a single user glob. Each
/// additional `**` multiplies the backtracking fan-out of `glob_match_inner`
/// against adversarial paths; 4 is a practical ceiling for legitimate
/// nested include/exclude patterns and still keeps the matcher linear-ish.
pub(super) const MAX_GLOB_DOUBLESTAR: usize = 4;

/// Maximum glob pattern length. Keeps a single pattern from taking
/// megabytes of RAM if someone copy-pastes garbage into --include.
pub(super) const MAX_GLOB_LEN: usize = 1024;

/// Validate a user-supplied glob pattern before it hits the matcher.
/// Rejects patterns that would drive `glob_match_inner` into pathological
/// backtracking (too many `**`, excessive length).
pub(crate) fn validate_glob(pat: &str) -> Result<(), FetchError> {
    if pat.len() > MAX_GLOB_LEN {
        return Err(FetchError::Build(format!(
            "glob pattern exceeds {MAX_GLOB_LEN} chars ({} given)",
            pat.len()
        )));
    }
    // Count non-overlapping occurrences of `**`.
    let bytes = pat.as_bytes();
    let mut count = 0usize;
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'*' {
            count += 1;
            // Skip run of consecutive `*` so `***` counts as one.
            while i < bytes.len() && bytes[i] == b'*' {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if count > MAX_GLOB_DOUBLESTAR {
        return Err(FetchError::Build(format!(
            "glob pattern has {count} `**` wildcards (max {MAX_GLOB_DOUBLESTAR})"
        )));
    }
    Ok(())
}

pub(crate) fn is_page_path(path: &str) -> bool {
    const SKIP_EXTENSIONS: &[&str] = &[
        ".pdf", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".css", ".js", ".zip",
        ".tar", ".gz", ".tgz", ".bz2", ".xz", ".7z", ".rar", ".xml", ".rss", ".mp3", ".mp4",
        ".avi", ".mov", ".woff", ".woff2", ".ttf", ".eot", ".msi", ".pkg", ".exe", ".dmg", ".deb",
        ".rpm", ".apk", ".iso",
    ];
    !SKIP_EXTENSIONS.iter().any(|ext| path.ends_with(ext))
}

pub(crate) fn path_allowed(
    path: &str,
    prefix: Option<&str>,
    include: &[String],
    exclude: &[String],
) -> bool {
    prefix.is_none_or(|p| path.starts_with(p))
        && (include.is_empty() || include.iter().any(|pat| pattern_match(pat, path)))
        && !exclude.iter().any(|pat| pattern_match(pat, path))
}

pub(super) fn pattern_match(pattern: &str, path: &str) -> bool {
    if !pattern.contains(['*', '?']) {
        return path.contains(pattern);
    }
    if pattern.starts_with('*') && !pattern.starts_with("**") {
        let tail = if pattern.ends_with('*') && !pattern.ends_with("**") {
            "*"
        } else {
            ""
        };
        return glob_match(&format!("*{pattern}{tail}"), path);
    }
    glob_match(pattern, path)
}

/// Simple glob matching for URL paths. Supports:
/// - `*` matches any characters within a single path segment (no `/`)
/// - `**` matches any characters including `/` (any number of segments)
/// - Literal characters match exactly
///
/// Examples:
/// - `/api/*` matches `/api/users` but not `/api/users/123`
/// - `/api/**` matches `/api/users`, `/api/users/123`, `/api/a/b/c`
/// - `/docs/*/intro` matches `/docs/v2/intro`
pub(super) fn glob_match(pattern: &str, path: &str) -> bool {
    let (pat, text) = (pattern.as_bytes(), path.as_bytes());
    let mut memo = vec![None; (pat.len() + 1) * (text.len() + 1)];
    glob_at(pat, text, 0, 0, &mut memo)
}

pub(super) fn glob_at(
    pat: &[u8],
    text: &[u8],
    p: usize,
    t: usize,
    memo: &mut [Option<bool>],
) -> bool {
    let key = p * (text.len() + 1) + t;
    if let Some(hit) = memo[key] {
        return hit;
    }
    let hit = if t == text.len() {
        pat[p..].iter().all(|&c| c == b'*')
    } else if pat.get(p) == Some(&b'*') && pat.get(p + 1) == Some(&b'*') {
        let mut q = p;
        while pat.get(q) == Some(&b'*') {
            q += 1;
        }
        if pat.get(q) == Some(&b'/') {
            q += 1;
        }
        q >= pat.len() || (t..=text.len()).any(|s| glob_at(pat, text, q, s, memo))
    } else if pat.get(p) == Some(&b'*') {
        glob_at(pat, text, p + 1, t, memo)
            || (text[t] != b'/' && glob_at(pat, text, p, t + 1, memo))
    } else if p < pat.len() && (pat[p] == text[t] || pat[p] == b'?') {
        glob_at(pat, text, p + 1, t + 1, memo)
    } else {
        false
    };
    memo[key] = Some(hit);
    hit
}
