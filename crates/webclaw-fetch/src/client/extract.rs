//! Page extraction, binary/PDF/document/JSON/plain-text sniffing, and result adapters.

use webclaw_pdf::PdfMode;

use super::FetchResult;
use crate::error::FetchError;

pub(super) fn extract_result(
    fetched: &FetchResult,
    options: &webclaw_core::ExtractionOptions,
    pdf_mode: PdfMode,
) -> Result<webclaw_core::ExtractionResult, FetchError> {
    FetchError::check_status(fetched.status)?;
    if fetched.document_bytes.is_some() {
        return extract_fetched(fetched, options, pdf_mode);
    }
    if crate::linkedin::is_linkedin_post(&fetched.url)
        && let Some(result) = crate::linkedin::extract_linkedin_post(&fetched.html, &fetched.url)
    {
        return Ok(result);
    }
    let extraction = extract_fetched(fetched, options, pdf_mode)?;
    if let Some(issue) = webclaw_core::quality::content_issue(&extraction)
        && (issue != webclaw_core::quality::ContentIssue::Empty
            || !webclaw_core::quality::allows_empty_content(&fetched.html, options))
    {
        return Err(issue.into());
    }
    Ok(extraction)
}

pub(super) fn extract_fetched(
    fetched: &FetchResult,
    options: &webclaw_core::ExtractionOptions,
    pdf_mode: PdfMode,
) -> Result<webclaw_core::ExtractionResult, FetchError> {
    if let Some(bytes) = &fetched.document_bytes {
        if is_pdf_content_type(&fetched.headers) || bytes.starts_with(b"%PDF-") {
            let pdf = webclaw_pdf::extract_pdf(bytes, pdf_mode)?;
            return Ok(pdf_to_extraction_result(&pdf, &fetched.url));
        }
        if let Some(kind) =
            crate::document::is_document_content_type(&fetched.headers, &fetched.url)
        {
            let mut result = crate::document::extract_document(bytes, kind)?;
            result.metadata.url = Some(fetched.url.clone());
            return Ok(result);
        }
    }
    if !fetched.html.is_empty() {
        reject_unextractable_binary(&fetched.headers, &fetched.url, fetched.html.as_bytes())?;
    }
    if let Some(json) = json_body(&fetched.headers, &fetched.html) {
        if options
            .cancel
            .as_ref()
            .is_some_and(webclaw_core::CancelToken::is_cancelled)
        {
            return Err(webclaw_core::ExtractError::Cancelled.into());
        }
        return Ok(text_extraction_result(
            format!("```json\n{json}\n```"),
            json,
            &fetched.url,
        ));
    }
    if is_plain_text(&fetched.headers, &fetched.html) {
        return Ok(text_extraction_result(
            fetched.html.clone(),
            fetched.html.clone(),
            &fetched.url,
        ));
    }
    Ok(webclaw_core::extract_with_options(
        &fetched.html,
        Some(&fetched.url),
        options,
    )?)
}

pub(super) fn is_plain_text(headers: &http::HeaderMap, body: &str) -> bool {
    let plain = headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/plain"));
    if !plain {
        return false;
    }
    let trimmed = body.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    let bytes = trimmed.as_bytes();
    let starts_html = bytes
        .get(..14)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"<!doctype html"))
        || bytes
            .get(..5)
            .is_some_and(|b| b.eq_ignore_ascii_case(b"<html"));
    !starts_html
}

pub(super) fn json_body(headers: &http::HeaderMap, body: &str) -> Option<String> {
    let mime = headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .and_then(|ct| ct.split(';').next())?
        .trim()
        .to_ascii_lowercase();
    if mime != "application/json" && !mime.ends_with("+json") {
        return None;
    }
    let body = body.trim();
    serde_json::from_str::<serde::de::IgnoredAny>(body).ok()?;
    Some(body.to_string())
}

pub(super) const SNIFF_BYTES: usize = 1024;

pub(super) fn reject_unextractable_binary(
    headers: &http::HeaderMap,
    url: &str,
    head: &[u8],
) -> Result<(), FetchError> {
    if !is_unextractable_binary(headers, url, head) {
        return Ok(());
    }
    let mime = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or("unknown type");
    Err(FetchError::Binary(mime.to_string()))
}

pub(super) fn is_unextractable_binary(headers: &http::HeaderMap, url: &str, head: &[u8]) -> bool {
    if is_pdf_content_type(headers)
        || head.starts_with(b"%PDF-")
        || crate::document::is_document_content_type(headers, url).is_some()
    {
        return false;
    }
    let mime = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.starts_with("text/") || ["html", "xml", "json"].iter().any(|t| mime.ends_with(t)) {
        return false;
    }
    if ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|p| mime.starts_with(p))
    {
        return true;
    }
    head.iter().take(SNIFF_BYTES).any(|&b| b == 0)
}

pub(super) fn is_pdf_content_type(headers: &http::HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .map(|ct| {
            let mime = ct.split(';').next().unwrap_or("").trim();
            mime.eq_ignore_ascii_case("application/pdf")
        })
        .unwrap_or(false)
}

/// Convert a webclaw-pdf PdfResult into a webclaw-core ExtractionResult.
pub(super) fn pdf_to_extraction_result(
    pdf: &webclaw_pdf::PdfResult,
    url: &str,
) -> webclaw_core::ExtractionResult {
    let mut result = text_extraction_result(webclaw_pdf::to_markdown(pdf), pdf.text.clone(), url);
    result.metadata.title = pdf.metadata.title.clone();
    result.metadata.description = pdf.metadata.subject.clone();
    result.metadata.author = pdf.metadata.author.clone();
    result
}

pub(super) fn text_extraction_result(
    markdown: String,
    plain_text: String,
    url: &str,
) -> webclaw_core::ExtractionResult {
    let word_count = markdown.split_whitespace().count();

    webclaw_core::ExtractionResult {
        metadata: webclaw_core::Metadata {
            title: None,
            description: None,
            author: None,
            published_date: None,
            language: None,
            url: Some(url.to_string()),
            site_name: None,
            image: None,
            favicon: None,
            word_count,
        },
        content: webclaw_core::Content {
            markdown,
            plain_text,
            links: Vec::new(),
            images: Vec::new(),
            code_blocks: Vec::new(),
            raw_html: None,
        },
        domain_data: None,
        structured_data: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_plain_text_rejects_short_and_multibyte_html() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        assert!(is_plain_text(&headers, "hello world"));
        assert!(!is_plain_text(&headers, "<html>hi"));
        assert!(!is_plain_text(&headers, "<html>\n日本語テスト</html>"));
        assert!(!is_plain_text(&headers, "  <!DOCTYPE HTML><html></html>"));
        assert!(!is_plain_text(&headers, "   "));
    }
}
