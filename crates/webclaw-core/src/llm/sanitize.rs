//! Character, entity, leaked-JS, emphasis, and whitespace sanitization for LLM output.

use std::sync::LazyLock as Lazy;

use regex::Regex;

/// Decode common HTML entities that survive into extracted text.
///
/// HTML parsers decode entities in text nodes, but double-encoded entities
/// (e.g., `&amp;nbsp;` -> `&nbsp;` after first parse) and entities in
/// attribute-derived text can leak through.
pub(crate) fn decode_html_entities(input: &str) -> String {
    // Fast path: no ampersands means nothing to decode
    if !input.contains('&') {
        return input.to_string();
    }

    static ENTITY_RE: Lazy<Regex> = static_regex!(r"&(#[xX][0-9a-fA-F]+|#[0-9]+|[a-zA-Z]+);");

    ENTITY_RE
        .replace_all(input, |caps: &regex::Captures| {
            let Some(entity) = caps.get(1).map(|m| m.as_str()) else {
                return caps
                    .get(0)
                    .map_or_else(String::new, |m| m.as_str().to_string());
            };
            match entity {
                "nbsp" => " ".to_string(),
                "amp" => "&".to_string(),
                "lt" => "<".to_string(),
                "gt" => ">".to_string(),
                "quot" => "\"".to_string(),
                "apos" => "'".to_string(),
                "mdash" => "\u{2014}".to_string(),
                "ndash" => "\u{2013}".to_string(),
                "laquo" => "\u{00AB}".to_string(),
                "raquo" => "\u{00BB}".to_string(),
                "copy" => "\u{00A9}".to_string(),
                "reg" => "\u{00AE}".to_string(),
                "trade" => "\u{2122}".to_string(),
                "hellip" => "\u{2026}".to_string(),
                "bull" => "\u{2022}".to_string(),
                s if s.starts_with("#x") || s.starts_with("#X") => u32::from_str_radix(&s[2..], 16)
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| caps[0].to_string()),
                s if s.starts_with('#') => s[1..]
                    .parse::<u32>()
                    .ok()
                    .and_then(char::from_u32)
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| caps[0].to_string()),
                _ => caps[0].to_string(), // unknown entity -- leave as-is
            }
        })
        .into_owned()
}

// ---------------------------------------------------------------------------
// Invisible Unicode stripping
// ---------------------------------------------------------------------------

/// Strip invisible Unicode characters (zero-width spaces, joiners, soft hyphens,
/// directional marks) that are used for text-wrap balancing or copy-protection.
pub(crate) fn strip_invisible_unicode(input: &str) -> String {
    if !input.contains('\u{200B}')
        && !input.contains('\u{200C}')
        && !input.contains('\u{200D}')
        && !input.contains('\u{200E}')
        && !input.contains('\u{200F}')
        && !input.contains('\u{FEFF}')
        && !input.contains('\u{00AD}')
        && !input.contains('\u{2060}')
        && !input.contains('\u{2062}')
        && !input.contains('\u{2063}')
        && !input.contains('\u{2064}')
        && !input.contains('\u{034F}')
    {
        return input.to_string();
    }

    input
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{200B}' // zero-width space
            | '\u{200C}' // zero-width non-joiner
            | '\u{200D}' // zero-width joiner
            | '\u{200E}' // left-to-right mark
            | '\u{200F}' // right-to-left mark
            | '\u{FEFF}' // byte order mark / zero-width no-break space
            | '\u{00AD}' // soft hyphen
            | '\u{2060}' // word joiner
            | '\u{2062}' // invisible times
            | '\u{2063}' // invisible separator
            | '\u{2064}' // invisible plus
            | '\u{034F}' // combining grapheme joiner
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Leaked JavaScript stripping
// ---------------------------------------------------------------------------

/// Strip lines containing raw JavaScript that leaked from inline <script> or
/// framework hydration code (e.g., Next.js `self.__wrap_n=...`).
pub(crate) fn strip_leaked_js(input: &str) -> String {
    static JS_PATTERN: Lazy<Regex> = static_regex!(r"self\.__\w+");

    let mut out = String::with_capacity(input.len());
    let mut in_code_fence = false;
    for line in input.lines() {
        if !out.is_empty() {
            out.push('\n');
        }

        if line.trim().starts_with("```") {
            in_code_fence = !in_code_fence;
            out.push_str(line);
            continue;
        }
        if in_code_fence {
            out.push_str(line);
            continue;
        }

        // Only handle the most reliable pattern: `self.__` which is framework hydration
        if JS_PATTERN.is_match(line) {
            if let Some(idx) = line.find("self.__") {
                let cleaned = line[..idx].trim_end();
                if !cleaned.is_empty() {
                    out.push_str(cleaned);
                }
            }
            // If entire line is JS, skip it (cleaned is empty)
        } else {
            out.push_str(line);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Accessibility link chrome ("opens new tab", "external link")
// ---------------------------------------------------------------------------

/// Strip screen-reader-only link chrome that bleeds into rendered text.
///
/// Sites like Reuters wrap external/new-window links with hidden spans
/// like `<span class="visually-hidden">, opens new tab</span>`. The noise
/// filter can't reliably catch these (no consistent class hook across
/// sites), so they end up duplicated all over the body text. This is a
/// targeted text-level scrub of the most common phrasings.
pub(crate) fn strip_a11y_link_chrome(input: &str) -> String {
    static A11Y_PATTERN: Lazy<Regex> = static_regex!(
        r"(?i)(?:\s*,\s*(?:opens (?:in )?(?:a )?new (?:tab|window)|opens external (?:link|website)|external link)\b\.?|\s+\((?:opens (?:in )?(?:a )?new (?:tab|window)|opens external (?:link|website)|external link)\)\.?|\s+external link\b\.?$)"
    );

    let mut out = String::with_capacity(input.len());
    let mut in_code_fence = false;
    for (i, line) in input.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        if line.trim().starts_with("```") {
            in_code_fence = !in_code_fence;
            out.push_str(line);
            continue;
        }
        if in_code_fence {
            out.push_str(line);
            continue;
        }
        out.push_str(&A11Y_PATTERN.replace_all(line, ""));
    }
    out
}

// ---------------------------------------------------------------------------
// Spaced-out text collapsing (CSS animation artifacts)
// ---------------------------------------------------------------------------

/// Detect text where each character is separated by a space, a common artifact
/// from CSS letter-spacing or animation effects. "S t a r t" becomes "Start".
/// Only triggers when 4+ actual characters alternate with spaces.
pub(crate) fn collapse_spaced_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_code_block = false;

    for line in input.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("```") {
            in_code_block = !in_code_block;
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if in_code_block || trimmed.is_empty() {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let collapsed = collapse_spaced_segments(trimmed);
        out.push_str(&collapsed);
        out.push('\n');
    }

    if !input.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }

    out
}

/// Collapse spaced-out segments within a line. A "spaced segment" is a run of
/// single non-space chars each followed by a space: "S t a r t" (4+ real chars).
/// Restores word boundaries using uppercase transitions (lowercase->uppercase = space).
fn collapse_spaced_segments(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    if chars.len() < 7 {
        return line.to_string();
    }

    let mut result = String::with_capacity(line.len());
    let mut i = 0;

    while i < chars.len() {
        if !chars[i].is_whitespace() {
            let seg_start = i;
            let mut real_chars: Vec<char> = vec![chars[i]];
            let mut j = i + 1;

            while j + 1 < chars.len() && chars[j] == ' ' && !chars[j + 1].is_whitespace() {
                real_chars.push(chars[j + 1]);
                j += 2;
            }

            if real_chars.len() >= 4 {
                let starts_ok = seg_start == 0 || chars[seg_start - 1].is_whitespace();
                let ends_ok = j >= chars.len() || chars[j].is_whitespace();

                if starts_ok && ends_ok {
                    let mut collapsed = String::with_capacity(real_chars.len() + 4);
                    for (idx, &ch) in real_chars.iter().enumerate() {
                        if idx > 0 && ch.is_uppercase() && real_chars[idx - 1].is_lowercase() {
                            collapsed.push(' ');
                        }
                        collapsed.push(ch);
                    }
                    result.push_str(&collapsed);
                    i = j;
                    continue;
                }
            }
        }

        result.push(chars[i]);
        i += 1;
    }

    result
}

// ---------------------------------------------------------------------------
// Whitespace collapsing
// ---------------------------------------------------------------------------

/// Collapse whitespace (max 1 blank line between sections).
pub(crate) fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut consecutive_blanks = 0;

    for line in input.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            consecutive_blanks += 1;
            // Allow at most 1 blank line (which means 2 consecutive \n in the output)
            if consecutive_blanks <= 1 {
                out.push('\n');
            }
        } else {
            consecutive_blanks = 0;
            out.push_str(trimmed);
            out.push('\n');
        }
    }

    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// Emphasis stripping
// ---------------------------------------------------------------------------

/// `**text**` or `__text__`
static BOLD_RE: Lazy<Regex> = static_regex!(r"\*\*([^*]+)\*\*|__([^_]+)__");

/// `*text*` -- safe to use after bold `**` is already stripped.
static ITALIC_STAR_RE: Lazy<Regex> = static_regex!(r"\*([^*]+)\*");

/// `_text_` -- match underscores at word boundaries.
static ITALIC_UNDER_RE: Lazy<Regex> = static_regex!(r"\b_([^_]+)_\b");

/// Strip bold/italic emphasis markers, preserving code blocks.
pub(crate) fn strip_emphasis(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_code_block = false;

    for line in input.lines() {
        if line.trim_start().starts_with("```") {
            in_code_block = !in_code_block;
            out.push_str(line);
            out.push('\n');
            continue;
        }

        if in_code_block {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        // Bold first (** before *)
        let s = BOLD_RE.replace_all(line, |caps: &regex::Captures| {
            caps.get(1)
                .or_else(|| caps.get(2))
                .map_or("", |m| m.as_str())
                .to_string()
        });
        let s = ITALIC_STAR_RE.replace_all(&s, "$1");
        let s = ITALIC_UNDER_RE.replace_all(&s, "$1");
        out.push_str(&s);
        out.push('\n');
    }

    // Don't add an extra trailing newline beyond what the input had
    if !input.ends_with('\n') && out.ends_with('\n') {
        out.pop();
    }

    out
}

// ---------------------------------------------------------------------------
// UI control text filtering
// ---------------------------------------------------------------------------
