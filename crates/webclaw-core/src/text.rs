//! Zero-allocation ASCII case-insensitive string search helpers.
//!
//! Used on hot DOM/HTML paths (readability scoring, domain classification,
//! structured-data scanning, brand detection) so callers never allocate a
//! full `.to_lowercase()` copy of large HTML or attribute strings.

/// Return the byte index of the first ASCII case-insensitive occurrence of
/// `needle` in `haystack`.
///
/// For ASCII needles this index is always a valid UTF-8 char boundary in
/// `haystack`.
#[inline]
pub(crate) fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Return the byte index of the last ASCII case-insensitive occurrence of
/// `needle` in `haystack`.
#[inline]
pub(crate) fn rfind_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(h.len());
    }
    h.windows(n.len()).rposition(|w| w.eq_ignore_ascii_case(n))
}

/// Return `true` if `haystack` contains `needle` (ASCII case-insensitive).
#[inline]
pub(crate) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    find_ascii_ci(haystack, needle).is_some()
}

/// Return `true` if `haystack` contains any of `needles` (ASCII case-insensitive).
#[inline]
pub(crate) fn contains_any_ascii_ci(haystack: &str, needles: &[&str]) -> bool {
    needles
        .iter()
        .any(|needle| contains_ascii_ci(haystack, needle))
}

/// Return `true` if `haystack` ends with `suffix` (ASCII case-insensitive).
#[inline]
pub(crate) fn ends_with_ascii_ci(haystack: &str, suffix: &str) -> bool {
    let h = haystack.as_bytes();
    let s = suffix.as_bytes();
    h.len() >= s.len() && h[h.len() - s.len()..].eq_ignore_ascii_case(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_ci_helpers_handle_mixed_case_and_unicode() {
        assert_eq!(
            find_ascii_ci("héllo <SCRIPT>", "<script"),
            Some("héllo ".len())
        );
        assert_eq!(rfind_ascii_ci("<script>a<SCRIPT>", "<script"), Some(9));
        assert!(contains_ascii_ci("Article-Content", "content"));
        assert!(!contains_ascii_ci("sidebar", "content"));
        assert!(contains_any_ascii_ci("MainPost", &["article", "post"]));
        assert!(ends_with_ascii_ci("Acme — HomePage", "homepage"));
        assert!(!ends_with_ascii_ci("Hi", "homepage"));
        assert_eq!(find_ascii_ci("abc", ""), Some(0));
        assert_eq!(rfind_ascii_ci("abc", ""), Some(3));
    }
}
