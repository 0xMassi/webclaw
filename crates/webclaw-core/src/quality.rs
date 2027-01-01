//! Conservative checks for empty pages and recognizable access/error screens.
//! These describe the returned content, not whether a target can be retrieved.
use std::sync::LazyLock;

use crate::ExtractionResult;
use thiserror::Error;

static BODY_SELECTOR: LazyLock<scraper::Selector> = static_selector!("body");
static MAIN_SELECTOR: LazyLock<scraper::Selector> = static_selector!("main, [role=\"main\"]");
static PLACEHOLDER_SELECTOR: LazyLock<scraper::Selector> =
    static_selector!("[aria-busy=\"true\"], [class*=\"skeleton\" i]");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ContentIssue {
    #[error("The target returned no readable page content.")]
    Empty,
    #[error("The target returned an access challenge instead of page content.")]
    AccessDenied,
    #[error("The target returned an error page instead of the requested content.")]
    Unavailable,
    #[error("The target requires sign-in to view the requested content.")]
    LoginRequired,
}

impl ContentIssue {
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "empty_content",
            Self::AccessDenied => "bot_protection_unbypassed",
            Self::Unavailable => "upstream_error_page",
            Self::LoginRequired => "login_required",
        }
    }
}

/// Words of text a browser would show in the page body before any script
/// runs: text inside `script`, `style`, `noscript`, `template` and `svg`
/// does not count.
pub fn visible_word_count(html: &str) -> usize {
    let document = scraper::Html::parse_document(html);
    document
        .select(&BODY_SELECTOR)
        .next()
        .map_or(0, visible_words)
}

fn visible_words(root: scraper::ElementRef<'_>) -> usize {
    visible_tokens(root).count()
}

fn visible_tokens<'a>(root: scraper::ElementRef<'a>) -> impl Iterator<Item = &'a str> {
    const HIDDEN: [&str; 5] = ["script", "style", "noscript", "template", "svg"];
    root.descendants()
        .filter_map(|node| node.value().as_text().map(|text| (node, text)))
        .filter(|(node, _)| {
            !node.ancestors().any(|a| {
                a.value()
                    .as_element()
                    .is_some_and(|e| HIDDEN.contains(&e.name()))
            })
        })
        .flat_map(|(_, text)| text.split_whitespace())
}

/// Whether the page's main region still shows loading placeholders where its
/// content belongs: at least three skeleton or `aria-busy` elements next to
/// under 50 visible words, not counting "Loading" labels. Menus around the
/// region do not count as content.
pub fn main_is_placeholder(html: &str) -> bool {
    if !crate::text::contains_any_ascii_ci(html, &["skeleton", "aria-busy"]) {
        return false;
    }
    let document = scraper::Html::parse_document(html);
    let Some(main) = document.select(&MAIN_SELECTOR).next() else {
        return false;
    };
    main.select(&PLACEHOLDER_SELECTOR).take(3).count() == 3
        && visible_tokens(main)
            .filter(|word| {
                !word
                    .trim_end_matches(['.', '…'])
                    .eq_ignore_ascii_case("loading")
            })
            .take(50)
            .count()
            < 50
}

/// Empty output is intentional only when the caller selected a DOM scope.
/// Main-content mode without a matching region falls back to automatic extraction.
pub fn allows_empty_content(html: &str, options: &crate::ExtractionOptions) -> bool {
    if !options.include_selectors.is_empty() {
        return true;
    }
    options.only_main_content
        && crate::extractor::has_main_content(&scraper::Html::parse_document(html))
}

/// Same as [`allows_empty_content`] for callers that already hold a parsed DOM.
pub fn allows_empty_content_doc(doc: &scraper::Html, options: &crate::ExtractionOptions) -> bool {
    !options.include_selectors.is_empty()
        || (options.only_main_content && crate::extractor::has_main_content(doc))
}

const CONSENT_URL_FRAGMENTS: &[&str] = &[
    "://consent.",
    "collectconsent",
    "consentcheck",
    "guce.advertising.com",
];

const CONSENT_PATH_FRAGMENTS: &[&str] = &["/consent?", "/consent/"];
const CONSENT_PATH_MAX_WORDS: usize = 200;

const TRAFFIC_VERIFICATION_PATHS: &[&str] = &["/verify/traffic"];

const CONSENT_TITLES: &[&str] = &[
    "before you continue",
    "your privacy choices",
    "we value your privacy",
    "we care about your privacy",
    "cookie consent",
    "consent required",
];

fn consent_match_target(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => format!(
            "{}://{}{}{}",
            parsed.scheme(),
            parsed.host_str().unwrap_or_default(),
            parsed.path(),
            if parsed.query().is_some() { "?" } else { "" }
        )
        .to_ascii_lowercase(),
        Err(_) => url.to_ascii_lowercase(),
    }
}

/// Whether the extraction is a GDPR/cookie consent wall instead of the
/// requested page.
///
/// True when `metadata.url` (set it to the final URL after redirects) points
/// at a known consent endpoint, such as `consent.google.com`, when its path
/// has a `consent` segment and the page has under 200 words, or when the title
/// starts with an English consent-wall phrase and the page has at most 50
/// words. Providers localize their consent pages, so the URL is the primary
/// signal and the title a best-effort fallback.
pub fn is_consent_wall(result: &ExtractionResult) -> bool {
    if let Some(ref url) = result.metadata.url {
        let lower = consent_match_target(url);
        if CONSENT_URL_FRAGMENTS
            .iter()
            .any(|fragment| lower.contains(fragment))
            || (result.metadata.word_count < CONSENT_PATH_MAX_WORDS
                && CONSENT_PATH_FRAGMENTS
                    .iter()
                    .any(|fragment| lower.contains(fragment)))
        {
            return true;
        }
    }

    if result.metadata.word_count <= 50
        && let Some(ref title) = result.metadata.title
    {
        let lower = title.to_lowercase();
        if CONSENT_TITLES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            return true;
        }
    }

    false
}

fn landed_on_traffic_verification(result: &ExtractionResult) -> bool {
    result
        .metadata
        .url
        .as_deref()
        .and_then(|url| url::Url::parse(url).ok())
        .is_some_and(|url| {
            let path = url.path().to_ascii_lowercase();
            TRAFFIC_VERIFICATION_PATHS
                .iter()
                .any(|prefix| path.starts_with(prefix))
        })
}

pub fn content_issue(result: &ExtractionResult) -> Option<ContentIssue> {
    let text = result
        .content
        .plain_text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let title = result
        .metadata
        .title
        .as_deref()
        .unwrap_or("")
        .trim()
        .trim_end_matches(['.', '…', '!'])
        .to_lowercase();
    // Phrase mentions inside substantial articles are not error screens.
    if text.split_whitespace().count() < 200 {
        if matches!(
            title.as_str(),
            "just a moment" | "access denied" | "attention required" | "security check"
        ) || matches!(
            text.trim_end_matches(['.', '…', '!']),
            "please enable js and disable any ad blocker"
                | "please enable javascript and disable any ad blocker"
                | "verifying your connection"
        ) || (title.starts_with("amazon.")
            && text.contains("click the button below to continue shopping"))
        {
            return Some(ContentIssue::AccessDenied);
        }
        if text.contains("this is taking longer than usual") && text.contains("refresh") {
            return Some(ContentIssue::Unavailable);
        }
        if matches!(title.as_str(), "sign in" | "log in" | "login")
            || landed_on_traffic_verification(result)
        {
            return Some(ContentIssue::LoginRequired);
        }
    }
    if !result.content.markdown.chars().any(char::is_alphanumeric) {
        return Some(ContentIssue::Empty);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extract;

    #[test]
    fn visible_words_skip_scripts_styles_and_noscript() {
        let html = "<html><head><title>two words</title></head><body><p>one two</p><script>var a = 1;</script><style>p { color: red }</style><noscript>enable js</noscript><template>x y</template><svg><text>chart label</text></svg><div>three</div></body></html>";
        assert_eq!(visible_word_count(html), 3);
    }

    #[test]
    fn a_main_region_of_skeletons_is_a_placeholder() {
        let menu = "<nav>".to_string() + &"<a href='/x'>Department</a> ".repeat(300) + "</nav>";
        let bones = "<span class='MuiSkeleton-root' aria-busy='true'></span>".repeat(12);
        let page = |main: &str| format!("<body>{menu}<main>{main}</main></body>");
        assert!(main_is_placeholder(&page(&format!(
            "<h1>Search results</h1>{bones}"
        ))));
        assert!(main_is_placeholder(&page(&format!(
            "<h1>Search results</h1>{bones}{}",
            "<i>Loading...</i> ".repeat(80)
        ))));
        assert!(!main_is_placeholder(&page(&format!(
            "<p>{}</p>{bones}",
            "word ".repeat(60)
        ))));
        assert!(!main_is_placeholder(&page("<h1>Contact</h1>")));
        assert!(!main_is_placeholder(&format!("<body>{bones}</body>")));
    }

    #[test]
    fn main_mode_only_permits_empty_when_a_region_exists() {
        let options = crate::ExtractionOptions {
            only_main_content: true,
            ..Default::default()
        };
        assert!(allows_empty_content("<main></main>", &options));
        assert!(!allows_empty_content(
            "<body><div id='app'></div></body>",
            &options
        ));
        let options = crate::ExtractionOptions {
            exclude_selectors: vec![".cookie-banner".into()],
            ..Default::default()
        };
        assert!(!allows_empty_content("<div id='app'></div>", &options));
    }

    #[test]
    fn distinguishes_error_screens_from_short_pages_and_articles() {
        for (html, expected) in [
            ("<p>\u{200b}\u{feff}</p>", Some(ContentIssue::Empty)),
            (
                "<p>Please enable JS and disable any ad blocker</p>",
                Some(ContentIssue::AccessDenied),
            ),
            (
                "<h1>This is taking longer than usual</h1><p>Please refresh the page.</p>",
                Some(ContentIssue::Unavailable),
            ),
            (
                "<title>Sign in</title><p>Enter your password to continue.</p>",
                Some(ContentIssue::LoginRequired),
            ),
            (
                "<title>Amazon.com</title><h4>Click the button below to continue shopping</h4><form action=\"/errors/validateCaptcha\"><button>Continue shopping</button></form><a href=\"/conditions\">Conditions of Use</a>",
                Some(ContentIssue::AccessDenied),
            ),
            (
                "<p>Click the button below to continue shopping for a new sofa: our sale ends Friday.</p>",
                None,
            ),
            ("<p>Hello world.</p>", None),
            (
                "<p>Verifying your connection to the database is the first troubleshooting step.</p>",
                None,
            ),
            (
                "<title>Access denied in Python</title><p>How to fix a permissions error.</p>",
                None,
            ),
        ] {
            assert_eq!(content_issue(&extract(html, None).unwrap()), expected);
        }
        let article = format!(
            "<title>Just a moment</title><article>{}</article>",
            "An article about this phrase. ".repeat(60)
        );
        assert_eq!(content_issue(&extract(&article, None).unwrap()), None);
    }

    #[test]
    fn a_redirect_to_a_traffic_verification_screen_requires_sign_in() {
        let screen = "<title>Shopee Thailand</title><main><h1>เข้าสู่หน้าที่ต้องการไม่สำเร็จ</h1><p>ขออภัย เกิดข้อผิดพลาดบางอย่าง กรุณาลองเข้าสู่ระบบใหม่ หรือกลับไปหน้าหลัก</p><a href=\"/buyer/login\">เข้าสู่ระบบ</a><a href=\"/\">กลับไปหน้าหลัก</a></main>";
        let landed = |url: &str| content_issue(&extract(screen, Some(url)).unwrap());
        assert_eq!(
            landed("https://shopee.co.th/verify/traffic/error?is_logged_in=false"),
            Some(ContentIssue::LoginRequired)
        );
        assert_eq!(
            landed("https://shopee.tw/verify/traffic"),
            Some(ContentIssue::LoginRequired)
        );
        assert_eq!(
            landed("https://shopee.co.th/product/13007750/24536148341"),
            None
        );
        assert_eq!(landed("https://example.com/docs/verify/traffic"), None);
        let article = format!(
            "<article>{}</article>",
            "How we verify traffic sources for ad campaigns. ".repeat(40)
        );
        assert_eq!(
            content_issue(&extract(&article, Some("https://example.com/verify/traffic")).unwrap()),
            None
        );
    }

    #[test]
    fn consent_walls_are_detected_by_final_url_or_short_titled_page() {
        let google = extract(
            "<title>Bevor Sie zu Google weitergehen</title><p>Wir verwenden Cookies und Daten.</p><button>Alle akzeptieren</button>",
            Some("https://consent.google.com/ml?continue=https://chromewebstore.google.com/&gl=DE&hl=de"),
        )
        .unwrap();
        assert!(is_consent_wall(&google));

        let short_english = extract(
            "<title>Before you continue to Google</title><p>We use cookies and data to deliver services.</p>",
            Some("https://www.google.com/"),
        )
        .unwrap();
        assert!(is_consent_wall(&short_english));

        let localized_elsewhere = extract(
            "<title>Bevor Sie zu Google weitergehen</title><p>Wir verwenden Cookies und Daten.</p>",
            Some("https://www.google.de/"),
        )
        .unwrap();
        assert!(!is_consent_wall(&localized_elsewhere));

        let return_link = extract(
            "<title>Bevor Sie weiterlesen</title><p>Kurzer Text.</p>",
            Some("https://example.com/article?next=https://consent.google.com/&from=/consent/"),
        )
        .unwrap();
        assert!(!is_consent_wall(&return_link));

        let consent_path = extract(
            "<title>Bevor Sie weiterlesen</title><p>Kurzer Text.</p>",
            Some("https://news.example.com/consent?redirect=/article"),
        )
        .unwrap();
        assert!(is_consent_wall(&consent_path));
    }

    #[test]
    fn company_pages_under_cmp_are_not_consent_walls() {
        for (url, repeat) in [
            ("https://fr.indeed.com/cmp/Example--Company", 60),
            (
                "https://fr.indeed.com/cmp/Example--Company/jobs?clearPrefilter=1&start=840",
                60,
            ),
            ("https://fr.indeed.com/cmp/Example--Company/photos", 2),
        ] {
            let html = format!(
                "<title>Example Company : emplois</title><main><h1>Example Company</h1><p>{}</p></main>",
                "Auxiliaire de vie en CDI. ".repeat(repeat)
            );
            assert!(
                !is_consent_wall(&extract(&html, Some(url)).unwrap()),
                "{url}"
            );
        }
    }

    #[test]
    fn long_pages_under_a_consent_path_are_content() {
        let html = format!(
            "<title>Valid consent under the GDPR</title><article><p>{}</p></article>",
            "Consent must be freely given, specific and informed. ".repeat(40)
        );
        let guide = extract(
            &html,
            Some("https://example.com/guides/consent/valid-consent"),
        )
        .unwrap();
        assert!(!is_consent_wall(&guide));
        let host = extract(&html, Some("https://consent.example.com/")).unwrap();
        assert!(is_consent_wall(&host));
    }

    #[test]
    fn privacy_pages_with_real_content_are_not_consent_walls() {
        let html = format!(
            "<title>Your privacy choices explained</title><article><h1>Privacy policy</h1><p>{}</p></article>",
            "This section explains how we collect, store and delete account data for customers. "
                .repeat(10)
        );
        let result = extract(&html, Some("https://example.com/privacy")).unwrap();
        assert!(result.metadata.word_count > 50);
        assert!(!is_consent_wall(&result));
    }
}
