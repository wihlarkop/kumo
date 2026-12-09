pub mod cache;
pub(crate) mod client_policy;
pub mod http;
pub mod mock;

#[cfg(feature = "browser")]
pub mod browser;

#[cfg(feature = "stealth")]
pub mod stealth_http;

pub use cache::CachingFetcher;
pub use http::HttpFetcher;
pub use mock::MockFetcher;

#[cfg(feature = "browser")]
pub use browser::{BrowserConfig, BrowserFallbackConfig, BrowserFallbackFetcher, BrowserFetcher};

#[cfg(feature = "stealth")]
pub use stealth_http::{StealthHttpFetcher, StealthProfile};

use crate::{error::KumoError, extract::Response, middleware::FetchRequest};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FetchStatsSnapshot {
    pub browser_fallbacks: u64,
    pub browser_fallback_successes: u64,
    pub browser_fallback_failures: u64,
}

/// Abstracts over different HTTP backends.
#[async_trait::async_trait]
pub trait Fetcher: Send + Sync {
    async fn fetch(&self, request: &FetchRequest) -> Result<Response, KumoError>;

    fn stats(&self) -> FetchStatsSnapshot {
        FetchStatsSnapshot::default()
    }
}

/// Returns `true` if the Content-Type indicates a text body (should be decoded as UTF-8).
/// Defaults to `true` when the header is absent.
pub(crate) fn is_text_content_type(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else {
        return true;
    };

    let essence = ct.split_once(';').map_or(ct, |(media, _)| media).trim();
    if essence.chars().any(char::is_whitespace) {
        return false;
    }

    let Some((media_type, subtype)) = essence.split_once('/') else {
        return false;
    };

    if media_type.is_empty() || subtype.is_empty() || subtype.contains('/') {
        return false;
    }

    if media_type.eq_ignore_ascii_case("text") {
        return true;
    }

    if media_type.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.eq_ignore_ascii_case("xml")
            || subtype.eq_ignore_ascii_case("javascript")
            || subtype.eq_ignore_ascii_case("x-javascript")
            || subtype.eq_ignore_ascii_case("ecmascript"))
    {
        return true;
    }

    has_structured_suffix(subtype, "+xml") || has_structured_suffix(subtype, "+json")
}

fn has_structured_suffix(subtype: &str, suffix: &str) -> bool {
    subtype.len() > suffix.len()
        && subtype
            .get(subtype.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix))
}
