//! Compile-time-literal pattern helpers.
//!
//! Centralizing the single literal-only `.expect()` here lets the entire crate
//! enforce `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]`
//! without sacrificing cached `Regex` statics.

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

/// Return a cached `&'static regex::Regex` for an inline regex literal.
macro_rules! cached_regex {
    ($pattern:literal) => {{
        static RE: std::sync::LazyLock<regex::Regex> = static_regex!($pattern);
        &*RE
    }};
}
