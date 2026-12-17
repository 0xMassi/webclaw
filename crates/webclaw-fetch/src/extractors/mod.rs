//! Vertical extractors: site-specific parsers that return typed JSON
//! instead of generic markdown.
//!
//! Each extractor handles a single site or platform and exposes:
//! - `matches(url)` to claim ownership of a URL pattern
//! - `extract(client, url)` to fetch + parse into a typed JSON `Value`
//! - `INFO` static for the catalog (`/v1/extractors`)
//!
//! Every vertical is registered ONCE in `define_verticals!` below, generating
//! [`list`], [`dispatch_by_url`], and [`dispatch_by_name`] from a single source
//! of truth so adding a vertical cannot forget a dispatch table.
//!
//! Extractors prefer official JSON APIs over HTML scraping where one
//! exists (Reddit, HN/Algolia, PyPI, npm, GitHub, HuggingFace all have
//! one). HTML extraction is the fallback for sites that don't.

pub mod amazon_product;
pub mod arxiv;
pub mod chronopost;
pub(crate) mod common;
pub mod crates_io;
pub mod dev_to;
pub mod docker_hub;
pub mod ebay_listing;
pub mod ecommerce_product;
pub mod etsy_listing;
pub(crate) mod github_common;
pub mod github_issue;
pub mod github_pr;
pub mod github_release;
pub mod github_repo;
pub mod hackernews;
pub mod huggingface_dataset;
pub mod huggingface_model;
pub mod instagram_post;
pub mod instagram_profile;
pub(crate) mod jsonld_product;
pub mod linkedin_post;
pub mod npm;
pub(crate) mod og;
pub mod pypi;
pub mod reddit;
pub mod shopify_collection;
pub mod shopify_product;
pub mod stackoverflow;
pub mod substack_post;
pub mod trustpilot_reviews;
pub mod woocommerce_product;
pub mod youtube_video;

use serde::Serialize;
use serde_json::Value;

use crate::error::FetchError;
use crate::fetcher::Fetcher;

/// Public catalog entry for `/v1/extractors`. Stable shape — clients
/// rely on `name` to pick the right `/v1/scrape/{name}` route.
#[derive(Debug, Clone, Serialize)]
pub struct ExtractorInfo {
    /// URL-safe identifier (`reddit`, `hackernews`, `github_repo`, ...).
    pub name: &'static str,
    /// Human-friendly display name.
    pub label: &'static str,
    /// One-line description of what the extractor returns.
    pub description: &'static str,
    /// Glob-ish URL pattern(s) the extractor claims. For documentation;
    /// the actual matching is done by the extractor's `matches` fn.
    pub url_patterns: &'static [&'static str],
}

/// Single-source registry of all vertical extractors.
///
/// Entries marked `auto` participate in [`dispatch_by_url`] (in declaration
/// order — strict host/path matchers only). Entries marked `explicit` are
/// opt-in via [`dispatch_by_name`] because their `matches()` patterns are
/// permissive (e.g. any `/products/` URL) and must not steal generic scrapes.
macro_rules! define_verticals {
    (
        catalog: [ $($cat_mod:ident),* $(,)? ],
        auto_dispatch: [ $($auto_mod:ident),* $(,)? ],
    ) => {
        /// Full catalog. Order is stable; new entries append.
        pub fn list() -> Vec<ExtractorInfo> {
            vec![ $( $cat_mod::INFO ),* ]
        }

        /// Auto-detect mode: try every auto-dispatched extractor's `matches`,
        /// returning the first one that claims the URL. Used by `/v1/scrape`
        /// when the caller doesn't pick a vertical explicitly.
        pub async fn dispatch_by_url(
            client: &dyn Fetcher,
            url: &str,
        ) -> Option<Result<(&'static str, Value), FetchError>> {
            $(
                if $auto_mod::matches(url) {
                    return Some(
                        $auto_mod::extract(client, url)
                            .await
                            .map(|v| ($auto_mod::INFO.name, v)),
                    );
                }
            )*
            None
        }

        /// Explicit mode: caller picked the vertical (`POST /v1/scrape/reddit`).
        /// Validates that the URL plausibly belongs to that vertical so users
        /// get a clear "wrong route" error instead of a confusing parse failure.
        pub async fn dispatch_by_name(
            client: &dyn Fetcher,
            name: &str,
            url: &str,
        ) -> Result<Value, ExtractorDispatchError> {
            match name {
                $(
                    n if n == $cat_mod::INFO.name => {
                        run_or_mismatch($cat_mod::matches(url), n, url, || {
                            $cat_mod::extract(client, url)
                        })
                        .await
                    }
                )*
                _ => Err(ExtractorDispatchError::UnknownVertical(name.to_string())),
            }
        }
    };
}

define_verticals! {
    catalog: [
        reddit,
        hackernews,
        github_repo,
        github_pr,
        github_issue,
        github_release,
        pypi,
        npm,
        crates_io,
        huggingface_model,
        huggingface_dataset,
        arxiv,
        docker_hub,
        dev_to,
        stackoverflow,
        substack_post,
        youtube_video,
        linkedin_post,
        instagram_post,
        instagram_profile,
        shopify_product,
        shopify_collection,
        ecommerce_product,
        woocommerce_product,
        amazon_product,
        ebay_listing,
        etsy_listing,
        trustpilot_reviews,
        chronopost,
    ],
    // Strict-host matchers safe for automatic URL dispatch.
    // Permissive matchers (shopify_product, shopify_collection, ecommerce_product,
    // woocommerce_product, substack_post) are intentionally excluded so they never
    // steal generic `/products/` or `/p/` scrapes.
    auto_dispatch: [
        reddit,
        hackernews,
        github_repo,
        pypi,
        npm,
        github_pr,
        github_issue,
        github_release,
        crates_io,
        huggingface_model,
        huggingface_dataset,
        arxiv,
        docker_hub,
        dev_to,
        stackoverflow,
        linkedin_post,
        instagram_post,
        instagram_profile,
        amazon_product,
        ebay_listing,
        etsy_listing,
        trustpilot_reviews,
        youtube_video,
        chronopost,
    ],
}

/// Errors that the dispatcher itself raises (vs. errors from inside an
/// extractor, which come back wrapped in `Fetch`).
#[derive(Debug, thiserror::Error)]
pub enum ExtractorDispatchError {
    #[error("unknown vertical: '{0}'")]
    UnknownVertical(String),

    #[error("URL '{url}' does not match the '{vertical}' extractor")]
    UrlMismatch { vertical: String, url: String },

    #[error(transparent)]
    Fetch(#[from] FetchError),
}

/// Helper: when the caller explicitly picked a vertical but their URL
/// doesn't match it, return `UrlMismatch` instead of running the
/// extractor (which would just fail with a less-clear error).
async fn run_or_mismatch<F, Fut>(
    matches: bool,
    vertical: &str,
    url: &str,
    f: F,
) -> Result<Value, ExtractorDispatchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value, FetchError>>,
{
    if !matches {
        return Err(ExtractorDispatchError::UrlMismatch {
            vertical: vertical.to_string(),
            url: url.to_string(),
        });
    }
    f().await.map_err(ExtractorDispatchError::Fetch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_is_non_empty_and_unique() {
        let entries = list();
        assert!(!entries.is_empty());
        let mut names: Vec<_> = entries.iter().map(|e| e.name).collect();
        names.sort();
        let before = names.len();
        names.dedup();
        assert_eq!(before, names.len(), "extractor names must be unique");
    }
}
