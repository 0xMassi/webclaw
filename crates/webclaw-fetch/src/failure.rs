use crate::client::FetchResult;
use crate::error::FetchError;

/// Why a fetch attempt is worth repeating, through another proxy when the
/// caller has one. `None` from the constructors means the answer is final:
/// a 404, a 401, a bad URL, a body webclaw cannot read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Connect, TLS, proxy tunnel, reset or timeout: no answer from the site.
    Network,
    /// 403: the site refused this exit address.
    Forbidden,
    /// 408 or 429: the site wants this exit address to slow down.
    RateLimited,
    /// 500, 502-504, 520-524, 530: the site or its CDN failed.
    Upstream,
}

impl Failure {
    pub fn of_status(status: u16) -> Option<Self> {
        match status {
            403 => Some(Self::Forbidden),
            408 | 429 => Some(Self::RateLimited),
            500 | 502..=504 | 520..=524 | 530 => Some(Self::Upstream),
            _ => None,
        }
    }

    pub fn of_error(error: &FetchError) -> Option<Self> {
        match error {
            FetchError::Request(_) | FetchError::BodyDecode(_) => Some(Self::Network),
            FetchError::Build(message) if message.starts_with("fetch exceeded its ") => {
                Some(Self::Network)
            }
            _ => None,
        }
    }

    pub fn of(outcome: &Result<FetchResult, FetchError>) -> Option<Self> {
        match outcome {
            Ok(result) => Self::of_status(result.status),
            Err(error) => Self::of_error(error),
        }
    }

    /// Repeating from the same address cannot help: only a different exit can.
    pub fn needs_another_exit(self) -> bool {
        self == Self::Forbidden
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Forbidden => "forbidden",
            Self::RateLimited => "rate_limited",
            Self::Upstream => "upstream",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_one_failure_each() {
        assert_eq!(Failure::of_status(403), Some(Failure::Forbidden));
        assert_eq!(Failure::of_status(429), Some(Failure::RateLimited));
        assert_eq!(Failure::of_status(408), Some(Failure::RateLimited));
        for status in [500, 502, 503, 504, 520, 521, 522, 523, 524, 530] {
            assert_eq!(
                Failure::of_status(status),
                Some(Failure::Upstream),
                "{status}"
            );
        }
        for status in [200, 301, 400, 401, 404, 410, 451, 501, 505] {
            assert_eq!(Failure::of_status(status), None, "{status}");
        }
    }

    #[test]
    fn only_transport_errors_are_network_failures() {
        assert_eq!(
            Failure::of_error(&FetchError::BodyDecode("reset".into())),
            Some(Failure::Network)
        );
        assert_eq!(
            Failure::of_error(&FetchError::Build(
                "fetch exceeded its 24000ms budget for https://example.com/".into()
            )),
            Some(Failure::Network)
        );
        assert_eq!(
            Failure::of_error(&FetchError::Build("bad header".into())),
            None
        );
        assert_eq!(Failure::of_error(&FetchError::InvalidUrl("x".into())), None);
        assert_eq!(
            Failure::of_error(&FetchError::Binary("application/zip".into())),
            None
        );
    }

    #[test]
    fn only_forbidden_needs_another_exit() {
        assert!(Failure::Forbidden.needs_another_exit());
        assert!(!Failure::RateLimited.needs_another_exit());
        assert!(!Failure::Upstream.needs_another_exit());
        assert!(!Failure::Network.needs_another_exit());
    }
}
