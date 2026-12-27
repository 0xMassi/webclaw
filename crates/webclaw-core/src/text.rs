//! Zero-allocation ASCII case-insensitive string search helpers.
//!
//! Used on hot DOM/HTML paths (readability scoring, domain classification,
//! structured-data scanning, brand detection) so callers never allocate a
//! full `.to_lowercase()` copy of large HTML or attribute strings.

use std::cell::OnceCell;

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

const WINDOW: usize = 6;
const ABSENT: u32 = u32::MAX;

pub(crate) struct PageText<'a> {
    text: &'a str,
    first_seen: OnceCell<Vec<u32>>,
}

impl<'a> PageText<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Self {
            text,
            first_seen: OnceCell::new(),
        }
    }

    pub(crate) fn contains(&self, needle: &str) -> bool {
        self.candidates(needle)
            .is_some_and(|rest| rest.contains(needle))
    }

    fn candidates(&self, needle: &str) -> Option<&'a str> {
        let mut start = 0;
        for (offset, window) in needle.as_bytes().windows(WINDOW).enumerate() {
            let first_seen = self.first_seen.get_or_init(|| index_windows(self.text));
            match first_seen[window_slot(window, first_seen.len())] {
                ABSENT => return None,
                position => start = start.max((position as usize).saturating_sub(offset)),
            }
        }
        (start..=self.text.len()).find_map(|at| self.text.get(at..))
    }
}

fn index_windows(text: &str) -> Vec<u32> {
    let mut first_seen = vec![ABSENT; text.len().next_power_of_two()];
    let slots = first_seen.len();
    for (position, window) in text.as_bytes().windows(WINDOW).enumerate().rev() {
        first_seen[window_slot(window, slots)] = position.min(ABSENT as usize - 1) as u32;
    }
    first_seen
}

fn window_slot(window: &[u8], slots: usize) -> usize {
    let packed = window
        .iter()
        .fold(0u64, |packed, &byte| packed << 8 | u64::from(byte));
    (packed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & (slots - 1)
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

    #[test]
    fn page_text_agrees_with_str_contains() {
        let texts = [
            "",
            "abc",
            "abcabcabcabdabcabcabe",
            "red shoe, red shoes and a blue red shoebox",
            "caffè perché ñandú 東京都渋谷区 東京都新宿区 😀😀😁 straße",
        ];
        let mut needles = vec!["abcabe".to_string(), "都渋谷区 東京都新x".to_string()];
        for text in texts {
            let chars: Vec<char> = text.chars().collect();
            for from in 0..=chars.len() {
                for to in from..=chars.len() {
                    let part: String = chars[from..to].iter().collect();
                    needles.push(format!("{part}e"));
                    needles.push(part);
                }
            }
        }
        for text in texts {
            let page = PageText::new(text);
            for needle in &needles {
                assert_eq!(
                    page.contains(needle),
                    text.contains(needle.as_str()),
                    "{needle:?} in {text:?}"
                );
            }
        }
    }

    #[test]
    fn page_text_reads_the_page_once_for_many_names() {
        let present: Vec<String> = (0..2000).map(|n| format!("blue lamp {n:04}x")).collect();
        let absent = (0..2000).map(|n| format!("green sofa {n:04}y"));
        let text = present.join(", ");
        let page = PageText::new(&text);
        let read: usize = present
            .iter()
            .cloned()
            .chain(absent)
            .filter_map(|name| {
                let rest = page.candidates(&name)?;
                Some(rest.find(&name).map_or(rest.len(), |at| at + name.len()))
            })
            .sum();
        assert!(
            read <= 2 * text.len(),
            "read {read} bytes of a {} byte page",
            text.len()
        );
    }
}
