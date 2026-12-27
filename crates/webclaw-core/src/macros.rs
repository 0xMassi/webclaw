//! Compile-time-literal pattern helpers.
//!
//! Centralizing the single literal-only `.expect()` here lets the entire crate
//! enforce `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]`
//! without sacrificing cached `Regex` and `Selector` statics.

/// Initialize a `std::sync::LazyLock<regex::Regex>` from a regex string literal.
macro_rules! static_regex {
    ($pattern:literal) => {
        std::sync::LazyLock::new(|| {
            #[allow(clippy::expect_used)]
            {
                regex::Regex::new($pattern).expect("invalid static regex literal")
            }
        })
    };
}

/// Initialize a `std::sync::LazyLock<scraper::Selector>` from a CSS selector literal.
macro_rules! static_selector {
    ($selector:literal) => {
        std::sync::LazyLock::new(|| {
            #[allow(clippy::expect_used)]
            {
                scraper::Selector::parse($selector).expect("invalid static CSS selector literal")
            }
        })
    };
}

/// Return a cached `&'static scraper::Selector` for an inline CSS selector literal.
macro_rules! selector {
    ($selector:literal) => {{
        static SEL: std::sync::LazyLock<scraper::Selector> = static_selector!($selector);
        &*SEL
    }};
}
