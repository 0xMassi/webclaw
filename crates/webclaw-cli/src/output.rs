//! Output formatting, frontmatter, chunking, citations, and filesystem writes.

use std::path::{Path, PathBuf};

use webclaw_core::{
    ContentDiff, ExtractionResult, Metadata, is_consent_wall, to_citations_after, to_llm_text,
};
use webclaw_fetch::{BatchExtractResult, CrawlResult, PageResult, SitemapEntry};

use crate::args::{Cli, OutputFormat};

/// Unwrap a `serde_json` serialization result, exiting cleanly on failure
/// instead of panicking with `.expect(...)`.
pub(crate) fn unwrap_json(res: Result<String, serde_json::Error>) -> String {
    res.unwrap_or_else(|e| {
        eprintln!("error: JSON serialization failed: {e}");
        crate::exit(1)
    })
}

macro_rules! to_json {
    ($v:expr) => {
        crate::output::unwrap_json(serde_json::to_string($v))
    };
}

macro_rules! to_json_pretty {
    ($v:expr) => {
        crate::output::unwrap_json(serde_json::to_string_pretty($v))
    };
}

pub(crate) use to_json;
pub(crate) use to_json_pretty;

/// Known anti-bot challenge page titles (case-insensitive prefix match).
pub(crate) const ANTIBOT_TITLES: &[&str] = &[
    "just a moment",
    "attention required",
    "access denied",
    "checking your browser",
    "please wait",
    "one more step",
    "verify you are human",
    "bot verification",
    "security check",
    "ddos protection",
];

/// Detect why a page returned empty or near-empty content.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EmptyReason {
    /// Anti-bot challenge page (Cloudflare, Akamai, etc.)
    Antibot,
    /// GDPR/cookie consent redirect.
    ConsentWall,
    /// JS-only SPA that returns an empty shell without a browser
    JsRequired,
    /// Page has content.
    None,
}

pub(crate) fn detect_empty(result: &ExtractionResult) -> EmptyReason {
    if is_consent_wall(result) {
        return EmptyReason::ConsentWall;
    }

    if result.metadata.word_count > 50 || !result.content.markdown.is_empty() {
        return EmptyReason::None;
    }

    if let Some(ref title) = result.metadata.title {
        let lower = title.to_lowercase();
        if ANTIBOT_TITLES.iter().any(|t| lower.starts_with(t)) {
            return EmptyReason::Antibot;
        }
    }

    if result.metadata.word_count == 0 && result.content.links.is_empty() {
        return EmptyReason::JsRequired;
    }

    EmptyReason::None
}

pub(crate) fn warn_empty(url: &str, reason: &EmptyReason) {
    match reason {
        EmptyReason::Antibot => eprintln!(
            "\x1b[33mwarning:\x1b[0m Anti-bot protection detected on {url}\n\
             This site requires CAPTCHA solving or browser rendering.\n\
             For a Cloudflare challenge, try --solve (needs a `browser` build).\n\
             Use the webclaw Cloud API for automatic bypass: https://webclaw.io/pricing"
        ),
        EmptyReason::ConsentWall => eprintln!(
            "\x1b[33mwarning:\x1b[0m GDPR/cookie consent wall detected on {url}\n\
             The site redirected to a consent page and returned no usable content.\n\
             Try a different region via --proxy, or pass a pre-accepted consent cookie\n\
             via --cookie / --cookie-file."
        ),
        EmptyReason::JsRequired => eprintln!(
            "\x1b[33mwarning:\x1b[0m No content extracted from {url}\n\
             This site requires JavaScript rendering (SPA).\n\
             Use the webclaw Cloud API for JS rendering: https://webclaw.io/pricing"
        ),
        EmptyReason::None => {}
    }
}

/// Derive a filename from a URL for `--output-dir`.
///
/// Strips the scheme/host, maps the path to a filesystem path, and appends
/// an extension matching the output format.
pub(crate) fn url_to_filename(raw_url: &str, format: &OutputFormat) -> String {
    let ext = match format {
        OutputFormat::Markdown | OutputFormat::Llm => "md",
        OutputFormat::Json | OutputFormat::Jsonl => "json",
        OutputFormat::Text => "txt",
        OutputFormat::Html => "html",
    };

    let parsed = url::Url::parse(raw_url);
    let (host, path, query) = match &parsed {
        Ok(u) => (
            u.host_str().unwrap_or("unknown").to_string(),
            u.path().to_string(),
            u.query().map(String::from),
        ),
        Err(_) => (String::new(), String::new(), None),
    };

    // Drop empty / "." / ".." path segments so a URL path like
    // `/../../etc/passwd` can't climb out of the output directory.
    let cleaned_path: String = path
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .collect::<Vec<_>>()
        .join("/");

    let mut stem = cleaned_path;
    if stem.is_empty() {
        // Use hostname for root URLs to avoid collisions in batch mode
        let clean_host = host.strip_prefix("www.").unwrap_or(&host);
        stem = format!("{}/index", clean_host.replace('.', "_"));
    }

    // Append query params so /p?id=123 doesn't collide with /p?id=456
    if let Some(q) = query {
        stem = format!("{stem}_{q}");
    }

    // Sanitize: keep alphanumeric, dash, underscore, dot, slash
    let sanitized: String = stem
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '/') {
                c
            } else {
                '_'
            }
        })
        .collect();

    format!("{sanitized}.{ext}")
}

/// Reject a caller-supplied (CSV `url,filename`) name that could escape the
/// output directory: absolute paths, drive prefixes, root, or any `..`
/// component. Returns the validated relative path on success.
pub(crate) fn safe_relative_filename(filename: &str) -> Result<PathBuf, String> {
    let candidate = Path::new(filename);
    use std::path::Component;
    for comp in candidate.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!("refusing path with '..' component: {filename}"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("refusing absolute output path: {filename}"));
            }
        }
    }
    if candidate.as_os_str().is_empty() {
        return Err("empty output filename".to_string());
    }
    Ok(candidate.to_path_buf())
}

pub(crate) fn write_to_file(dir: &Path, filename: &str, content: &str) -> Result<(), String> {
    let rel = safe_relative_filename(filename)?;
    let dest = dir.join(&rel);

    std::fs::create_dir_all(dir)
        .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
    let base = dir
        .canonicalize()
        .map_err(|e| format!("failed to resolve output dir {}: {e}", dir.display()))?;

    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        let canon_parent = parent
            .canonicalize()
            .map_err(|e| format!("failed to resolve {}: {e}", parent.display()))?;
        if !canon_parent.starts_with(&base) {
            return Err(format!(
                "refusing to write outside output dir: {}",
                dest.display()
            ));
        }
    }

    write_whole(&dest, content).map_err(|e| format!("failed to write {}: {e}", dest.display()))?;
    report_saved(&dest, content);
    Ok(())
}

fn write_whole(dest: &Path, content: &str) -> std::io::Result<()> {
    let target = dest.canonicalize().unwrap_or_else(|_| dest.to_path_buf());
    let replaced = match std::fs::OpenOptions::new().write(true).open(&target) {
        Ok(file) => Some(file.metadata()?.permissions()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let part = target.with_file_name(format!(".webclaw-{}.part", std::process::id()));
    let written = std::fs::write(&part, content)
        .and_then(|()| replaced.map_or(Ok(()), |p| std::fs::set_permissions(&part, p)))
        .and_then(|()| std::fs::rename(&part, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    written
}

pub(crate) fn report_saved(dest: &Path, content: &str) {
    let word_count = content.split_whitespace().count();
    eprintln!("Saved: {} ({word_count} words)", dest.display());
}

/// Get raw HTML from an extraction result, falling back to markdown if unavailable.
pub(crate) fn raw_html_or_markdown(result: &ExtractionResult) -> &str {
    result
        .content
        .raw_html
        .as_deref()
        .unwrap_or(&result.content.markdown)
}

/// Format an `ExtractionResult` into a string for the given output format.
pub(crate) fn format_output(
    result: &ExtractionResult,
    format: &OutputFormat,
    show_metadata: bool,
) -> String {
    match format {
        OutputFormat::Markdown => {
            let mut out = String::new();
            if show_metadata {
                out.push_str(&format_frontmatter(&result.metadata));
            }
            out.push_str(&result.content.markdown);
            if !result.structured_data.is_empty() {
                out.push_str("\n\n## Structured Data\n\n```json\n");
                out.push_str(
                    &serde_json::to_string_pretty(&result.structured_data).unwrap_or_default(),
                );
                out.push_str("\n```");
            }
            out
        }
        OutputFormat::Json => to_json_pretty!(result),
        OutputFormat::Jsonl => format!("{}\n", to_json!(result)),
        OutputFormat::Text => result.content.plain_text.clone(),
        OutputFormat::Llm => to_llm_text(result, result.metadata.url.as_deref()),
        OutputFormat::Html => raw_html_or_markdown(result).to_string(),
    }
}

pub(crate) fn format_frontmatter(meta: &Metadata) -> String {
    let mut lines = vec!["---".to_string()];

    if let Some(title) = &meta.title {
        lines.push(format!("title: \"{title}\""));
    }
    if let Some(author) = &meta.author {
        lines.push(format!("author: \"{author}\""));
    }
    if let Some(date) = &meta.published_date {
        lines.push(format!("date: \"{date}\""));
    }
    if let Some(url) = &meta.url {
        lines.push(format!("source: \"{url}\""));
    }
    if meta.word_count > 0 {
        lines.push(format!("word_count: {}", meta.word_count));
    }

    lines.push("---".to_string());
    lines.push(String::new()); // blank line after frontmatter
    lines.join("\n")
}

pub(crate) fn with_js_results(
    result: &ExtractionResult,
    js_results: &[serde_json::Value],
    pretty: bool,
) -> String {
    let mut value = serde_json::to_value(result).unwrap_or_default();
    value["js_results"] = serde_json::Value::from(js_results.to_vec());
    if pretty {
        serde_json::to_string_pretty(&value).unwrap_or_default()
    } else {
        value.to_string()
    }
}

pub(crate) fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch.is_control() && !matches!(ch, '\n' | '\r' | '\t') {
            continue;
        }
        out.push(ch);
    }
    out
}

pub(crate) fn print_output(result: &ExtractionResult, format: &OutputFormat, show_metadata: bool) {
    match format {
        OutputFormat::Jsonl => {
            println!("{}", to_json!(result));
        }
        OutputFormat::Markdown => {
            if show_metadata {
                print!(
                    "{}",
                    sanitize_terminal_text(&format_frontmatter(&result.metadata))
                );
            }
            println!("{}", sanitize_terminal_text(&result.content.markdown));
            if !result.structured_data.is_empty() {
                println!(
                    "\n## Structured Data\n\n```json\n{}\n```",
                    sanitize_terminal_text(
                        &serde_json::to_string_pretty(&result.structured_data).unwrap_or_default()
                    )
                );
            }
        }
        OutputFormat::Json => {
            println!("{}", to_json_pretty!(result));
        }
        OutputFormat::Text => {
            println!("{}", sanitize_terminal_text(&result.content.plain_text));
        }
        OutputFormat::Llm => {
            println!(
                "{}",
                sanitize_terminal_text(&to_llm_text(result, result.metadata.url.as_deref()))
            );
        }
        OutputFormat::Html => {
            println!("{}", sanitize_terminal_text(raw_html_or_markdown(result)));
        }
    }
}

pub(crate) fn chunk_sizes(cli: &Cli) -> Option<(u32, u32)> {
    cli.chunk.map(|size| (size, cli.chunk_overlap))
}

pub(crate) fn check_markdown_flags(cli: &Cli) -> Result<(), String> {
    let markdown_less = matches!(
        cli.format,
        OutputFormat::Text | OutputFormat::Llm | OutputFormat::Html
    );
    if cli.chunk.is_some() && markdown_less {
        return Err(
            "--chunk prints markdown chunks as JSON lines, or one JSON array with -f json".into(),
        );
    }
    if cli.citations && markdown_less {
        return Err("--citations rewrites markdown: use -f markdown, json or jsonl".into());
    }
    Ok(())
}

pub(crate) fn cite_pages<'a>(
    pages: impl IntoIterator<Item = &'a mut ExtractionResult>,
    together: bool,
) {
    let mut last = 0;
    for page in pages {
        let (markdown, high) =
            to_citations_after(&page.content.markdown, page.metadata.url.as_deref(), last);
        page.content.markdown = markdown;
        if together {
            last = high;
        }
    }
}

pub(crate) fn printed_together(cli: &Cli) -> bool {
    matches!(cli.format, OutputFormat::Markdown) && cli.output_dir.is_none()
}

pub(crate) fn chunk_page(
    markdown: &str,
    url: Option<&str>,
    (size, overlap): (u32, u32),
) -> Vec<webclaw_core::Chunk> {
    let mut chunks = webclaw_core::chunk(markdown, size as usize, overlap as usize);
    for chunk in &mut chunks {
        chunk.url = url.map(String::from);
    }
    chunks
}

pub(crate) fn print_chunks(chunks: &[webclaw_core::Chunk], format: &OutputFormat) {
    if matches!(format, OutputFormat::Json) {
        println!("{}", to_json_pretty!(chunks));
        return;
    }
    for chunk in chunks {
        println!("{}", to_json!(chunk));
    }
}

pub(crate) fn cloud_text<'a>(
    resp: &'a serde_json::Value,
    field: &str,
    legacy: &str,
) -> Option<&'a str> {
    resp.get(field)
        .and_then(|v| v.as_str())
        .or_else(|| resp.get("content")?.get(legacy)?.as_str())
}

/// Print cloud API response in the requested format.
pub(crate) fn print_cloud_output(resp: &serde_json::Value, format: &OutputFormat) {
    match format {
        OutputFormat::Jsonl => println!("{resp}"),
        OutputFormat::Json => {
            println!("{}", to_json_pretty!(resp));
        }
        OutputFormat::Markdown => {
            // Cloud response has content.markdown
            if let Some(md) = resp
                .get("content")
                .and_then(|c| c.get("markdown"))
                .and_then(|m| m.as_str())
            {
                println!("{md}");
            } else if let Some(md) = resp.get("markdown").and_then(|m| m.as_str()) {
                println!("{md}");
            } else {
                println!("{}", to_json_pretty!(resp));
            }
        }
        OutputFormat::Text => {
            if let Some(txt) = cloud_text(resp, "text", "plain_text") {
                println!("{txt}");
            } else {
                // Fallback to markdown or raw JSON
                print_cloud_output(resp, &OutputFormat::Markdown);
            }
        }
        OutputFormat::Llm => {
            if let Some(llm) = cloud_text(resp, "llm", "llm_text") {
                println!("{llm}");
            } else {
                print_cloud_output(resp, &OutputFormat::Markdown);
            }
        }
        OutputFormat::Html => {
            if let Some(html) = cloud_text(resp, "rawHtml", "raw_html") {
                println!("{html}");
            } else {
                print_cloud_output(resp, &OutputFormat::Markdown);
            }
        }
    }
}

pub(crate) fn print_diff_output(diff: &ContentDiff, format: &OutputFormat) {
    match format {
        OutputFormat::Jsonl => {
            println!("{}", to_json!(diff));
        }
        OutputFormat::Json => {
            println!("{}", to_json_pretty!(diff));
        }
        // For markdown/text/llm, show a human-readable summary
        _ => {
            println!("Status: {:?}", diff.status);
            println!("Word count delta: {:+}", diff.word_count_delta);

            if !diff.metadata_changes.is_empty() {
                println!("\nMetadata changes:");
                for change in &diff.metadata_changes {
                    println!(
                        "  {}: {} -> {}",
                        change.field,
                        change.old.as_deref().unwrap_or("(none)"),
                        change.new.as_deref().unwrap_or("(none)"),
                    );
                }
            }

            if !diff.links_added.is_empty() {
                println!("\nLinks added:");
                for link in &diff.links_added {
                    println!("  + {} ({})", link.href, link.text);
                }
            }

            if !diff.links_removed.is_empty() {
                println!("\nLinks removed:");
                for link in &diff.links_removed {
                    println!("  - {} ({})", link.href, link.text);
                }
            }

            if let Some(ref text_diff) = diff.text_diff {
                println!("\n{text_diff}");
            }
        }
    }
}

pub(crate) fn print_crawl_output(result: &CrawlResult, format: &OutputFormat, show_metadata: bool) {
    match format {
        OutputFormat::Jsonl => {
            for page in &result.pages {
                println!("{}", to_json!(page));
            }
        }
        OutputFormat::Json => {
            println!("{}", to_json_pretty!(result));
        }
        OutputFormat::Markdown => {
            for page in &result.pages {
                let Some(ref extraction) = page.extraction else {
                    continue;
                };
                println!("---");
                println!("# Page: {}\n", page.url);
                if show_metadata {
                    print!("{}", format_frontmatter(&extraction.metadata));
                }
                println!("{}", extraction.content.markdown);
                println!();
            }
        }
        OutputFormat::Text => {
            for page in &result.pages {
                let Some(ref extraction) = page.extraction else {
                    continue;
                };
                println!("---");
                println!("# Page: {}\n", page.url);
                println!("{}", extraction.content.plain_text);
                println!();
            }
        }
        OutputFormat::Llm => {
            for page in &result.pages {
                let Some(ref extraction) = page.extraction else {
                    continue;
                };
                println!("---");
                println!("{}", to_llm_text(extraction, Some(page.url.as_str())));
                println!();
            }
        }
        OutputFormat::Html => {
            for page in &result.pages {
                let Some(ref extraction) = page.extraction else {
                    continue;
                };
                println!("---");
                println!("<!-- Page: {} -->\n", page.url);
                println!("{}", raw_html_or_markdown(extraction));
                println!();
            }
        }
    }
}

pub(crate) fn print_batch_output(
    results: &[BatchExtractResult],
    format: &OutputFormat,
    show_metadata: bool,
) {
    match format {
        OutputFormat::Jsonl => {
            for r in results {
                let line = match &r.result {
                    Ok(extraction) => serde_json::json!({ "url": r.url, "result": extraction }),
                    Err(e) => serde_json::json!({ "url": r.url, "error": e.to_string() }),
                };
                println!("{line}");
            }
        }
        OutputFormat::Json => {
            // Build a JSON array of {url, result?, error?} objects
            let entries: Vec<serde_json::Value> = results
                .iter()
                .map(|r| match &r.result {
                    Ok(extraction) => serde_json::json!({
                        "url": r.url,
                        "result": extraction,
                    }),
                    Err(e) => serde_json::json!({
                        "url": r.url,
                        "error": e.to_string(),
                    }),
                })
                .collect();
            println!("{}", to_json_pretty!(&entries));
        }
        OutputFormat::Markdown => {
            for r in results {
                match &r.result {
                    Ok(extraction) => {
                        println!("---");
                        println!("# {}\n", r.url);
                        if show_metadata {
                            print!("{}", format_frontmatter(&extraction.metadata));
                        }
                        println!("{}", extraction.content.markdown);
                        println!();
                    }
                    Err(e) => {
                        eprintln!("error: {} -- {}", r.url, e);
                    }
                }
            }
        }
        OutputFormat::Text => {
            for r in results {
                match &r.result {
                    Ok(extraction) => {
                        println!("---");
                        println!("# {}\n", r.url);
                        println!("{}", extraction.content.plain_text);
                        println!();
                    }
                    Err(e) => {
                        eprintln!("error: {} -- {}", r.url, e);
                    }
                }
            }
        }
        OutputFormat::Llm => {
            for r in results {
                match &r.result {
                    Ok(extraction) => {
                        println!("---");
                        println!("{}", to_llm_text(extraction, Some(r.url.as_str())));
                        println!();
                    }
                    Err(e) => {
                        eprintln!("error: {} -- {}", r.url, e);
                    }
                }
            }
        }
        OutputFormat::Html => {
            for r in results {
                match &r.result {
                    Ok(extraction) => {
                        println!("---");
                        println!("<!-- {} -->\n", r.url);
                        println!("{}", raw_html_or_markdown(extraction));
                        println!();
                    }
                    Err(e) => {
                        eprintln!("error: {} -- {}", r.url, e);
                    }
                }
            }
        }
    }
}

pub(crate) fn print_map_output(entries: &[SitemapEntry], format: &OutputFormat) {
    match format {
        OutputFormat::Jsonl => {
            for entry in entries {
                println!("{}", to_json!(entry));
            }
        }
        OutputFormat::Json => {
            println!("{}", to_json_pretty!(entries));
        }
        _ => {
            for entry in entries {
                println!("{}", entry.url);
            }
        }
    }
}

/// Format a streaming progress line for a completed page.
pub(crate) fn format_progress(page: &PageResult, index: usize, max_pages: Option<usize>) -> String {
    let status = if page.error.is_some() { "ERR" } else { "OK " };
    let timing = format!("{}ms", page.elapsed.as_millis());
    let detail = if let Some(ref extraction) = page.extraction {
        format!(", {} words", extraction.metadata.word_count)
    } else if let Some(ref err) = page.error {
        format!(" ({err})")
    } else {
        String::new()
    };
    // Uncapped crawls have no denominator to show, so print a running count.
    let of = max_pages.map_or(String::new(), |m| format!("/{m}"));
    format!("[{index}{of}] {status} {} ({timing}{detail})", page.url)
}

pub(crate) fn report_page_problems(page: &PageResult) {
    if let Some(ref err) = page.error {
        eprintln!("error: {} -- {}", page.url, err);
    } else if let Some(ref extraction) = page.extraction {
        let reason = detect_empty(extraction);
        if !matches!(reason, EmptyReason::None) {
            warn_empty(&page.url, &reason);
        }
    }
}

#[cfg(test)]
mod security_tests {
    use super::sanitize_terminal_text;

    #[test]
    fn sanitize_terminal_text_strips_ansi_and_osc_sequences() {
        let payload =
            "Hello \x1b[31mred\x1b[0m \x1b]52;c;ZWFzdGVy\x07\x1b]0;title\x1b\\world\n\t\x07ok";
        assert_eq!(sanitize_terminal_text(payload), "Hello red world\n\tok");
    }
}
