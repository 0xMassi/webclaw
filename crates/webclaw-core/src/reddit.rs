//! Reddit extractor over Reddit's public Atom feeds.
//!
//! The fetch layer maps Reddit page URLs to their `.rss` feed; this module
//! turns that feed into markdown, and a comment thread into [`RedditThread`].

use std::sync::LazyLock;

use scraper::{ElementRef, Html, Selector};
use serde::Serialize;
use sxd_document::dom::{ChildOfElement, ChildOfRoot, Element};

use crate::{Content, DomainData, DomainType, ExtractionResult, Metadata};

static FORM_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("form").expect("valid form selector"));
static INPUT_NAME_VALUE_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("input[name][value]").expect("valid input selector"));
static DIV_MD_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("div.md").expect("valid div.md selector"));
static ANCHOR_HREF_SEL: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("a[href]").expect("valid a[href] selector"));

#[derive(Serialize)]
pub struct RedditPost {
    pub id: Option<String>,
    pub title: String,
    pub author: String,
    pub subreddit: Option<String>,
    pub score: Option<i64>,
    pub body: Option<String>,
    pub num_comments: usize,
    pub permalink: String,
    pub url: Option<String>,
    pub is_self: bool,
    pub flair: Option<String>,
    pub created_utc: Option<String>,
}

#[derive(Serialize)]
pub struct RedditComment {
    pub id: Option<String>,
    pub author: String,
    pub body: String,
    pub score: Option<i64>,
    pub depth: usize,
    pub is_op: bool,
    pub created_utc: Option<String>,
    pub replies: Vec<RedditComment>,
}

#[derive(Serialize)]
pub struct RedditThread {
    #[serde(rename = "url")]
    pub source_url: String,
    pub post: Option<RedditPost>,
    pub comments: Vec<RedditComment>,
}

pub fn is_reddit_url(url: &str) -> bool {
    matches!(
        host_of(url),
        "reddit.com" | "www.reddit.com" | "old.reddit.com" | "np.reddit.com" | "new.reddit.com"
    )
}

/// Fill comment scores from Reddit's server-rendered comment tree, matched
/// by comment id. The tree lists the first page of comments, so comments it
/// leaves out keep `None`, and so does the post.
pub fn apply_comment_scores(thread: &mut RedditThread, comment_tree: &str) {
    static COMMENT: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse("shreddit-comment[thingid][score]").expect("valid selector")
    });
    let doc = Html::parse_document(comment_tree);
    let scores: std::collections::HashMap<&str, i64> = doc
        .select(&COMMENT)
        .filter_map(|c| {
            let id = c.value().attr("thingid")?.strip_prefix("t1_")?;
            Some((id, c.value().attr("score")?.parse().ok()?))
        })
        .collect();
    for comment in &mut thread.comments {
        if let Some(score) = comment.id.as_deref().and_then(|id| scores.get(id)) {
            comment.score = Some(*score);
        }
    }
}

/// Parse a comment thread from its Atom feed. `None` when `url` is not a
/// thread or `feed` is not a Reddit Atom feed.
pub fn try_extract_thread(feed: &str, url: &str) -> Option<RedditThread> {
    let id = thread_id(url)?;
    let thread = if is_page_html(feed) {
        thread_from_html(&Html::parse_document(feed), url)?
    } else {
        thread_from_feed(&parse_feed(feed)?, url)?
    };
    let post = thread.post.as_ref()?;
    let actual = post.id.as_deref().or_else(|| thread_id(&post.permalink))?;
    (actual.eq_ignore_ascii_case(id) && !post.title.trim().is_empty()).then_some(thread)
}

fn thread_id(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next()?;
    let id = path.split_once("/comments/")?.1.split('/').next()?;
    let id = id
        .strip_suffix(".json")
        .or_else(|| id.strip_suffix(".rss"))
        .unwrap_or(id);
    (!id.is_empty()).then_some(id)
}

/// Reddit gates logged-out page views behind a script that doubles a seed
/// string and submits it with a token. Returns the URL that answers it.
pub fn challenge_answer(html: &str, page_url: &str) -> Option<String> {
    const SEED: &str = "async e=>e+e)(\"";
    let start = html.find(SEED)? + SEED.len();
    let seed = &html[start..start + html[start..].find('"')?];
    if seed.is_empty() || !seed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let doc = Html::parse_document(html);
    let form = doc
        .select(&FORM_SEL)
        .find(|f| f.inner_html().contains("jsc_token"))?;
    let page = url::Url::parse(page_url).ok()?;
    let mut answer = page.join(form.value().attr("action")?).ok()?;
    {
        let mut query = answer.query_pairs_mut();
        query.clear();
        query.append_pair("solution", &format!("{seed}{seed}"));
        for input in form.select(&INPUT_NAME_VALUE_SEL) {
            let (Some(name), Some(value)) =
                (input.value().attr("name"), input.value().attr("value"))
            else {
                continue;
            };
            query.append_pair(name, value);
        }
        query.extend_pairs(page.query_pairs());
    }
    Some(answer.to_string())
}

/// True for Reddit's server-rendered page, which carries posts as
/// `<shreddit-post>` elements.
pub fn is_page_html(body: &str) -> bool {
    body.contains("<shreddit-post")
}

fn attr(el: ElementRef, name: &str) -> Option<String> {
    el.value()
        .attr(name)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn post_from_html(el: ElementRef, body: Option<String>) -> Option<RedditPost> {
    let permalink = attr(el, "permalink")?;
    let link = attr(el, "content-href").filter(|href| !href.contains(&permalink));
    Some(RedditPost {
        id: attr(el, "id").map(|id| id.trim_start_matches("t3_").to_string()),
        title: attr(el, "post-title")?,
        author: attr(el, "author").unwrap_or_else(|| "[deleted]".to_string()),
        subreddit: attr(el, "subreddit-name"),
        score: attr(el, "score").and_then(|s| s.parse().ok()),
        body,
        num_comments: attr(el, "comment-count")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        permalink: format!("https://www.reddit.com{permalink}"),
        is_self: link.is_none(),
        url: link,
        flair: None,
        created_utc: attr(el, "created-timestamp"),
    })
}

/// Extract one comment, keeping nested replies separate from its body.
/// The caller is responsible for matching the post and parent identifiers.
pub fn comment_from_html(c: scraper::ElementRef<'_>, op: &str) -> Option<RedditComment> {
    static COMMENT_BODY: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse(r#"[slot="comment"]"#).expect("valid selector")
    });
    let id = attr(c, "thingid")?;
    let own = format!("{id}-comment-rtjson-content");
    let body = c
        .select(&COMMENT_BODY)
        .find(|b| b.value().attr("id") == Some(own.as_str()))
        .map(md_to_markdown)
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            c.value()
                .attr("is-comment-deleted")
                .map(|_| "[deleted]".to_string())
        })?;
    let author = attr(c, "author").unwrap_or_else(|| "[deleted]".to_string());
    Some(RedditComment {
        id: Some(id.trim_start_matches("t1_").to_string()),
        is_op: !op.is_empty() && author == op,
        author,
        body,
        score: attr(c, "score").and_then(|s| s.parse().ok()),
        depth: attr(c, "depth")
            .and_then(|d| d.parse::<usize>().ok())
            .unwrap_or(0)
            .min(MAX_DEPTH),
        created_utc: attr(c, "created"),
        replies: vec![],
    })
}

fn thread_from_html(doc: &Html, url: &str) -> Option<RedditThread> {
    static POST: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse("shreddit-post[post-title]").expect("valid selector")
    });
    static BODY: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse(r#"shreddit-post [slot="text-body"] .md, shreddit-post [slot="text-body"]"#)
            .expect("valid selector")
    });
    static COMMENT: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse("shreddit-comment[thingid]").expect("valid selector")
    });
    let body = doc
        .select(&BODY)
        .next()
        .map(md_to_markdown)
        .filter(|b| !b.is_empty());
    let post = doc
        .select(&POST)
        .next()
        .and_then(|el| post_from_html(el, body));
    let op = post.as_ref().map(|p| p.author.clone()).unwrap_or_default();
    let comments: Vec<RedditComment> = doc
        .select(&COMMENT)
        .filter_map(|c| comment_from_html(c, &op))
        .collect();
    if post.is_none() && comments.is_empty() {
        return None;
    }
    Some(RedditThread {
        source_url: url.to_string(),
        post,
        comments,
    })
}

fn listing_from_html(doc: &Html, url: &str) -> Option<ExtractionResult> {
    static POST: std::sync::LazyLock<Selector> = std::sync::LazyLock::new(|| {
        Selector::parse("shreddit-post[post-title]").expect("valid selector")
    });
    static TITLE: std::sync::LazyLock<Selector> =
        std::sync::LazyLock::new(|| Selector::parse("h1").expect("valid selector"));
    let posts: Vec<RedditPost> = doc
        .select(&POST)
        .filter_map(|el| post_from_html(el, None))
        .collect();
    if posts.is_empty() {
        return None;
    }
    let title = doc
        .select(&TITLE)
        .next()
        .map(|h| h.text().collect::<String>().trim().to_string())
        .filter(|t| !t.is_empty());
    let mut out = String::new();
    if let Some(title) = &title {
        out.push_str(&format!("# {title}\n\n"));
    }
    for p in &posts {
        out.push_str(&format!("## [{}]({})\n\n", p.title, p.permalink));
        let mut line = vec![format!("**u/{}**", p.author)];
        line.extend(p.subreddit.as_ref().map(|s| format!("r/{s}")));
        line.extend(p.score.map(pt_label));
        match p.num_comments {
            0 => {}
            1 => line.push("1 comment".to_string()),
            n => line.push(format!("{n} comments")),
        }
        line.extend(p.created_utc.clone());
        out.push_str(&line.join(" · "));
        out.push_str("\n\n");
        if let Some(link) = &p.url {
            out.push_str(&format!("[Link]({link})\n\n"));
        }
    }
    let mut listing = result(collapse_blank_lines(out.trim_end()), url, title, None, None);
    listing.content.links = posts
        .into_iter()
        .map(|p| crate::Link {
            text: p.title,
            href: p.permalink,
        })
        .collect();
    Some(listing)
}

/// Entry point for `webclaw-core`'s extraction fast path: a thread or a
/// listing (subreddit, search, user) from its Atom feed.
pub fn try_extract(feed: &str, url: &str) -> Option<ExtractionResult> {
    if thread_id(url).is_some() {
        let thread = try_extract_thread(feed, url)?;
        let post = thread.post.as_ref()?;
        let mut extracted = result(
            to_markdown(&thread),
            url,
            Some(post.title.clone()),
            Some(post.author.clone()),
            post.subreddit.clone(),
        );
        extracted.content.links.push(crate::Link {
            text: post.title.clone(),
            href: post.permalink.clone(),
        });
        return Some(extracted);
    }
    if is_page_html(feed) {
        return listing_from_html(&Html::parse_document(feed), url);
    }
    let feed = parse_feed(feed)?;
    if feed.entries.is_empty() {
        return None;
    }
    let mut listing = result(listing_markdown(&feed), url, feed.title, None, None);
    listing.content.links = feed
        .entries
        .into_iter()
        .map(|e| crate::Link {
            text: e.title,
            href: e.link,
        })
        .collect();
    Some(listing)
}

struct Feed {
    title: Option<String>,
    entries: Vec<Entry>,
}

struct Entry {
    id: String,
    author: String,
    title: String,
    link: String,
    content: Html,
    published: Option<String>,
    subreddit: Option<String>,
}

fn parse_feed(body: &str) -> Option<Feed> {
    let body = body.trim_start_matches('\u{feff}');
    let head = &body.as_bytes()[..body.len().min(512)];
    if !head.windows(5).any(|w| w == b"<feed") {
        return None;
    }
    let package = sxd_document::parser::parse(body).ok()?;
    let doc = package.as_document();
    let feed = doc.root().children().into_iter().find_map(|c| match c {
        ChildOfRoot::Element(e) if e.name().local_part() == "feed" => Some(e),
        _ => None,
    })?;
    let entries = elements(feed, "entry")
        .into_iter()
        .filter_map(parse_entry)
        .collect();
    Some(Feed {
        title: child_text(feed, "title"),
        entries,
    })
}

fn parse_entry(e: Element) -> Option<Entry> {
    let author = elements(e, "author")
        .first()
        .and_then(|a| child_text(*a, "name"))
        .map(|n| n.trim_start_matches("/u/").to_string())
        .unwrap_or_else(|| "[deleted]".to_string());
    Some(Entry {
        id: child_text(e, "id")?,
        author,
        title: child_text(e, "title").unwrap_or_default(),
        link: elements(e, "link")
            .first()
            .and_then(|l| l.attribute_value("href"))
            .unwrap_or_default()
            .to_string(),
        content: Html::parse_fragment(&child_text(e, "content").unwrap_or_default()),
        published: child_text(e, "published").or_else(|| child_text(e, "updated")),
        subreddit: elements(e, "category")
            .first()
            .and_then(|c| c.attribute_value("term"))
            .filter(|t| !t.starts_with("u/"))
            .map(str::to_string),
    })
}

fn elements<'d>(el: Element<'d>, name: &str) -> Vec<Element<'d>> {
    el.children()
        .into_iter()
        .filter_map(|c| match c {
            ChildOfElement::Element(e) if e.name().local_part() == name => Some(e),
            _ => None,
        })
        .collect()
}

fn child_text(el: Element, name: &str) -> Option<String> {
    let child = *elements(el, name).first()?;
    let text: String = child
        .children()
        .into_iter()
        .filter_map(|c| match c {
            ChildOfElement::Text(t) => Some(t.text()),
            _ => None,
        })
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn thread_from_feed(feed: &Feed, url: &str) -> Option<RedditThread> {
    let comments: Vec<_> = feed
        .entries
        .iter()
        .filter(|e| e.id.starts_with("t1_"))
        .collect();
    let post = feed.entries.iter().find(|e| e.id.starts_with("t3_"));
    if post.is_none() && comments.is_empty() {
        return None;
    }
    let op = post.map(|p| p.author.as_str()).unwrap_or("");
    Some(RedditThread {
        source_url: url.to_string(),
        post: post.map(|p| to_post(p, comments.len())),
        comments: comments
            .into_iter()
            .map(|c| RedditComment {
                id: Some(c.id.trim_start_matches("t1_").to_string()),
                author: c.author.clone(),
                body: entry_body(c).unwrap_or_default(),
                score: None,
                depth: 0,
                is_op: !op.is_empty() && c.author == op,
                created_utc: c.published.clone(),
                replies: vec![],
            })
            .collect(),
    })
}

fn to_post(e: &Entry, num_comments: usize) -> RedditPost {
    let url = external_link(e);
    RedditPost {
        id: Some(e.id.trim_start_matches("t3_").to_string()),
        title: e.title.clone(),
        author: e.author.clone(),
        subreddit: e.subreddit.clone(),
        score: None,
        body: entry_body(e),
        num_comments,
        permalink: e.link.clone(),
        is_self: url.is_none(),
        url,
        flair: None,
        created_utc: e.published.clone(),
    }
}

fn entry_body(e: &Entry) -> Option<String> {
    e.content
        .select(&DIV_MD_SEL)
        .next()
        .map(md_to_markdown)
        .filter(|s| !s.is_empty())
}

fn external_link(e: &Entry) -> Option<String> {
    let href = e
        .content
        .select(&ANCHOR_HREF_SEL)
        .find(|a| a.text().collect::<String>().trim() == "[link]")?
        .value()
        .attr("href")?;
    (href.trim_end_matches('/') != e.link.trim_end_matches('/')).then(|| href.to_string())
}

fn result(
    md: String,
    url: &str,
    title: Option<String>,
    author: Option<String>,
    site_name: Option<String>,
) -> ExtractionResult {
    ExtractionResult {
        metadata: Metadata {
            title,
            description: None,
            author,
            published_date: None,
            language: Some("en".to_string()),
            url: Some(url.to_string()),
            site_name,
            image: None,
            favicon: None,
            word_count: md.split_whitespace().count(),
        },
        content: Content {
            plain_text: plain_text(&md),
            markdown: md,
            links: vec![],
            images: vec![],
            code_blocks: vec![],
            raw_html: None,
        },
        domain_data: Some(DomainData {
            domain_type: DomainType::Social,
        }),
        structured_data: vec![],
    }
}

pub fn to_markdown(thread: &RedditThread) -> String {
    let mut out = String::new();

    if let Some(p) = &thread.post {
        out.push_str(&format!("# {}\n\n", p.title));
        let mut line = vec![format!("**u/{}**", p.author)];
        line.extend(p.subreddit.as_ref().map(|s| format!("r/{s}")));
        line.extend(p.score.map(pt_label));
        match p.num_comments {
            0 => {}
            1 => line.push("1 comment".to_string()),
            n => line.push(format!("{n} comments")),
        }
        out.push_str(&line.join(" · "));
        out.push_str("\n\n");
        if let Some(body) = &p.body {
            out.push_str(body);
            out.push_str("\n\n");
        }
        if let Some(link) = &p.url {
            out.push_str(&format!("[Link]({link})\n\n"));
        }
        out.push_str("---\n\n");
    }

    if !thread.comments.is_empty() {
        out.push_str("## Comments\n\n");
        for c in &thread.comments {
            render_comment(c, &mut out, 0);
        }
    }

    collapse_blank_lines(out.trim_end())
}

fn listing_markdown(feed: &Feed) -> String {
    let mut out = String::new();
    if let Some(title) = &feed.title {
        out.push_str(&format!("# {title}\n\n"));
    }
    for e in &feed.entries {
        out.push_str(&format!("## [{}]({})\n\n", e.title, e.link));
        let mut line = vec![format!("**u/{}**", e.author)];
        line.extend(e.subreddit.as_ref().map(|s| format!("r/{s}")));
        line.extend(e.published.clone());
        out.push_str(&line.join(" · "));
        out.push_str("\n\n");
        if let Some(body) = entry_body(e) {
            out.push_str(&body);
            out.push_str("\n\n");
        }
        if let Some(link) = external_link(e) {
            out.push_str(&format!("[Link]({link})\n\n"));
        }
    }
    collapse_blank_lines(out.trim_end())
}

fn render_comment(c: &RedditComment, out: &mut String, nest: usize) {
    let depth = c.depth.min(MAX_DEPTH);
    let q = "> ".repeat(depth);
    let blank = ">".repeat(depth);
    let mut line = vec![if c.is_op {
        format!("**u/{} [OP]**", c.author)
    } else {
        format!("**u/{}**", c.author)
    }];
    line.extend(c.score.map(pt_label));
    out.push_str(&format!("{q}{}\n", line.join(" · ")));
    for l in c.body.lines() {
        if l.is_empty() {
            out.push_str(&blank);
        } else {
            out.push_str(&q);
            out.push_str(l);
        }
        out.push('\n');
    }
    out.push('\n');
    if nest >= MAX_DEPTH {
        return;
    }
    for reply in &c.replies {
        render_comment(reply, out, nest + 1);
    }
}

fn pt_label(n: i64) -> String {
    match n {
        1 | -1 => format!("{n} pt"),
        n => format!("{n} pts"),
    }
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut newlines = 0;
    for ch in s.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(ch);
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out
}

fn plain_text(md: &str) -> String {
    md.lines()
        .map(|l| {
            let l = l.trim_start();
            let l = l
                .strip_prefix("> ")
                .or_else(|| l.strip_prefix('>'))
                .unwrap_or(l);
            let l = l.trim_start_matches('#').trim_start();
            l.replace("**", "")
                .replace("~~", "")
                .replace(['*', '`'], "")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

const MAX_DEPTH: usize = 64;

fn md_to_markdown(el: ElementRef) -> String {
    let mut out = String::new();
    render_children(el, &mut out, 0);
    out.trim().to_string()
}

fn render_children(el: ElementRef, out: &mut String, depth: usize) {
    use scraper::node::Node;
    for child in el.children() {
        match child.value() {
            Node::Text(t) if out.ends_with('\n') => out.push_str(t.trim_start()),
            Node::Text(t) => out.push_str(t.as_ref()),
            Node::Element(_) => {
                if let Some(c) = ElementRef::wrap(child) {
                    render_node(c, out, depth + 1);
                }
            }
            _ => {}
        }
    }
}

fn render_node(el: ElementRef, out: &mut String, depth: usize) {
    if depth > MAX_DEPTH {
        out.extend(el.text());
        return;
    }
    match el.value().name() {
        "p" | "div" => {
            let mut inner = String::new();
            render_children(el, &mut inner, depth);
            let t = inner.trim();
            if !t.is_empty() {
                out.push_str(t);
                out.push_str("\n\n");
            }
        }
        "br" => out.push('\n'),
        "strong" | "b" => {
            let t: String = el.text().collect();
            let t = t.trim();
            if !t.is_empty() {
                out.push_str(&format!("**{t}**"));
            }
        }
        "em" | "i" => {
            let t: String = el.text().collect();
            let t = t.trim();
            if !t.is_empty() {
                out.push_str(&format!("*{t}*"));
            }
        }
        "del" | "s" | "strike" => {
            let t: String = el.text().collect();
            let t = t.trim();
            if !t.is_empty() {
                out.push_str(&format!("~~{t}~~"));
            }
        }
        "code" => {
            let t: String = el.text().collect();
            out.push('`');
            out.push_str(t.trim());
            out.push('`');
        }
        "pre" => {
            let t: String = el.text().collect();
            out.push_str("```\n");
            out.push_str(t.trim_end_matches('\n'));
            out.push_str("\n```\n\n");
        }
        "figure" if el.value().classes().any(|name| name == "rte-media") => {
            static IMAGE: std::sync::LazyLock<Selector> =
                std::sync::LazyLock::new(|| Selector::parse("a[href] img").unwrap());
            let image = el
                .select(&IMAGE)
                .next()
                .and_then(|node| node.parent().and_then(ElementRef::wrap))
                .and_then(|a| a.attr("href"))
                .filter(|url| {
                    (url.starts_with("https://preview.redd.it/")
                        || url.starts_with("https://i.redd.it/"))
                        && !url.contains(['(', ')', '<', '>'])
                        && !url.contains(char::is_whitespace)
                });
            if let Some(url) = image {
                out.push_str(&format!("![img]({url})\n\n"));
            } else {
                render_children(el, out, depth);
            }
        }
        "a" => {
            let text: String = el.text().collect();
            let text = text.trim();
            if !text.is_empty() {
                let href = el.value().attr("href").unwrap_or("");
                if href.starts_with("http://") || href.starts_with("https://") {
                    if out.ends_with("](") && text == href {
                        out.push_str(text);
                    } else {
                        out.push_str(&format!("[{text}]({href})"));
                    }
                } else if href.starts_with('/') {
                    out.push_str(&format!("[{text}](https://www.reddit.com{href})"));
                } else {
                    out.push_str(text);
                }
            }
        }
        "blockquote" => {
            let mut inner = String::new();
            render_children(el, &mut inner, depth);
            let trimmed = inner.trim();
            for line in trimmed.lines() {
                out.push('>');
                if !line.is_empty() {
                    out.push(' ');
                    out.push_str(line);
                }
                out.push('\n');
            }
            out.push('\n');
        }
        "ul" => render_list(el, false, 0, out, depth),
        "ol" => render_list(el, true, 0, out, depth),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = el
                .value()
                .name()
                .chars()
                .nth(1)
                .and_then(|c| c.to_digit(10))
                .unwrap_or(2) as usize;
            let t: String = el.text().collect();
            let t = t.trim();
            if !t.is_empty() {
                out.push_str(&"#".repeat(level));
                out.push(' ');
                out.push_str(t);
                out.push_str("\n\n");
            }
        }
        "hr" => out.push_str("---\n\n"),
        "sup" => {
            let t: String = el.text().collect();
            out.push_str(t.trim());
        }
        _ => render_children(el, out, depth),
    }
}

fn render_list(list: ElementRef, ordered: bool, indent: usize, out: &mut String, depth: usize) {
    use scraper::node::Node;
    if depth > MAX_DEPTH {
        out.extend(list.text());
        return;
    }
    let pad = "  ".repeat(indent);
    let mut n = 0;
    for li in list
        .children()
        .filter_map(ElementRef::wrap)
        .filter(|c| c.value().name() == "li")
    {
        n += 1;
        let mut inline = String::new();
        for child in li.children() {
            match child.value() {
                Node::Text(t) => inline.push_str(t.as_ref()),
                Node::Element(e) if e.name() == "ul" || e.name() == "ol" => {}
                Node::Element(_) => {
                    if let Some(c) = ElementRef::wrap(child) {
                        render_node(c, &mut inline, depth + 1);
                    }
                }
                _ => {}
            }
        }
        let marker = if ordered {
            format!("{n}. ")
        } else {
            "- ".to_string()
        };
        out.push_str(&format!("{pad}{marker}{}\n", inline.trim()));

        for child in li.children().filter_map(ElementRef::wrap) {
            match child.value().name() {
                "ul" => render_list(child, false, indent + 1, out, depth + 1),
                "ol" => render_list(child, true, indent + 1, out, depth + 1),
                _ => {}
            }
        }
    }
    if indent == 0 {
        out.push('\n');
    }
}

fn host_of(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    const THREAD: &str = "https://www.reddit.com/r/AskReddit/comments/1xh2sk9/scientists_of_reddit_whats_a_discovery_that/";
    const LINK_THREAD: &str = "https://old.reddit.com/r/technology/comments/1xhjlt8/meta_plotted/";

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("testdata/reddit-feed/{name}")).unwrap()
    }

    const PAGE_THREAD: &str = r#"<html><body><shreddit-post id="t3_abc" permalink="/r/rust/comments/abc/poison/" content-href="https://www.reddit.com/r/rust/comments/abc/poison/" post-title="Mutex poisoning" author="op_user" subreddit-name="rust" score="25" comment-count="2" created-timestamp="2026-11-18T07:43:02+0000"><div slot="text-body"><div class="md"><p>Is poisoning worth it?</p></div></div></shreddit-post>
<shreddit-comment thingid="t1_c1" author="alice" score="5" depth="0" created="2026-11-18T08:00:00+0000"><div id="t1_c1-comment-rtjson-content" slot="comment"><p>Mostly not.</p></div>
<shreddit-comment thingid="t1_c2" author="op_user" depth="1"><div id="t1_c2-comment-rtjson-content" slot="comment"><p>Fair, thanks.</p></div></shreddit-comment></shreddit-comment></body></html>"#;

    #[test]
    fn script_check_is_answered_with_the_doubled_seed() {
        let page = r#"<html><head><script>document.addEventListener("DOMContentLoaded",async function(){var e=document.forms[0],n=(e.onsubmit=function(t){return!0},await(async e=>e+e)("3ca3d93c"));e.elements.namedItem("solution").value=n,e.requestSubmit()},{once:!0});</script></head><body><form hidden method="GET" action="/r/rust/"><input type="hidden" name="solution" /><input type="hidden" name="js_challenge" value="1"/><input type="hidden" name="jsc_token" value="2824be"/><input type="hidden" name="jsc_orig_r" value=""/></form></body></html>"#;
        assert_eq!(
            challenge_answer(page, "https://www.reddit.com/r/rust/").as_deref(),
            Some(
                "https://www.reddit.com/r/rust/?solution=3ca3d93c3ca3d93c&js_challenge=1&jsc_token=2824be&jsc_orig_r="
            )
        );
        assert_eq!(
            challenge_answer(PAGE_THREAD, "https://www.reddit.com/r/rust/"),
            None
        );
    }

    #[test]
    fn script_check_answer_keeps_the_page_query() {
        let page = r#"<html><head><script>(async e=>e+e)("3ca3")</script></head><body><form hidden method="GET" action="/r/rust/top/"><input type="hidden" name="solution" /><input type="hidden" name="jsc_token" value="2824be"/></form></body></html>"#;
        assert_eq!(
            challenge_answer(page, "https://www.reddit.com/r/rust/top/?t=all").as_deref(),
            Some("https://www.reddit.com/r/rust/top/?solution=3ca33ca3&jsc_token=2824be&t=all")
        );
    }

    #[test]
    fn server_rendered_thread_keeps_scores_bodies_and_nesting() {
        let thread = try_extract_thread(
            PAGE_THREAD,
            "https://www.reddit.com/r/rust/comments/abc/poison/",
        )
        .unwrap();
        let post = thread.post.as_ref().unwrap();
        assert_eq!(
            (post.title.as_str(), post.score, post.num_comments),
            ("Mutex poisoning", Some(25), 2)
        );
        assert_eq!(post.body.as_deref(), Some("Is poisoning worth it?"));
        assert!(post.is_self);
        assert_eq!(thread.comments.len(), 2);
        assert_eq!(
            (thread.comments[0].body.as_str(), thread.comments[0].score),
            ("Mostly not.", Some(5))
        );
        assert_eq!(
            (
                thread.comments[1].depth,
                thread.comments[1].is_op,
                thread.comments[1].score
            ),
            (1, true, None)
        );
        assert_eq!(thread.comments[1].body, "Fair, thanks.");

        let listing = try_extract(PAGE_THREAD, "https://www.reddit.com/r/rust/").unwrap();
        assert!(
            listing.content.markdown.contains(
                "## [Mutex poisoning](https://www.reddit.com/r/rust/comments/abc/poison/)"
            ),
            "{}",
            listing.content.markdown
        );
        assert!(listing.content.markdown.contains("25 pts · 2 comments"));
    }

    #[test]
    fn deleted_comment_is_distinct_from_an_unloaded_body() {
        let url = "https://www.reddit.com/r/rust/comments/abc/poison/";
        let html = format!(
            r#"{PAGE_THREAD}<shreddit-comment thingid="t1_gone" is-comment-deleted></shreddit-comment><shreddit-comment thingid="t1_unloaded"></shreddit-comment>"#
        );
        let thread = try_extract_thread(&html, url).unwrap();
        assert_eq!(thread.comments.len(), 3);
        assert_eq!(thread.comments[2].body, "[deleted]");
    }

    #[test]
    fn thread_requires_the_requested_post_and_rejects_empty_feeds() {
        let wrong = "https://www.reddit.com/r/rust/comments/other/";
        assert!(try_extract(PAGE_THREAD, wrong).is_none());
        assert!(try_extract_thread(&fixture("thread-small.atom"), wrong).is_none());
        let slug = "https://old.reddit.com/r/rust/comments/abc.json?sort=new";
        let result = try_extract(PAGE_THREAD, slug).unwrap();
        assert_eq!(
            result.content.links[0].href,
            "https://www.reddit.com/r/rust/comments/abc/poison/"
        );
        assert!(
            try_extract(
                "<feed><title>Not Found</title></feed>",
                "https://www.reddit.com/search/?q=rust"
            )
            .is_none()
        );
        let listing = try_extract(PAGE_THREAD, "https://www.reddit.com/r/rust/").unwrap();
        assert_eq!(listing.content.links[0].href, result.content.links[0].href);
    }

    #[test]
    fn is_reddit_url_recognises_variants() {
        assert!(is_reddit_url(
            "https://www.reddit.com/r/rust/comments/abc/x/"
        ));
        assert!(is_reddit_url(
            "https://old.reddit.com/r/rust/comments/abc/x/"
        ));
        assert!(is_reddit_url("https://reddit.com/r/rust/comments/abc/x/"));
        assert!(!is_reddit_url("https://example.com"));
    }

    #[test]
    fn listing_url_is_not_a_thread() {
        assert!(
            try_extract_thread(
                &fixture("subreddit-new.atom"),
                "https://www.reddit.com/r/technology/new/"
            )
            .is_none()
        );
    }

    #[test]
    fn html_is_not_a_feed() {
        let html = "<html><body><p>You've been blocked by network security.</p></body></html>";
        assert!(try_extract(html, THREAD).is_none());
        assert!(try_extract_thread(html, THREAD).is_none());
    }

    #[test]
    fn multibyte_character_at_the_sniff_boundary_is_not_a_feed() {
        let html = format!("<html>{}é{}", "a".repeat(505), "b".repeat(100));
        assert!(!html.is_char_boundary(512));
        assert!(try_extract(&html, THREAD).is_none());
    }

    #[test]
    fn deeply_nested_markup_renders_without_unbounded_recursion() {
        let depth = 3_000;
        let html = format!(
            r#"<div class="md">{}deep{}{}</div>"#,
            "<blockquote>".repeat(depth),
            "</blockquote>".repeat(depth),
            "<ul><li>x".repeat(depth),
        );
        let md = std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || {
                let html = Html::parse_fragment(&html);
                let el = html
                    .select(&Selector::parse(".md").unwrap())
                    .next()
                    .unwrap();
                md_to_markdown(el)
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(md.contains("deep"));
    }

    #[test]
    fn comment_depth_attribute_is_capped() {
        let html = Html::parse_fragment(
            r#"<shreddit-comment thingid="t1_c1" author="a" depth="99999999"><div id="t1_c1-comment-rtjson-content" slot="comment"><p>hi</p></div></shreddit-comment>"#,
        );
        let el = html
            .select(&Selector::parse("shreddit-comment").unwrap())
            .next()
            .unwrap();
        assert_eq!(comment_from_html(el, "").unwrap().depth, MAX_DEPTH);
    }

    #[test]
    fn md_to_markdown_basic() {
        let html =
            Html::parse_fragment(r#"<div class="md"><p>Hello <strong>world</strong>!</p></div>"#);
        let sel = Selector::parse(".md").unwrap();
        let el = html.select(&sel).next().unwrap();
        let md = md_to_markdown(el);
        assert!(md.contains("**world**"));
        assert!(md.contains("Hello"));
    }

    #[test]
    fn md_to_markdown_blockquote_and_code() {
        let html = Html::parse_fragment(
            r#"<div class="md"><blockquote><p>Quoted</p></blockquote><pre><code>fn main() {}</code></pre></div>"#,
        );
        let sel = Selector::parse(".md").unwrap();
        let el = html.select(&sel).next().unwrap();
        let md = md_to_markdown(el);
        assert!(md.contains("> Quoted"));
        assert!(md.contains("```"));
        assert!(md.contains("fn main()"));
    }

    #[test]
    fn comment_photos_keep_the_full_image_link() {
        let doc = Html::parse_fragment(
            r#"<shreddit-comment thingid="t1_c">
            <div slot="comment" id="t1_c-comment-rtjson-content"><p>Photo</p><figure class="rte-media">
            <a href="https://preview.redd.it/example.jpg?w=100&amp;h=200"><img src="thumb"></a></figure></div>
            </shreddit-comment>"#,
        );
        let c = doc
            .select(&Selector::parse("shreddit-comment").unwrap())
            .next()
            .unwrap();
        assert_eq!(
            comment_from_html(c, "").unwrap().body,
            "Photo\n\n![img](https://preview.redd.it/example.jpg?w=100&h=200)"
        );
    }

    #[test]
    fn md_to_markdown_link_preserves_href() {
        let sel = Selector::parse(".md").unwrap();
        let abs = Html::parse_fragment(
            r#"<div class="md"><p>see <a href="https://example.com/x">this</a></p></div>"#,
        );
        let el = abs.select(&sel).next().unwrap();
        assert!(md_to_markdown(el).contains("[this](https://example.com/x)"));

        let literal = Html::parse_fragment(
            r#"<div class="md">[source](<a href="https://example.com/x">https://example.com/x</a>)</div>"#,
        );
        let el = literal.select(&sel).next().unwrap();
        assert_eq!(md_to_markdown(el), "[source](https://example.com/x)");

        let rel = Html::parse_fragment(
            r#"<div class="md"><p><a href="/r/rust/wiki/faq">faq</a></p></div>"#,
        );
        let el = rel.select(&sel).next().unwrap();
        assert!(md_to_markdown(el).contains("[faq](https://www.reddit.com/r/rust/wiki/faq)"));

        let js = Html::parse_fragment(
            r#"<div class="md"><p><a href="javascript:void(0)">x</a></p></div>"#,
        );
        let el = js.select(&sel).next().unwrap();
        let out = md_to_markdown(el);
        assert!(out.contains('x') && !out.contains("javascript"));
    }

    #[test]
    fn thread_feed_matches_golden_json() {
        let thread = try_extract_thread(&fixture("thread-small.atom"), LINK_THREAD).unwrap();
        let got = serde_json::to_value(&thread).unwrap();
        let want: serde_json::Value = serde_json::from_str(&fixture("thread-small.json")).unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn self_post_thread_has_post_and_every_comment() {
        let t = try_extract_thread(&fixture("thread-busy.atom"), THREAD).unwrap();
        let p = t.post.as_ref().unwrap();
        assert_eq!(p.id.as_deref(), Some("1xh2sk9"));
        assert_eq!(p.author, "user1");
        assert_eq!(p.subreddit.as_deref(), Some("AskReddit"));
        assert!(p.title.starts_with("Scientists of Reddit"));
        assert!(p.is_self);
        assert_eq!(p.url, None);
        assert_eq!(p.score, None);
        assert_eq!(p.created_utc.as_deref(), Some("2026-10-27T19:51:01+00:00"));
        assert_eq!(t.comments.len(), 29);
        assert_eq!(p.num_comments, 29);
        assert_eq!(t.comments[0].id.as_deref(), Some("19rr19znbxl5v"));
        assert!(t.comments[0].body.contains("cystic fibrosis"));
        assert!(t.comments[0].created_utc.is_some());
        assert!(
            t.comments
                .iter()
                .all(|c| !c.body.is_empty() && c.score.is_none())
        );
        assert_eq!(t.source_url, THREAD);
    }

    #[test]
    fn comment_scores_come_from_the_comment_tree() {
        let url = "https://www.reddit.com/r/rust/comments/1x9w6by/hey_rustaceans_got_an_easy_question_ask_here/";
        let mut t = try_extract_thread(&fixture("thread-scored.atom"), url).unwrap();
        apply_comment_scores(&mut t, &fixture("thread-scored-comments.html"));
        let scores: Vec<_> = t
            .comments
            .iter()
            .map(|c| (c.id.as_deref().unwrap(), c.score))
            .collect();
        assert_eq!(
            scores,
            [
                ("19rnkcav91gmd", Some(2)),
                ("19rjjnurcui5d", Some(2)),
                ("19reyh3zxamw5", Some(3)),
                ("phosst6", Some(1)),
                ("php29hk", Some(1)),
                ("phq9ijv", Some(5)),
                ("phqbljf", None),
            ]
        );
        assert_eq!(t.post.unwrap().score, None);
    }

    #[test]
    fn comment_scores_ignore_html_without_comments() {
        let url = "https://www.reddit.com/r/rust/comments/1x9w6by/x/";
        let mut t = try_extract_thread(&fixture("thread-scored.atom"), url).unwrap();
        apply_comment_scores(&mut t, "<html><title>Reddit</title></html>");
        assert!(t.comments.iter().all(|c| c.score.is_none()));
    }

    #[test]
    fn thread_markdown_is_clean() {
        let result = try_extract(&fixture("thread-busy.atom"), THREAD).unwrap();
        let md = &result.content.markdown;
        assert!(md.starts_with("# Scientists of Reddit"));
        assert!(md.contains("**u/user1** · r/AskReddit · 29 comments"));
        assert!(md.contains("## Comments"));
        assert!(!md.contains("submitted by"));
        assert!(!md.contains("score hidden"));
        assert!(md.lines().all(|l| !l.starts_with(' ')));
        assert_eq!(result.metadata.url.as_deref(), Some(THREAD));
        assert_eq!(result.metadata.site_name.as_deref(), Some("AskReddit"));
        assert!(result.metadata.word_count > 500);
    }

    #[test]
    fn subreddit_listing_renders_every_post() {
        let url = "https://www.reddit.com/r/technology/new/";
        let result = try_extract(&fixture("subreddit-new.atom"), url).unwrap();
        let md = &result.content.markdown;
        assert!(md.starts_with("# newest submissions : technology"));
        assert_eq!(md.matches("\n## [").count(), 6);
        assert!(md.contains("## [Meta plotted to discredit critic Jonathan Haidt...](https://www.reddit.com/r/technology/comments/1xhjlt8/meta_plotted_to_discredit_critic_jonathan_haidt/)"));
        assert!(md.contains("**u/user1** · r/technology · 2026-10-28T09:42:31+00:00"));
        assert!(md.contains("[Link](https://pluang.com/"));
        assert_eq!(result.metadata.url.as_deref(), Some(url));
    }

    #[test]
    fn search_listing_keeps_subreddits_and_posts() {
        let url = "https://www.reddit.com/search/?q=openai&sort=new";
        let md = try_extract(&fixture("search-new.atom"), url)
            .unwrap()
            .content
            .markdown;
        assert!(md.contains("## [OpenAI](https://www.reddit.com/r/OpenAI/)"));
        assert!(md.contains("n8n has released version 3.0.0 Beta"));
        assert_eq!(md.matches("\n## [").count(), 6);
    }
}
