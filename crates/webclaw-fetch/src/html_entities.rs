//! Minimal HTML entity decoder for `<link href>` and `og:*` metadata values.

/// Decode common named and numeric HTML entities (`&amp;`, `&#39;`, `&#x27;`, etc.).
pub(crate) fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest[1..]
            .bytes()
            .take(11)
            .position(|b| b == b';')
            .and_then(|end| decode_entity(&rest[1..=end]).map(|c| (c, end + 2)));
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "quot" => Some('"'),
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "apos" => Some('\''),
        "nbsp" => Some('\u{a0}'),
        "hellip" => Some('…'),
        _ => {
            let num = name.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::html_unescape;

    #[test]
    fn html_unescape_handles_common_and_malformed_entities() {
        assert_eq!(
            html_unescape("A &amp; B &quot;hi&#39;s&quot; &#064;user&hellip;"),
            "A & B \"hi's\" @user…"
        );
        assert_eq!(
            html_unescape("AT&T &#xZZ; &unknown; 5 & 6"),
            "AT&T &#xZZ; &unknown; 5 & 6"
        );
        assert_eq!(html_unescape("&amp;quot; &#39;x&#39;"), "&quot; 'x'");
        let many = format!("{}&#65;", "&".repeat(50_000));
        assert_eq!(html_unescape(&many), format!("{}A", "&".repeat(50_000)));
    }
}
