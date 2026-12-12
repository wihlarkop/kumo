pub mod autothrottle;
pub mod default_headers;
pub mod proxy;
pub mod rate_limit;
pub mod status_retry;
pub mod user_agent;

pub use autothrottle::AutoThrottle;
pub use default_headers::DefaultHeaders;
pub use proxy::{ProxyCircuitSnapshot, ProxyCircuitState, ProxyHealthSnapshot, ProxyRotator};
pub use rate_limit::RateLimiter;
pub use status_retry::StatusRetry;
pub use user_agent::UserAgentRotator;

use crate::{error::KumoError, extract::Response};
use reqwest::{
    Method,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use std::{
    sync::Arc,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

/// Shared selection strategy used by `UserAgentRotator` and `ProxyRotator`.
pub(super) enum RotationStrategy {
    RoundRobin(AtomicUsize),
    Random(AtomicUsize),
}

impl Clone for RotationStrategy {
    fn clone(&self) -> Self {
        match self {
            Self::RoundRobin(counter) => {
                Self::RoundRobin(AtomicUsize::new(counter.load(Ordering::Relaxed)))
            }
            Self::Random(state) => Self::Random(AtomicUsize::new(state.load(Ordering::Relaxed))),
        }
    }
}

impl RotationStrategy {
    pub(super) fn round_robin() -> Self {
        Self::RoundRobin(AtomicUsize::new(0))
    }

    pub(super) fn random() -> Self {
        use std::time::{SystemTime, UNIX_EPOCH};
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as usize)
            .unwrap_or(42);
        Self::Random(AtomicUsize::new(seed | 1))
    }

    /// Return the index to use from a list of length `len`.
    pub(super) fn pick_index(&self, len: usize) -> usize {
        match self {
            Self::RoundRobin(counter) => counter.fetch_add(1, Ordering::Relaxed) % len,
            Self::Random(state) => {
                // XorShift pseudo-random — no external dependency needed.
                let mut x = state.load(Ordering::Relaxed);
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                state.store(x, Ordering::Relaxed);
                x % len
            }
        }
    }
}

/// A fetch-time HTTP request, passed through middleware before fetching.
pub struct FetchRequest {
    url: String,
    proxy_assignment: Option<proxy::ProxyAssignmentGuard>,
    managed_identity: Option<String>,
    retry_hint: Option<std::sync::Mutex<Option<Duration>>>,
    pub method: Method,
    pub headers: HeaderMap,
    pub body: Option<Vec<u8>>,
    pub depth: usize,
    /// Proxy URL set by `ProxyRotator` middleware (e.g. `"http://user:pass@host:port"`).
    /// The `HttpFetcher` reads this field to route the request through the specified proxy.
    pub proxy: Option<String>,
}

impl FetchRequest {
    pub fn new(url: impl Into<String>, depth: usize) -> Self {
        Self {
            url: url.into(),
            proxy_assignment: None,
            managed_identity: None,
            retry_hint: None,
            method: Method::GET,
            headers: HeaderMap::new(),
            body: None,
            depth,
            proxy: None,
        }
    }

    /// The URL this request will fetch.
    pub fn url(&self) -> &str {
        &self.url
    }

    fn proxy_assignment(&self) -> Option<&proxy::ProxyAssignmentGuard> {
        self.proxy_assignment.as_ref()
    }

    fn set_proxy_assignment(&mut self, assignment: Option<proxy::ProxyAssignmentGuard>) {
        self.proxy_assignment = assignment;
    }

    pub(crate) fn set_managed_identity(&mut self, original_url: &str) {
        if self.managed_identity.is_none() {
            self.managed_identity = Some(original_url.to_owned());
            if let Some(assignment) = &self.proxy_assignment {
                assignment.disable_url_matching();
            }
        }
    }

    pub(crate) fn managed_identity(&self) -> Option<&str> {
        self.managed_identity.as_deref()
    }

    /// Enable per-attempt retry hint capture for the engine-owned fetch path.
    pub(crate) fn enable_retry_hint(&mut self) {
        self.retry_hint = Some(std::sync::Mutex::new(None));
    }

    pub(crate) fn retry_hint_enabled(&self) -> bool {
        self.retry_hint.is_some()
    }

    /// Record a delay hint on the current fetch attempt, if capture is enabled.
    pub(crate) fn record_retry_hint(&self, delay: Duration) -> bool {
        let Some(hint) = &self.retry_hint else {
            return false;
        };
        *hint.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(delay);
        true
    }

    /// Take the retry hint recorded for this fetch attempt.
    pub(crate) fn take_retry_hint(&self) -> Option<Duration> {
        self.retry_hint.as_ref().and_then(|hint| {
            hint.lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
        })
    }

    pub(crate) fn validate_proxy_assignment(&mut self) {
        if self
            .proxy_assignment
            .as_ref()
            .is_some_and(|assignment| !assignment.is_for(self.proxy.as_deref()))
        {
            self.proxy_assignment = None;
        }
    }

    pub(crate) fn restore_managed_identity(&mut self) {
        if let Some(url) = &self.managed_identity {
            self.url.clone_from(url);
        }
    }

    /// Mutable access to headers before the request is fetched.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.headers
    }

    /// Set or replace one header before the request is fetched.
    pub fn header(&mut self, name: HeaderName, value: HeaderValue) -> &mut Self {
        self.headers.insert(name, value);
        self
    }

    pub(crate) fn from_crawl_request(request: &crate::request::CrawlRequest, depth: usize) -> Self {
        Self {
            url: request.url().to_string(),
            proxy_assignment: None,
            managed_identity: None,
            retry_hint: None,
            method: request.method_ref().clone(),
            headers: request.headers().clone(),
            body: request.body_bytes().map(ToOwned::to_owned),
            depth,
            proxy: None,
        }
    }
}

/// Wraps the fetch cycle with pre/post-request hooks.
/// Multiple middleware are applied in registration order.
#[async_trait::async_trait]
pub trait Middleware: Send + Sync {
    /// Called before the HTTP request is sent.
    /// Modify `request` in place (e.g., inject headers, enforce rate limits).
    async fn before_request(&self, request: &mut FetchRequest) -> Result<(), KumoError>;

    /// Called after a successful HTTP response.
    /// Modify `response` in place, or return an error to trigger the spider's error policy.
    async fn after_response(&self, _response: &mut Response) -> Result<(), KumoError> {
        Ok(())
    }

    /// Called after a successful HTTP response with its originating request.
    ///
    /// The default delegates to [`Middleware::after_response`] so existing
    /// middleware implementations remain compatible.
    async fn after_response_with_request(
        &self,
        _request: &FetchRequest,
        response: &mut Response,
    ) -> Result<(), KumoError> {
        self.after_response(response).await
    }

    /// Called when one fetch attempt fails before producing a response.
    ///
    /// Unlike [`Middleware::on_error`], this runs for each failed fetch attempt,
    /// including attempts that the engine may retry. The default does nothing.
    async fn on_fetch_error(&self, _request: &FetchRequest, _error: &KumoError) {}

    /// Called when a URL permanently fails (after all retries are exhausted).
    /// Use this to log failures, mark proxies as bad, emit metrics, etc.
    /// Default implementation does nothing.
    async fn on_error(&self, _url: &str, _error: &KumoError) {}

    /// Optional retry delay hint for an error observed by this middleware.
    ///
    /// Middleware can use this to pass server-provided backoff information,
    /// such as `Retry-After`, to the engine without changing `KumoError`.
    fn retry_delay(&self, _url: &str, _error: &KumoError) -> Option<Duration> {
        None
    }
}

/// Resolve the first retry delay in registration order for one engine attempt.
///
/// The attempt-local hint is associated with the middleware index that
/// produced the failing response. `StatusRetry` suppresses its legacy URL/status
/// lookup while this synchronous engine lookup is active.
pub(crate) fn retry_delay_for_attempt(
    middleware: &[Arc<dyn Middleware>],
    url: &str,
    error: &KumoError,
    hint: Option<(usize, Duration)>,
) -> Option<Duration> {
    for (index, middleware) in middleware.iter().enumerate() {
        let delay = status_retry::with_engine_retry_delay_lookup(index, hint, || {
            middleware.retry_delay(url, error)
        });
        if delay.is_some() {
            return delay;
        }
    }
    None
}
