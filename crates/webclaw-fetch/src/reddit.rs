//! Reddit URL helpers for the fetch layer.
//!
//! Use the Atom feed when available and keep the original permalink for HTML.

use crate::client::FetchResult;
use crate::error::FetchError;

pub fn is_reddit_url(url: &str) -> bool {
    webclaw_core::reddit::is_reddit_url(url)
}

/// True when `url` is a public Reddit post/thread permalink (`/comments/`).
pub fn is_reddit_post_url(url: &str) -> bool {
    webclaw_core::reddit::is_reddit_url(url) && url.contains("/comments/")
}

/// The Atom feed that carries the content of a Reddit page: a thread's post
/// and up to 500 comments, a listing's posts, or search results.
pub fn to_feed_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_string();
    };
    // Normalize before splitting so both /id.json and /id/.json work.
    let path = parsed.path().trim_end_matches('/');
    if let Some(base) = path.strip_suffix(".json") {
        let base = base.to_owned();
        parsed.set_path(&base);
    }
    let segments: Vec<String> = parsed
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let comments = segments.iter().position(|s| s == "comments");
    let path = match (comments, segments.last().map(String::as_str)) {
        (_, Some(last)) if last.ends_with(".rss") => format!("/{}", segments.join("/")),
        (Some(i), _) if i + 1 < segments.len() => {
            if !parsed.query_pairs().any(|(key, _)| key == "limit") {
                parsed.query_pairs_mut().append_pair("limit", "500");
            }
            format!("/{}/.rss", segments[..=i + 1].join("/"))
        }
        (_, Some("search")) => format!("/{}.rss", segments.join("/")),
        _ if segments.is_empty() => "/.rss".to_string(),
        _ => format!("/{}/.rss", segments.join("/")),
    };
    parsed.set_path(&path);
    parsed.set_fragment(None);
    let _ = parsed.set_scheme("https");
    let _ = parsed.set_host(Some("www.reddit.com"));
    parsed.to_string()
}

/// True when the feed did not carry the page: Reddit answers with an empty
/// "Not Found" feed, a 404 or a 429 for feeds it no longer serves.
pub fn feed_refused(resp: &FetchResult) -> bool {
    resp.status != 200 || !resp.html.contains("<entry")
}

pub(crate) async fn fetch<F, Fut>(url: &str, get: F) -> Result<FetchResult, FetchError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<FetchResult, FetchError>>,
{
    let mut resp = match get(to_feed_url(url)).await {
        Ok(feed) if !feed_refused(&feed) => feed,
        Ok(_) | Err(FetchError::Request(_)) => page(url, &get).await?,
        Err(error) => return Err(error),
    };
    if is_human_check(&resp.html) {
        resp.status = 403;
    }
    resp.url = url.to_string();
    Ok(resp)
}

async fn page<F, Fut>(url: &str, get: &F) -> Result<FetchResult, FetchError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<FetchResult, FetchError>>,
{
    let page = to_page_url(url);
    let Some(thread) = to_thread_url(&page) else {
        return answered(&page, get).await;
    };
    if is_titled_thread(&page) {
        let resp = answered(&page, get).await?;
        let without_post = resp.status == 200 && !webclaw_core::reddit::is_page_html(&resp.html);
        if !without_post || is_human_check(&resp.html) {
            return Ok(resp);
        }
    }
    answered(&thread, get).await
}

async fn answered<F, Fut>(page: &str, get: &F) -> Result<FetchResult, FetchError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<FetchResult, FetchError>>,
{
    let mut resp = get(page.to_string()).await?;
    if is_human_check(&resp.html) {
        resp = get(page.to_string()).await?;
    }
    match challenge_url(&resp.html, page) {
        Some(answer) => get(answer).await,
        None => Ok(resp),
    }
}

fn thread_position(url: &url::Url) -> Option<(usize, Vec<&str>)> {
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let i = segments.iter().position(|s| *s == "comments")?;
    (i + 1 < segments.len()).then_some((i, segments))
}

fn is_titled_thread(page: &str) -> bool {
    url::Url::parse(page)
        .is_ok_and(|url| thread_position(&url).is_some_and(|(i, segments)| i + 2 < segments.len()))
}

/// The `/comments/<id>` form of a thread URL. Reddit redirects it to the
/// thread whatever its subreddit and title, while a `/r/<sub>/comments/<id>`
/// URL with a missing or wrong title answers with a page without the post.
fn to_thread_url(page: &str) -> Option<String> {
    let mut url = url::Url::parse(page).ok()?;
    let id = thread_position(&url).map(|(i, segments)| segments[i + 1].to_string())?;
    url.set_path(&format!("/comments/{id}"));
    Some(url.to_string())
}

/// The www.reddit.com page for any Reddit URL, without a `.json` or `.rss`
/// suffix.
pub fn to_page_url(url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_string();
    };
    let path = parsed.path().to_string();
    let clean = path.trim_end_matches('/');
    let path = clean
        .strip_suffix(".json")
        .or_else(|| clean.strip_suffix(".rss"))
        .unwrap_or(&path)
        .trim_end_matches("/.");
    let path = if path.is_empty() { "/" } else { path };
    parsed.set_path(path);
    parsed.set_fragment(None);
    let _ = parsed.set_scheme("https");
    let _ = parsed.set_host(Some("www.reddit.com"));
    parsed.to_string()
}

/// True for Reddit's "Prove your humanity" page, which arrives as HTTP 200.
pub fn is_human_check(html: &str) -> bool {
    html.contains("<title>Reddit - Prove your humanity</title>")
        && !webclaw_core::reddit::is_page_html(html)
}

/// True when `html` is one of Reddit's checks instead of a page.
pub(crate) fn is_check(html: &str, url: &str) -> bool {
    is_reddit_url(url) && (is_human_check(html) || challenge_url(html, url).is_some())
}

/// True for the URL that answers Reddit's script check.
pub fn is_challenge_answer(url: &str) -> bool {
    url.contains("jsc_token=")
}

/// The URL that answers Reddit's script check on `html`, if it is one.
pub fn challenge_url(html: &str, page_url: &str) -> Option<String> {
    webclaw_core::reddit::challenge_answer(html, page_url)
}

/// Reddit's server-rendered comment tree for a `/r/<sub>/comments/<id>` URL.
/// It carries the comment scores the feed leaves out.
pub fn to_comments_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(&to_page_url(url)).ok()?;
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let i = segments.iter().position(|s| *s == "comments")?;
    match (&segments[..i], segments.get(i + 1)) {
        ([r, sub], Some(id)) if *r == "r" => Some(format!(
            "https://www.reddit.com/svc/shreddit/comments/r/{sub}/t3_{id}"
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, html: &str) -> FetchResult {
        FetchResult {
            html: html.to_string(),
            document_bytes: None,
            status,
            url: String::new(),
            headers: http::HeaderMap::new(),
            elapsed: std::time::Duration::ZERO,
        }
    }

    async fn fetch_with(url: &str, site: &[(&str, FetchResult)]) -> FetchResult {
        fetch(url, |asked: String| {
            let found = site.iter().find(|(at, _)| *at == asked).map(|(_, r)| r.clone());
            async move { found.ok_or_else(|| FetchError::Build(format!("unexpected fetch {asked}"))) }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_missing_thread_feed_keeps_the_full_permalink() {
        let url = "https://www.reddit.com/r/rust/comments/abc/hello/";
        let feed_url = "https://www.reddit.com/r/rust/comments/abc/.rss?limit=500";
        let html = r#"<shreddit-post post-title="Hello" id="t3_abc"></shreddit-post>"#;
        let shown = fetch_with(
            url,
            &[(feed_url, response(404, "")), (url, response(200, html))],
        )
        .await;
        assert_eq!(shown.html, html);
        assert_eq!(shown.url, url);
    }

    const SUB: &str = "https://www.reddit.com/r/PlugInSolarUK/";
    const SUB_FEED: &str = "https://www.reddit.com/r/PlugInSolarUK/.rss";
    const SHELL: &str = r#"<html><head><script>(async e=>e+e)("ab12");</script></head><body><form hidden method="GET" action="/r/PlugInSolarUK/"><input type="hidden" name="solution" /><input type="hidden" name="jsc_token" value="t1"/></form></body></html>"#;
    const ANSWER: &str = "https://www.reddit.com/r/PlugInSolarUK/?solution=ab12ab12&jsc_token=t1";

    #[tokio::test]
    async fn a_refused_feed_reports_the_page_block_not_its_own_404() {
        let resp = fetch_with(
            SUB,
            &[
                (SUB_FEED, response(404, "<feed></feed>")),
                (SUB, response(200, SHELL)),
                (ANSWER, response(403, "<html>blocked</html>")),
            ],
        )
        .await;
        assert_eq!((resp.status, resp.url.as_str()), (403, SUB));
    }

    #[tokio::test]
    async fn a_refused_feed_falls_back_to_the_answered_page() {
        let page = r#"<html><shreddit-post permalink="/r/PlugInSolarUK/comments/a/x/"></shreddit-post></html>"#;
        let resp = fetch_with(
            SUB,
            &[
                (SUB_FEED, response(429, "")),
                (SUB, response(200, SHELL)),
                (ANSWER, response(200, page)),
            ],
        )
        .await;
        assert_eq!((resp.status, resp.html.as_str()), (200, page));
    }

    const HUMAN_CHECK: &str = "<html><head><title>Reddit - Prove your humanity</title></head><body><h1>Prove your humanity</h1></body></html>";

    async fn fetch_in_order(
        url: &str,
        answers: Vec<Result<FetchResult, FetchError>>,
    ) -> (FetchResult, Vec<String>) {
        let asked = std::sync::Mutex::new(Vec::new());
        let answers = std::sync::Mutex::new(answers.into_iter());
        let resp = fetch(url, |at: String| {
            asked.lock().unwrap().push(at);
            let next = answers.lock().unwrap().next().expect("one fetch too many");
            async move { next }
        })
        .await
        .unwrap();
        (resp, asked.into_inner().unwrap())
    }

    #[tokio::test]
    async fn the_human_check_is_asked_again_with_the_cookies_it_set() {
        let page = r#"<html><shreddit-post permalink="/r/PlugInSolarUK/comments/a/x/"></shreddit-post></html>"#;
        let (resp, asked) = fetch_in_order(
            SUB,
            vec![
                Ok(response(429, "")),
                Ok(response(200, HUMAN_CHECK)),
                Ok(response(200, SHELL)),
                Ok(response(200, page)),
            ],
        )
        .await;
        assert_eq!((resp.status, resp.html.as_str()), (200, page));
        assert_eq!(asked, [SUB_FEED, SUB, SUB, ANSWER]);
    }

    #[tokio::test]
    async fn a_human_check_that_stays_is_a_403_not_a_page() {
        for answers in [
            vec![
                Ok(response(404, "")),
                Ok(response(200, HUMAN_CHECK)),
                Ok(response(200, HUMAN_CHECK)),
            ],
            vec![
                Ok(response(404, "")),
                Ok(response(200, SHELL)),
                Ok(response(200, HUMAN_CHECK)),
            ],
        ] {
            let (resp, _) = fetch_in_order(SUB, answers).await;
            assert_eq!((resp.status, resp.url.as_str()), (403, SUB));
        }
    }

    #[test]
    fn checks_are_told_apart_from_pages_that_mention_them() {
        assert!(is_check(HUMAN_CHECK, SUB));
        assert!(is_check(SHELL, SUB));
        assert!(!is_check(HUMAN_CHECK, "https://example.com/"));
        let post = format!("{HUMAN_CHECK}<shreddit-post post-title=\"x\"></shreddit-post>");
        assert!(!is_check(&post, SUB));
    }

    #[tokio::test]
    async fn a_thread_link_without_its_title_or_subreddit_still_finds_the_post() {
        let thread = "https://www.reddit.com/comments/abc";
        let post = r#"<shreddit-post post-title="Hello" id="t3_abc"></shreddit-post>"#;
        let empty = "<html><body>r/rust</body></html>";
        for (url, asked) in [
            ("https://www.reddit.com/r/rust/comments/abc/", vec![thread]),
            ("https://www.reddit.com/comments/abc", vec![thread]),
            (
                "https://www.reddit.com/r/wrong/comments/abc/hello/",
                vec!["https://www.reddit.com/r/wrong/comments/abc/hello/", thread],
            ),
        ] {
            let mut answers = vec![Ok(response(429, ""))];
            answers.extend(asked.iter().skip(1).map(|_| Ok(response(200, empty))));
            answers.push(Ok(response(200, post)));
            let (resp, seen) = fetch_in_order(url, answers).await;
            assert_eq!((resp.html.as_str(), resp.url.as_str()), (post, url));
            assert_eq!(seen[1..], asked[..], "{url}");
        }
    }

    #[tokio::test]
    async fn a_missing_page_stays_missing() {
        let resp = fetch_with(
            SUB,
            &[
                (SUB_FEED, response(404, "<feed></feed>")),
                (SUB, response(404, "<html>not found</html>")),
            ],
        )
        .await;
        assert_eq!(resp.status, 404);
    }

    #[tokio::test]
    async fn a_served_feed_is_the_answer() {
        let feed = "<feed><entry></entry></feed>";
        let resp = fetch_with(SUB, &[(SUB_FEED, response(200, feed))]).await;
        assert_eq!((resp.status, resp.html.as_str()), (200, feed));
    }

    #[test]
    fn page_urls_drop_api_suffixes_and_move_to_www() {
        for (from, to) in [
            (
                "https://old.reddit.com/r/macapps/new/",
                "https://www.reddit.com/r/macapps/new/",
            ),
            (
                "https://www.reddit.com/comments/1w7bugd.json?limit=100",
                "https://www.reddit.com/comments/1w7bugd?limit=100",
            ),
            (
                "https://www.reddit.com/r/rust/.rss",
                "https://www.reddit.com/r/rust/",
            ),
            ("https://reddit.com", "https://www.reddit.com/"),
        ] {
            assert_eq!(to_page_url(from), to, "{from}");
        }
        assert!(is_challenge_answer(
            "https://www.reddit.com/r/rust/?solution=a&jsc_token=b"
        ));
    }

    #[test]
    fn json_suffixes_keep_the_same_feed_and_thread_id() {
        for path in ["r/rust", "r/rust/comments/abc", "search", "r/rust/top"] {
            let url = format!("https://www.reddit.com/{path}");
            for suffix in [".json", "/.json", ".json/"] {
                let input = format!("{url}{suffix}?sort=new");
                assert_eq!(to_feed_url(&input), to_feed_url(&format!("{url}?sort=new")));
                assert_eq!(to_comments_url(&input), to_comments_url(&url));
            }
        }
    }

    #[test]
    fn thread_maps_to_its_comment_feed() {
        for url in [
            "https://www.reddit.com/r/rust/comments/abc123/some_title/",
            "https://reddit.com/r/rust/comments/abc123",
            "http://np.reddit.com/r/rust/comments/abc123/some_title/def456/",
        ] {
            assert_eq!(
                to_feed_url(url),
                "https://www.reddit.com/r/rust/comments/abc123/.rss?limit=500",
                "{url}"
            );
        }
    }

    #[test]
    fn thread_keeps_its_query_and_limit() {
        assert_eq!(
            to_feed_url("https://old.reddit.com/r/rust/comments/abc123/x/?sort=new#c"),
            "https://www.reddit.com/r/rust/comments/abc123/.rss?sort=new&limit=500"
        );
        assert_eq!(
            to_feed_url("https://www.reddit.com/r/rust/comments/abc123/?limit=100"),
            "https://www.reddit.com/r/rust/comments/abc123/.rss?limit=100"
        );
    }

    #[test]
    fn thread_maps_to_its_comment_tree() {
        for url in [
            "https://www.reddit.com/r/rust/comments/1x9w6by/hey_rustaceans/",
            "https://old.reddit.com/r/rust/comments/1x9w6by/?sort=new",
            "https://www.reddit.com/r/rust/comments/1x9w6by/.rss?limit=500",
        ] {
            assert_eq!(
                to_comments_url(url).as_deref(),
                Some("https://www.reddit.com/svc/shreddit/comments/r/rust/t3_1x9w6by"),
                "{url}"
            );
        }
        assert_eq!(to_comments_url("https://www.reddit.com/r/rust/"), None);
        assert_eq!(
            to_comments_url("https://www.reddit.com/comments/1x9w6by/"),
            None
        );
    }

    #[test]
    fn listings_map_to_their_feed() {
        assert_eq!(
            to_feed_url("https://www.reddit.com/r/rust"),
            "https://www.reddit.com/r/rust/.rss"
        );
        assert_eq!(
            to_feed_url("https://old.reddit.com/r/AskReddit/top/?t=day"),
            "https://www.reddit.com/r/AskReddit/top/.rss?t=day"
        );
        assert_eq!(
            to_feed_url("https://www.reddit.com/user/someone/submitted/"),
            "https://www.reddit.com/user/someone/submitted/.rss"
        );
        assert_eq!(
            to_feed_url("https://reddit.com/"),
            "https://www.reddit.com/.rss"
        );
    }

    #[test]
    fn search_maps_to_search_feed() {
        assert_eq!(
            to_feed_url("https://www.reddit.com/search/?q=web+scraping&sort=new"),
            "https://www.reddit.com/search.rss?q=web+scraping&sort=new"
        );
        assert_eq!(
            to_feed_url("https://old.reddit.com/r/rust/search?q=async&restrict_sr=on"),
            "https://www.reddit.com/r/rust/search.rss?q=async&restrict_sr=on"
        );
    }

    #[test]
    fn feed_urls_are_unchanged() {
        for url in [
            "https://www.reddit.com/r/rust/comments/abc123/.rss?limit=500",
            "https://www.reddit.com/r/rust/new/.rss",
            "https://www.reddit.com/search.rss?q=x&sort=new",
        ] {
            assert_eq!(to_feed_url(url), url);
        }
    }
}
