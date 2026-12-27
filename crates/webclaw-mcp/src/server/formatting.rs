//! MCP response formatting: markdown/LLM/JSON/HTML output, citations, chunking, and focus.

use serde_json::json;
use webclaw_fetch::cloud::SmartFetchResult;

pub(super) fn citations(
    on: Option<bool>,
    format: &str,
    chunk: bool,
    tool: &str,
) -> Result<bool, String> {
    let on = on.unwrap_or(false);
    if on && (chunk || matches!(format, "llm" | "text" | "raw_html")) {
        let takes = match tool {
            "scrape" => "the markdown or json format, without chunk",
            "crawl" => "the markdown format, without chunk",
            _ => "the markdown format",
        };
        return Err(format!(
            "citations rewrites the markdown, so {tool} takes it with {takes}"
        ));
    }
    Ok(on)
}

pub(super) async fn cited<T>(mut extraction: T) -> Result<T, String>
where
    T: std::borrow::BorrowMut<webclaw_core::ExtractionResult> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let page = extraction.borrow_mut();
        page.content.markdown =
            webclaw_core::to_citations(&page.content.markdown, page.metadata.url.as_deref());
        extraction
    })
    .await
    .map_err(|e| e.to_string())
}

pub(super) fn fetched_key(format: &str) -> &str {
    if format == "raw_html" {
        "rawHtml"
    } else {
        format
    }
}

pub(super) fn format_page(
    extraction: webclaw_core::ExtractionResult,
    format: &str,
    url: &str,
) -> String {
    match format {
        "llm" => webclaw_core::to_llm_text(&extraction, Some(url)),
        "text" => extraction.content.plain_text,
        "json" => serde_json::to_string_pretty(&extraction).unwrap_or_default(),
        "raw_html" => extraction.content.raw_html.unwrap_or_default(),
        _ => extraction.content.markdown,
    }
}

pub(super) async fn scraped(
    result: SmartFetchResult,
    url: &str,
    query: Option<&str>,
    format: &str,
    sizes: Option<(usize, usize)>,
    cite_links: bool,
) -> Result<String, String> {
    match result {
        SmartFetchResult::Local(mut extraction) | SmartFetchResult::Unrendered(mut extraction) => {
            if let Some(query) = query {
                webclaw_core::focus_extraction(&mut extraction, query);
            }
            if cite_links {
                extraction = cited(extraction).await?;
            }
            if let Some((size, overlap)) = sizes {
                let (url, markdown) = (url.to_string(), extraction.content.markdown);
                return tokio::task::spawn_blocking(move || {
                    chunks_json(&[(&url, &markdown)], size, overlap)
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            Ok(format_page(*extraction, format, url))
        }
        SmartFetchResult::Cloud(mut resp) => {
            if let Some(query) = query {
                webclaw_fetch::cloud::focus_cloud_response(&mut resp, query);
            }
            if cite_links {
                let url = url.to_string();
                resp = tokio::task::spawn_blocking(move || {
                    webclaw_fetch::cloud::cite_cloud_response(&mut resp, Some(&url));
                    resp
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            if let Some((size, overlap)) = sizes {
                let markdown = resp
                    .get("markdown")
                    .or_else(|| resp.get("content")?.get("markdown"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let url = url.to_string();
                return tokio::task::spawn_blocking(move || {
                    chunks_json(&[(&url, &markdown)], size, overlap)
                })
                .await
                .map_err(|e| e.to_string())?;
            }
            let content = resp
                .get(fetched_key(format))
                .or_else(|| resp.get("markdown"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if content.is_empty() {
                return Ok(serde_json::to_string_pretty(&resp).unwrap_or_default());
            }
            Ok(match js_results(&resp) {
                Some(results) => format!("{content}\n\njs_results:\n```json\n{results}\n```"),
                None => content.to_string(),
            })
        }
    }
}

pub(crate) fn js_results(resp: &serde_json::Value) -> Option<String> {
    resp.get("js_results")
        .and_then(|v| v.as_array())
        .filter(|r| !r.is_empty())
        .map(|r| serde_json::to_string_pretty(r).unwrap_or_default())
}

pub(super) fn chunk_sizes(
    chunk: Option<usize>,
    overlap: Option<usize>,
) -> Result<Option<(usize, usize)>, String> {
    match (chunk, overlap) {
        (None, Some(_)) => Err("chunk_overlap works with chunk".into()),
        (Some(0), _) => Err("chunk must be at least 1 token".into()),
        (size, overlap) => Ok(size.map(|s| (s, overlap.unwrap_or(0)))),
    }
}

pub(super) fn page_chunks(
    pages: &[(&str, &str)],
    size: usize,
    overlap: usize,
) -> Vec<webclaw_core::Chunk> {
    pages
        .iter()
        .flat_map(|(url, markdown)| {
            webclaw_core::chunk(markdown, size, overlap)
                .into_iter()
                .map(|mut c| {
                    c.url = Some(url.to_string());
                    c
                })
        })
        .collect()
}

pub(super) fn chunks_json(
    pages: &[(&str, &str)],
    size: usize,
    overlap: usize,
) -> Result<String, String> {
    serde_json::to_string_pretty(&page_chunks(pages, size, overlap)).map_err(|e| e.to_string())
}

pub(super) fn crawl_chunks_json(
    result: &webclaw_fetch::CrawlResult,
    size: usize,
    overlap: usize,
) -> Result<String, String> {
    let pages: Vec<(&str, &str)> = result
        .pages
        .iter()
        .filter_map(|p| {
            Some((
                p.url.as_str(),
                p.extraction.as_ref()?.content.markdown.as_str(),
            ))
        })
        .collect();
    let failed: Vec<serde_json::Value> = result
        .pages
        .iter()
        .filter_map(|p| Some(json!({ "url": p.url, "error": p.error.as_ref()? })))
        .collect();
    serde_json::to_string_pretty(&json!({
        "total": result.total,
        "ok": result.ok,
        "errors": result.errors,
        "skipped_by_robots": result.skipped_by_robots,
        "failed": failed,
        "chunks": page_chunks(&pages, size, overlap),
    }))
    .map_err(|e| e.to_string())
}
