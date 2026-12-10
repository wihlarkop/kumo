pub mod cache;
pub(crate) mod client_policy;
pub mod http;
pub mod mock;
pub(crate) mod redirect;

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

/// Returns `true` if `s` is a valid MIME type/subtype token: starts with an
/// ASCII alphanumeric character (RFC 6838 §4.2) and consists solely of RFC 9110
/// HTTP token characters (`tchar`, §5.6.2).
fn is_mime_token(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.iter().all(|&b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Returns `true` if `subtype` ends with a structured `+json` or `+xml` syntax
/// suffix following a non-empty base subtype name (e.g. `rss+xml`, `ld+json`).
fn has_text_structured_suffix(subtype: &str) -> bool {
    let Some((base, suffix)) = subtype.rsplit_once('+') else {
        return false;
    };

    !base.is_empty()
        && !base.ends_with('+')
        && (suffix.eq_ignore_ascii_case("json") || suffix.eq_ignore_ascii_case("xml"))
}

/// Returns `true` if the `Content-Type` header value indicates a text body
/// (should be decoded as text rather than stored as raw binary bytes).
///
/// Classification operates on the normalized MIME essence (`type/subtype`
/// before any `;` parameters, trimmed of ASCII whitespace, matched
/// ASCII-case-insensitively):
/// - `text/*`
/// - `application/json`, `application/xml`, `application/xhtml+xml`
/// - JavaScript MIME types (`application/javascript`, `application/ecmascript`,
///   `application/x-javascript`, `application/x-ecmascript`, plus `text/*`)
/// - Structured syntax suffixes `*/*+json` and `*/*+xml`
///
/// Defaults to `true` when the header is absent (`None`). Malformed headers
/// and binary media types return `false`.
pub(crate) fn is_text_content_type(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else {
        return true;
    };

    let essence = ct.split(';').next().unwrap_or("").trim_ascii();
    let Some((mime_type, subtype)) = essence.split_once('/') else {
        return false;
    };

    if !is_mime_token(mime_type) || !is_mime_token(subtype) {
        return false;
    }

    if mime_type.eq_ignore_ascii_case("text") {
        return true;
    }

    if mime_type.eq_ignore_ascii_case("application")
        && (subtype.eq_ignore_ascii_case("json")
            || subtype.eq_ignore_ascii_case("xml")
            || subtype.eq_ignore_ascii_case("xhtml+xml")
            || subtype.eq_ignore_ascii_case("javascript")
            || subtype.eq_ignore_ascii_case("ecmascript")
            || subtype.eq_ignore_ascii_case("x-javascript")
            || subtype.eq_ignore_ascii_case("x-ecmascript"))
    {
        return true;
    }

    has_text_structured_suffix(subtype)
}

/// Classifies an optional HTTP `Content-Type` header value as text or binary.
///
/// Preserves the absent-header default (`None` -> `true`) while ensuring a
/// present header whose parameters contain non-ASCII bytes still classifies
/// from its ASCII MIME essence before `;` rather than falling back to the
/// absent-header default.
pub(crate) fn is_text_content_type_header(
    content_type: Option<&reqwest::header::HeaderValue>,
) -> bool {
    let Some(value) = content_type else {
        return is_text_content_type(None);
    };

    match value.to_str() {
        Ok(ct) => is_text_content_type(Some(ct)),
        Err(_) => value
            .as_bytes()
            .split(|&b| b == b';')
            .next()
            .and_then(|essence| std::str::from_utf8(essence).ok())
            .is_some_and(|essence| is_text_content_type(Some(essence))),
    }
}
