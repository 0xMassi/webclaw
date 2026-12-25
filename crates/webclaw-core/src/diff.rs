/// Change tracking between two extraction snapshots.
/// Pure computation -- no I/O, WASM-safe.
use std::collections::HashSet;
use std::fmt::Write as _;

use serde::Serialize;
use similar::algorithms::IdentifyDistinct;
use similar::udiff::UnifiedHunkHeader;
use similar::{Algorithm, DiffOp, DiffableStr, capture_diff, capture_diff_slices, group_diff_ops};

use crate::types::{ExtractionResult, Link};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub enum ChangeStatus {
    Same,
    Changed,
    New,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetadataChange {
    pub field: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContentDiff {
    pub status: ChangeStatus,
    pub text_diff: Option<String>,
    pub metadata_changes: Vec<MetadataChange>,
    pub links_added: Vec<Link>,
    pub links_removed: Vec<Link>,
    pub word_count_delta: i64,
}

/// Compare two extraction results and produce a diff.
/// `old` is the previous snapshot, `new_result` is the current extraction.
pub fn diff(old: &ExtractionResult, new_result: &ExtractionResult) -> ContentDiff {
    let text_diff = compute_text_diff(&old.content.markdown, &new_result.content.markdown);
    let metadata_changes = compute_metadata_changes(&old.metadata, &new_result.metadata);
    let (links_added, links_removed) =
        compute_link_changes(&old.content.links, &new_result.content.links);
    let word_count_delta = new_result.metadata.word_count as i64 - old.metadata.word_count as i64;

    let status = if text_diff.is_none() && metadata_changes.is_empty() {
        ChangeStatus::Same
    } else {
        ChangeStatus::Changed
    };

    ContentDiff {
        status,
        text_diff,
        metadata_changes,
        links_added,
        links_removed,
        word_count_delta,
    }
}

fn compute_text_diff(old: &str, new: &str) -> Option<String> {
    if old == new {
        return None;
    }

    let old_lines = old.tokenize_lines();
    let new_lines = new.tokenize_lines();
    let ops = if old_lines.len().max(new_lines.len()) <= 100 {
        capture_diff_slices(Algorithm::Myers, &old_lines, &new_lines)
    } else {
        let ids = IdentifyDistinct::<u32>::new(
            &old_lines,
            0..old_lines.len(),
            &new_lines,
            0..new_lines.len(),
        );
        same_shared_lines_ops(&ids).unwrap_or_else(|| {
            capture_diff(
                Algorithm::Myers,
                ids.old_lookup(),
                ids.old_range(),
                ids.new_lookup(),
                ids.new_range(),
            )
        })
    };

    Some(render_unified(&old_lines, &new_lines, ops))
}

fn same_shared_lines_ops(ids: &IdentifyDistinct<u32>) -> Option<Vec<DiffOp>> {
    let (old, new) = (ids.old_lookup(), ids.new_lookup());
    let (old_len, new_len) = (ids.old_range().len(), ids.new_range().len());
    let mut in_old = vec![false; old_len + new_len];
    let mut in_new = in_old.clone();
    (0..old_len).for_each(|i| in_old[old[i] as usize] = true);
    (0..new_len).for_each(|i| in_new[new[i] as usize] = true);
    let shared_old = (0..old_len).filter(|&i| in_new[old[i] as usize]);
    let shared_new = (0..new_len).filter(|&i| in_old[new[i] as usize]);
    let old_order = shared_old.clone().map(|i| old[i]);
    if !old_order.eq(shared_new.clone().map(|i| new[i])) {
        return None;
    }

    let mut ops = Vec::new();
    let (mut old_index, mut new_index) = (0, 0);
    for (old_match, new_match) in shared_old
        .zip(shared_new)
        .chain(std::iter::once((old_len, new_len)))
    {
        if old_match > old_index {
            ops.push(DiffOp::Delete {
                old_index,
                old_len: old_match - old_index,
                new_index,
            });
        }
        if new_match > new_index {
            ops.push(DiffOp::Insert {
                old_index: old_match,
                new_index,
                new_len: new_match - new_index,
            });
        }
        if old_match < old_len {
            if let Some(DiffOp::Equal { len, .. }) = ops.last_mut() {
                *len += 1;
            } else {
                ops.push(DiffOp::Equal {
                    old_index: old_match,
                    new_index: new_match,
                    len: 1,
                });
            }
        }
        (old_index, new_index) = (old_match + 1, new_match + 1);
    }
    Some(ops)
}

fn render_unified(old: &[&str], new: &[&str], ops: Vec<DiffOp>) -> String {
    let mut out = String::from("--- old\n+++ new\n");
    for hunk in group_diff_ops(ops, 3) {
        let _ = writeln!(out, "{}", UnifiedHunkHeader::new(&hunk));
        for change in hunk.iter().flat_map(|op| op.iter_changes(old, new)) {
            let _ = write!(out, "{}", change.tag());
            out.push_str(change.value());
            if change.missing_newline() {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// Compare each metadata field, returning only those that changed.
fn compute_metadata_changes(
    old: &crate::types::Metadata,
    new: &crate::types::Metadata,
) -> Vec<MetadataChange> {
    let mut changes = Vec::new();

    let fields: Vec<(&str, &Option<String>, &Option<String>)> = vec![
        ("title", &old.title, &new.title),
        ("description", &old.description, &new.description),
        ("author", &old.author, &new.author),
        ("published_date", &old.published_date, &new.published_date),
        ("language", &old.language, &new.language),
        ("url", &old.url, &new.url),
        ("site_name", &old.site_name, &new.site_name),
        ("image", &old.image, &new.image),
        ("favicon", &old.favicon, &new.favicon),
    ];

    for (name, old_val, new_val) in fields {
        if old_val != new_val {
            changes.push(MetadataChange {
                field: name.to_string(),
                old: old_val.clone(),
                new: new_val.clone(),
            });
        }
    }

    changes
}

/// Links added/removed, compared by href (ignoring text differences).
fn compute_link_changes(old: &[Link], new: &[Link]) -> (Vec<Link>, Vec<Link>) {
    let old_hrefs: HashSet<&str> = old.iter().map(|l| l.href.as_str()).collect();
    let new_hrefs: HashSet<&str> = new.iter().map(|l| l.href.as_str()).collect();

    let added: Vec<Link> = new
        .iter()
        .filter(|l| !old_hrefs.contains(l.href.as_str()))
        .cloned()
        .collect();

    let removed: Vec<Link> = old
        .iter()
        .filter(|l| !new_hrefs.contains(l.href.as_str()))
        .cloned()
        .collect();

    (added, removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::DomainType;
    use crate::types::{Content, DomainData, Metadata};

    /// Build a minimal ExtractionResult for test comparisons.
    fn make_result(markdown: &str, title: Option<&str>, links: Vec<Link>) -> ExtractionResult {
        let word_count = markdown.split_whitespace().count();
        ExtractionResult {
            metadata: Metadata {
                title: title.map(String::from),
                description: None,
                author: None,
                published_date: None,
                language: None,
                url: None,
                site_name: None,
                image: None,
                favicon: None,
                word_count,
            },
            content: Content {
                markdown: markdown.to_string(),
                plain_text: markdown.to_string(),
                links,
                images: vec![],
                code_blocks: vec![],
                raw_html: None,
            },
            domain_data: Some(DomainData {
                domain_type: DomainType::Generic,
            }),
            structured_data: vec![],
        }
    }

    fn link(href: &str, text: &str) -> Link {
        Link {
            href: href.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn test_identical_content() {
        let a = make_result("# Hello\n\nSome content here.", Some("Hello"), vec![]);
        let b = make_result("# Hello\n\nSome content here.", Some("Hello"), vec![]);

        let result = diff(&a, &b);

        assert_eq!(result.status, ChangeStatus::Same);
        assert!(result.text_diff.is_none());
        assert!(result.metadata_changes.is_empty());
        assert!(result.links_added.is_empty());
        assert!(result.links_removed.is_empty());
        assert_eq!(result.word_count_delta, 0);
    }

    #[test]
    fn test_title_change() {
        let a = make_result("# Hello\n\nContent.", Some("Old Title"), vec![]);
        let b = make_result("# Hello\n\nContent.", Some("New Title"), vec![]);

        let result = diff(&a, &b);

        assert_eq!(result.status, ChangeStatus::Changed);
        assert!(result.text_diff.is_none(), "text is identical");
        assert_eq!(result.metadata_changes.len(), 1);
        assert_eq!(result.metadata_changes[0].field, "title");
        assert_eq!(result.metadata_changes[0].old.as_deref(), Some("Old Title"));
        assert_eq!(result.metadata_changes[0].new.as_deref(), Some("New Title"));
    }

    #[test]
    fn test_content_change() {
        let a = make_result("# Hello\n\nOld paragraph.", Some("Title"), vec![]);
        let b = make_result("# Hello\n\nNew paragraph.", Some("Title"), vec![]);

        let result = diff(&a, &b);

        assert_eq!(result.status, ChangeStatus::Changed);
        assert!(result.text_diff.is_some());
        let diff_text = result.text_diff.unwrap();
        assert!(diff_text.contains('-'), "should have removal markers");
        assert!(diff_text.contains('+'), "should have addition markers");
    }

    #[test]
    fn test_link_added() {
        let a = make_result("Content.", None, vec![]);
        let b = make_result(
            "Content.",
            None,
            vec![link("https://example.com", "Example")],
        );

        let result = diff(&a, &b);

        assert_eq!(result.links_added.len(), 1);
        assert_eq!(result.links_added[0].href, "https://example.com");
        assert!(result.links_removed.is_empty());
    }

    #[test]
    fn test_link_removed() {
        let a = make_result(
            "Content.",
            None,
            vec![link("https://example.com", "Example")],
        );
        let b = make_result("Content.", None, vec![]);

        let result = diff(&a, &b);

        assert!(result.links_added.is_empty());
        assert_eq!(result.links_removed.len(), 1);
        assert_eq!(result.links_removed[0].href, "https://example.com");
    }

    #[test]
    fn test_links_added_and_removed() {
        let a = make_result(
            "Content.",
            None,
            vec![
                link("https://old.com", "Old"),
                link("https://stable.com", "Stable"),
            ],
        );
        let b = make_result(
            "Content.",
            None,
            vec![
                link("https://stable.com", "Stable"),
                link("https://new.com", "New"),
            ],
        );

        let result = diff(&a, &b);

        assert_eq!(result.links_added.len(), 1);
        assert_eq!(result.links_added[0].href, "https://new.com");
        assert_eq!(result.links_removed.len(), 1);
        assert_eq!(result.links_removed[0].href, "https://old.com");
    }

    #[test]
    fn test_word_count_delta() {
        let a = make_result("one two three", None, vec![]);
        let b = make_result("one two three four five", None, vec![]);

        let result = diff(&a, &b);

        assert_eq!(result.word_count_delta, 2);

        // Negative delta
        let result_rev = diff(&b, &a);
        assert_eq!(result_rev.word_count_delta, -2);
    }

    #[test]
    fn test_unified_diff_format() {
        let a = make_result("line one\nline two\nline three\n", None, vec![]);
        let b = make_result("line one\nline changed\nline three\n", None, vec![]);

        let result = diff(&a, &b);

        assert!(result.text_diff.is_some());
        let diff_text = result.text_diff.unwrap();
        assert!(diff_text.contains("--- old"), "should have old header");
        assert!(diff_text.contains("+++ new"), "should have new header");
        assert!(diff_text.contains("-line two"), "should show removed line");
        assert!(
            diff_text.contains("+line changed"),
            "should show added line"
        );
    }

    #[test]
    fn test_rewritten_snapshot_does_not_compare_every_line_pair() {
        const BLOCKS: usize = 100_000;
        let old: String = (0..BLOCKS).map(|i| format!("a{i}\n\n")).collect();
        let new: String = (0..BLOCKS).map(|i| format!("b{i}\n\n")).collect();
        let lines = 2 * BLOCKS;
        let expected = (0..BLOCKS).fold(
            format!("--- old\n+++ new\n@@ -1,{lines} +1,{lines} @@\n"),
            |text, i| text + &format!("-a{i}\n+b{i}\n \n"),
        );

        assert!(compute_text_diff(&old, &new) == Some(expected));
    }

    #[test]
    fn test_text_diff_matches_plain_line_diff() {
        let mut seed = 1u64;
        let mut roll = |sides: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % sides
        };
        let mut same_shared_lines = 0;
        for round in 0..600 {
            let (mut old, mut new) = (String::new(), String::new());
            for line in 0..90 + roll(80) {
                let shared = ["\n", "a\n", "b\r\n", "c\n"][roll(4) as usize];
                match roll(4) {
                    0 => old.push_str(&format!("old {line}\n")),
                    1 => new.push_str(&format!("new {line}\n")),
                    2 if round % 2 == 0 && roll(20) == 0 => old.push_str(shared),
                    _ => {
                        old.push_str(shared);
                        new.push_str(shared);
                    }
                }
            }
            if roll(2) == 0 {
                new.push_str("no newline at the end");
            }
            let (old_lines, new_lines) = (old.tokenize_lines(), new.tokenize_lines());
            let ids = IdentifyDistinct::new(
                &old_lines,
                0..old_lines.len(),
                &new_lines,
                0..new_lines.len(),
            );
            same_shared_lines += usize::from(same_shared_lines_ops(&ids).is_some());
            let expected = similar::TextDiff::from_lines(&old, &new)
                .unified_diff()
                .header("old", "new")
                .to_string();

            assert_eq!(compute_text_diff(&old, &new), Some(expected));
        }
        assert!((300..600).contains(&same_shared_lines));
    }

    #[test]
    fn test_empty_content() {
        let a = make_result("", None, vec![]);
        let b = make_result("", None, vec![]);

        let result = diff(&a, &b);

        assert_eq!(result.status, ChangeStatus::Same);
        assert!(result.text_diff.is_none());
        assert_eq!(result.word_count_delta, 0);
    }

    #[test]
    fn test_link_text_change_ignored() {
        // Same href, different text -- should not appear in added/removed
        let a = make_result(
            "Content.",
            None,
            vec![link("https://example.com", "Old Text")],
        );
        let b = make_result(
            "Content.",
            None,
            vec![link("https://example.com", "New Text")],
        );

        let result = diff(&a, &b);

        assert!(result.links_added.is_empty());
        assert!(result.links_removed.is_empty());
    }
}
