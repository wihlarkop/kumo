use async_trait::async_trait;
use regex::Regex;

use crate::{error::KumoError, extract::Response};

use super::{FetchRequest, Middleware};
use reqwest::header::{HeaderValue, RETRY_AFTER};
use std::{
    cell::Cell,
    collections::HashMap,
    sync::Mutex,
    time::{Duration, SystemTime},
};

#[derive(Clone, Copy)]
struct EngineRetryDelayLookup {
    middleware_index: usize,
    hint: Option<(usize, Duration)>,
}

thread_local! {
    static ENGINE_RETRY_DELAY_LOOKUP: Cell<Option<EngineRetryDelayLookup>> = const {
        Cell::new(None)
    };
}

/// Run one synchronous middleware delay hook with the engine-attempt context.
/// The previous context is restored even if a custom hook panics.
pub(super) fn with_engine_retry_delay_lookup<T>(
    middleware_index: usize,
    hint: Option<(usize, Duration)>,
    callback: impl FnOnce() -> T,
) -> T {
    let previous = ENGINE_RETRY_DELAY_LOOKUP.with(|context| {
        context.replace(Some(EngineRetryDelayLookup {
            middleware_index,
            hint,
        }))
    });

    struct Restore(Option<EngineRetryDelayLookup>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ENGINE_RETRY_DELAY_LOOKUP.with(|context| context.set(self.0));
        }
    }

    let _restore = Restore(previous);
    callback()
}

fn engine_retry_delay_hint() -> Option<Option<Duration>> {
    ENGINE_RETRY_DELAY_LOOKUP.with(|context| {
        context.get().map(|lookup| {
            lookup
                .hint
                .filter(|(index, _)| *index == lookup.middleware_index)
                .map(|(_, delay)| delay)
        })
    })
}

/// Default HTTP status codes that should trigger an automatic retry.
const DEFAULT_RETRY_CODES: &[u16] = &[429, 500, 502, 503, 504];

/// Middleware that turns error HTTP status codes into `KumoError::HttpStatus`,
/// causing the engine's exponential-backoff retry loop to re-fetch the URL.
///
/// By default retries on 429, 500, 502, 503, and 504. Call `.for_pattern()`
/// to configure per-URL-pattern codes that override the global set.
///
/// # Examples
///
/// Default - retry the standard transient codes for every URL:
/// ```rust,ignore
/// .middleware(StatusRetry::new())
/// ```
///
/// Per-pattern - retry 404 on dynamic API paths, never retry static assets:
/// ```rust,ignore
/// .middleware(
///     StatusRetry::new()
///         .for_pattern(r"^https://api\.example\.com/", vec![404, 500, 503])
///         .for_pattern(r"\.(js|css|png|jpg|woff2?)$", vec![])
/// )
/// ```
pub struct StatusRetry {
    codes: Vec<u16>,
    patterns: Vec<(Regex, Vec<u16>)>,
    retry_after: Mutex<HashMap<(String, u16), Duration>>,
}

impl StatusRetry {
    /// Retry on the default set of codes: 429, 500, 502, 503, 504.
    pub fn new() -> Self {
        Self {
            codes: DEFAULT_RETRY_CODES.to_vec(),
            patterns: Vec::new(),
            retry_after: Mutex::new(HashMap::new()),
        }
    }

    /// Retry on a custom global set of status codes (no per-URL patterns).
    pub fn with_codes(codes: Vec<u16>) -> Self {
        Self {
            codes,
            patterns: Vec::new(),
            retry_after: Mutex::new(HashMap::new()),
        }
    }

    /// Add a per-URL pattern rule.
    ///
    /// The first matching pattern wins. If `codes` is empty, matching URLs
    /// are never retried regardless of status (opt-out). If no pattern
    /// matches a URL, the global `codes` apply.
    ///
    /// `pattern` is a regular expression matched against the full URL.
    /// Panics if `pattern` is not a valid regex.
    pub fn for_pattern(mut self, pattern: &str, codes: Vec<u16>) -> Self {
        let re = Regex::new(pattern)
            .unwrap_or_else(|e| panic!("invalid StatusRetry pattern '{pattern}': {e}"));
        self.patterns.push((re, codes));
        self
    }

    fn error_for_response(&self, response: &Response, url: &str) -> KumoError {
        self.record_retry_after(response, url);
        KumoError::HttpStatus {
            status: response.status(),
            url: url.to_string(),
        }
    }

    fn record_retry_after(&self, response: &Response, url: &str) {
        let key = (url.to_string(), response.status());
        let delay = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after);
        let mut retry_after = self
            .retry_after
            .lock()
            .expect("status retry delay mutex poisoned");

        if let Some(delay) = delay {
            retry_after.insert(key, delay);
        } else {
            retry_after.remove(&key);
        }
    }
}

pub(crate) fn parse_retry_after(value: &HeaderValue) -> Option<Duration> {
    let value = value.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }

    let retry_at = httpdate::parse_http_date(value).ok()?;
    match retry_at.duration_since(SystemTime::now()) {
        Ok(delay) => Some(delay),
        Err(_) => Some(Duration::ZERO),
    }
}

impl std::fmt::Debug for StatusRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusRetry")
            .field("global_codes", &self.codes)
            .field("pattern_rules", &self.patterns.len())
            .field(
                "retry_after_hints",
                &self.retry_after.lock().map(|hints| hints.len()).ok(),
            )
            .finish()
    }
}

impl Default for StatusRetry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Middleware for StatusRetry {
    async fn before_request(&self, _request: &mut FetchRequest) -> Result<(), KumoError> {
        Ok(())
    }

    async fn after_response(&self, response: &mut Response) -> Result<(), KumoError> {
        self.check_response(response, response.url())
    }

    async fn after_response_with_request(
        &self,
        request: &FetchRequest,
        response: &mut Response,
    ) -> Result<(), KumoError> {
        let url = request.managed_identity().unwrap_or_else(|| response.url());
        if request.retry_hint_enabled() {
            self.check_response_with_attempt_hint(request, response, url)
        } else {
            self.check_response(response, url)
        }
    }

    fn retry_delay(&self, _url: &str, error: &KumoError) -> Option<Duration> {
        let KumoError::HttpStatus { status, url } = error else {
            return None;
        };

        if let Some(hint) = engine_retry_delay_hint() {
            return hint;
        }

        self.retry_after
            .lock()
            .expect("status retry delay mutex poisoned")
            .remove(&(url.clone(), *status))
    }
}

impl StatusRetry {
    fn should_retry(&self, status: u16, url: &str) -> bool {
        // Pattern rules are checked first; the first matching pattern wins.
        for (pattern, codes) in &self.patterns {
            if pattern.is_match(url) {
                return codes.contains(&status);
            }
        }
        self.codes.contains(&status)
    }

    fn check_response(&self, response: &Response, url: &str) -> Result<(), KumoError> {
        if self.should_retry(response.status(), url) {
            Err(self.error_for_response(response, url))
        } else {
            Ok(())
        }
    }

    fn check_response_with_attempt_hint(
        &self,
        request: &FetchRequest,
        response: &Response,
        url: &str,
    ) -> Result<(), KumoError> {
        if !self.should_retry(response.status(), url) {
            return Ok(());
        }

        if let Some(delay) = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(parse_retry_after)
        {
            request.record_retry_hint(delay);
        }

        Err(KumoError::HttpStatus {
            status: response.status(),
            url: url.to_string(),
        })
    }
}
