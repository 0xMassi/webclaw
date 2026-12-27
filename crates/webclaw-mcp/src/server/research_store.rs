//! Local cache and markdown report persistence for the MCP `research` tool.

use serde_json::json;

pub(super) fn research_dir() -> std::path::PathBuf {
    let dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".webclaw")
        .join("research");
    std::fs::create_dir_all(&dir).ok();
    dir
}

pub(super) fn slugify(query: &str) -> String {
    let s: String = query
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    // char-safe truncation: byte slicing panics if char 60 lands
    // mid-codepoint (multibyte queries, e.g. CJK / accented input).
    s.chars().take(60).collect()
}

pub(super) fn research_reply(
    dir: &std::path::Path,
    job_id: &str,
    status_resp: &serde_json::Value,
) -> Result<String, String> {
    let status = status_resp
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    match status {
        "completed" => {
            let query = status_resp.get("query").and_then(|v| v.as_str());
            let slug = query.map_or_else(|| job_id.to_string(), slugify);
            let (report_path, json_path) = save_research(dir, &slug, status_resp);
            let mut response = json!({
                "status": "completed",
                "job_id": job_id,
                "query": query,
                "report_file": report_path,
                "json_file": json_path,
                "sources_count": status_resp.get("sources_count").and_then(|v| v.as_i64()).unwrap_or(0),
                "findings_count": status_resp.get("findings_count").and_then(|v| v.as_i64()).unwrap_or(0),
            });
            if let Some(findings) = status_resp.get("findings") {
                response["findings"] = findings.clone();
            }
            if let Some(sources) = status_resp.get("sources") {
                response["sources"] = sources.clone();
            }
            Ok(serde_json::to_string_pretty(&response).unwrap_or_default())
        }
        "failed" => {
            let error = status_resp
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("unknown error");
            Err(format!("Research job failed: {error}"))
        }
        _ => Ok(serde_json::to_string_pretty(&json!({
            "job_id": job_id,
            "status": status,
            "next": "still running: call research_status again in 10-20 seconds",
        }))
        .unwrap_or_default()),
    }
}

/// Check for a cached research result. Returns the compact response if found.
pub(super) fn load_cached_research(dir: &std::path::Path, slug: &str) -> Option<String> {
    let json_path = dir.join(format!("{slug}.json"));
    let report_path = dir.join(format!("{slug}.md"));

    if !json_path.exists() || !report_path.exists() {
        return None;
    }

    let json_str = std::fs::read_to_string(&json_path).ok()?;
    let data: serde_json::Value = serde_json::from_str(&json_str).ok()?;

    // Build compact response from cache
    let mut response = json!({
        "status": "completed",
        "cached": true,
        "query": data.get("query").cloned().unwrap_or(json!("")),
        "report_file": report_path.to_string_lossy(),
        "json_file": json_path.to_string_lossy(),
        "sources_count": data.get("sources_count").cloned().unwrap_or(json!(0)),
        "findings_count": data.get("findings_count").cloned().unwrap_or(json!(0)),
    });

    if let Some(findings) = data.get("findings") {
        response["findings"] = findings.clone();
    }
    if let Some(sources) = data.get("sources") {
        response["sources"] = sources.clone();
    }

    Some(serde_json::to_string_pretty(&response).unwrap_or_default())
}

/// Save research result to disk. Returns (report_path, json_path) as strings.
pub(super) fn save_research(
    dir: &std::path::Path,
    slug: &str,
    data: &serde_json::Value,
) -> (String, String) {
    let json_path = dir.join(format!("{slug}.json"));
    let report_path = dir.join(format!("{slug}.md"));

    // Save full JSON
    if let Ok(json_str) = serde_json::to_string_pretty(data) {
        std::fs::write(&json_path, json_str).ok();
    }

    // Save report as markdown
    if let Some(report) = data.get("report").and_then(|v| v.as_str()) {
        std::fs::write(&report_path, report).ok();
    }

    (
        report_path.to_string_lossy().to_string(),
        json_path.to_string_lossy().to_string(),
    )
}
