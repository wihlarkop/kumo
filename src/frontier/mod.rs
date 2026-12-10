pub mod memory;

#[cfg(feature = "persistence")]
pub mod file;

#[cfg(feature = "redis-frontier")]
pub mod redis_frontier;

pub use memory::MemoryFrontier;

#[cfg(feature = "persistence")]
pub use file::{FileFrontier, FileFrontierState};

#[cfg(feature = "redis-frontier")]
pub use redis_frontier::RedisFrontier;

use std::{
    fmt,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime},
};

use crate::error::KumoError;
use crate::request::{CrawlRequest, FrontierRequest};

static EPHEMERAL_LEASE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Identifier for a leased frontier request.
///
/// Durable frontier implementations may persist this value and use it to ack,
/// release, or dead-letter an in-flight request. The default frontier lease
/// implementation creates ephemeral IDs and keeps the current pop-only
/// semantics.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrontierLeaseId(String);

impl FrontierLeaseId {
    /// Create a lease ID from a stable string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Return the lease ID as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FrontierLeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A request that has been leased from a frontier for in-flight processing.
#[derive(Debug, Clone)]
pub struct FrontierLease {
    id: FrontierLeaseId,
    request: FrontierRequest,
    expires_at: Option<SystemTime>,
    delivery_count: u32,
}

impl FrontierLease {
    /// Create a durable lease record.
    pub fn new(
        id: FrontierLeaseId,
        request: FrontierRequest,
        expires_at: Option<SystemTime>,
        delivery_count: u32,
    ) -> Self {
        Self {
            id,
            request,
            expires_at,
            delivery_count,
        }
    }

    /// Create an ephemeral lease from a popped request.
    ///
    /// This is used by the default [`Frontier::lease_request`] implementation
    /// so existing frontiers retain current behavior until they opt into
    /// durable lease storage.
    pub fn ephemeral(request: FrontierRequest, ttl: Duration) -> Self {
        let sequence = EPHEMERAL_LEASE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self::new(
            FrontierLeaseId::new(format!("ephemeral-{sequence}")),
            request,
            Some(SystemTime::now() + ttl),
            1,
        )
    }

    /// Lease identifier used for ack, release, and dead-letter operations.
    pub fn id(&self) -> &FrontierLeaseId {
        &self.id
    }

    /// The leased request.
    pub fn request(&self) -> &FrontierRequest {
        &self.request
    }

    /// Consume the lease and return the request.
    pub fn into_request(self) -> FrontierRequest {
        self.request
    }

    /// When the lease should be considered expired.
    pub fn expires_at(&self) -> Option<SystemTime> {
        self.expires_at
    }

    /// Number of times this request has been delivered by the frontier.
    pub fn delivery_count(&self) -> u32 {
        self.delivery_count
    }
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
#[derive(Debug, Clone)]
struct SharedStoreError(std::sync::Arc<KumoError>);

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl fmt::Display for SharedStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(source) = std::error::Error::source(self.0.as_ref()) {
            fmt::Display::fmt(source, f)
        } else {
            fmt::Display::fmt(self.0.as_ref(), f)
        }
    }
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl std::error::Error for SharedStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(self.0.as_ref())
    }
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
#[derive(Debug)]
struct LatchedMessageError(String);

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl fmt::Display for LatchedMessageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl std::error::Error for LatchedMessageError {}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
enum LatchedDetail {
    Owned(std::sync::Arc<KumoError>),
    Summary { context: String, message: String },
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl LatchedDetail {
    fn to_kumo_error(&self) -> KumoError {
        match self {
            Self::Owned(err) => {
                let context = match err.as_ref() {
                    KumoError::Store { context, .. } => context.clone(),
                    _ => "frontier backend failure".to_string(),
                };
                KumoError::store(context, SharedStoreError(std::sync::Arc::clone(err)))
            }
            Self::Summary { context, message } => {
                KumoError::store(context.clone(), LatchedMessageError(message.clone()))
            }
        }
    }
}

/// Synchronized, non-consuming health latch for durable frontier backends.
///
/// Tracks the first unreported backend/persistence failure without performing
/// proactive I/O on [`Frontier::check_health`].
#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
pub(crate) struct HealthLatch {
    has_error: std::sync::atomic::AtomicBool,
    error: std::sync::Mutex<Option<LatchedDetail>>,
}

#[cfg(any(feature = "persistence", feature = "redis-frontier"))]
impl HealthLatch {
    pub(crate) fn new() -> Self {
        Self {
            has_error: std::sync::atomic::AtomicBool::new(false),
            error: std::sync::Mutex::new(None),
        }
    }

    pub(crate) fn latch_owned(&self, err: KumoError) {
        let mut guard = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(LatchedDetail::Owned(std::sync::Arc::new(err)));
            self.has_error.store(true, Ordering::Release);
        }
    }

    pub(crate) fn latch_ref(&self, err: &KumoError) {
        let mut guard = self.error.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            let (context, message) = match err {
                KumoError::Store { context, source } => (context.clone(), source.to_string()),
                _ => ("frontier backend failure".to_string(), err.to_string()),
            };
            *guard = Some(LatchedDetail::Summary { context, message });
            self.has_error.store(true, Ordering::Release);
        }
    }

    pub(crate) fn check(&self) -> Result<(), KumoError> {
        if !self.has_error.load(Ordering::Acquire) {
            return Ok(());
        }
        let guard = self.error.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(detail) => Err(detail.to_kumo_error()),
            None => Ok(()),
        }
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn take_if_latched(&self) -> Option<KumoError> {
        if !self.has_error.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.error.lock().unwrap_or_else(|e| e.into_inner());
        let err = guard.take().map(|detail| detail.to_kumo_error());
        self.has_error.store(false, Ordering::Release);
        err
    }
}

/// Reason a leased request was moved to a dead-letter queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadLetterReason {
    /// The request exhausted retry capacity.
    RetryExhausted,
    /// The request failed permanently.
    Failed,
    /// The crawl was interrupted before the request could complete.
    Interrupted,
    /// Application-specific reason.
    Custom(String),
}

impl DeadLetterReason {
    /// Return a stable label for reports and storage.
    pub fn as_str(&self) -> &str {
        match self {
            Self::RetryExhausted => "retry_exhausted",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Custom(reason) => reason.as_str(),
        }
    }
}

/// URL queue with deduplication. The frontier drives the crawl loop.
#[async_trait::async_trait]
pub trait Frontier: Send + Sync {
    /// Enqueue a URL if it has not been seen before.
    /// Returns `true` if added, `false` if it was a duplicate.
    async fn push(&self, url: String, depth: usize) -> bool;

    /// Enqueue a URL unconditionally, bypassing the deduplication filter.
    /// Used by `ErrorPolicy::Retry` to re-queue a URL that previously failed.
    /// `retry_count` tracks how many times this URL has been retried.
    async fn push_force(&self, url: String, depth: usize, retry_count: u32);

    /// Dequeue the next URL. Returns `None` if the queue is currently empty.
    async fn pop(&self) -> Option<(String, usize, u32)>;

    /// Enqueue a crawl request if it has not been seen before.
    async fn push_request(&self, request: CrawlRequest, depth: usize) -> bool {
        self.push(request.url().to_string(), depth).await
    }

    /// Enqueue a crawl request unconditionally, bypassing deduplication.
    async fn push_request_force(&self, queued: FrontierRequest) {
        self.push_force(
            queued.request.url().to_string(),
            queued.depth,
            queued.retry_count,
        )
        .await;
    }

    /// Dequeue the next crawl request.
    async fn pop_request(&self) -> Option<FrontierRequest> {
        self.pop().await.map(|(url, depth, retry_count)| {
            FrontierRequest::new(CrawlRequest::get(url), depth, retry_count)
        })
    }

    /// Lease the next crawl request for in-flight processing.
    ///
    /// The default implementation preserves current frontier semantics by
    /// popping a request and wrapping it in an ephemeral lease. Durable
    /// frontiers can override this to move the request into persisted
    /// in-flight state until it is acked, released, or dead-lettered.
    async fn lease_request(&self, ttl: Duration) -> Option<FrontierLease> {
        self.pop_request()
            .await
            .map(|request| FrontierLease::ephemeral(request, ttl))
    }

    /// Lease the next crawl request for in-flight processing, propagating
    /// backend or persistence errors instead of collapsing them to `None`.
    ///
    /// The default implementation delegates to [`lease_request`](Self::lease_request),
    /// preserving compatibility with existing external [`Frontier`] implementations.
    async fn try_lease_request(&self, ttl: Duration) -> Result<Option<FrontierLease>, KumoError> {
        Ok(self.lease_request(ttl).await)
    }

    /// Inspect latched health state from prior non-`Result` [`Frontier`]
    /// operations (`push`, `push_request`, `push_force`, `push_request_force`,
    /// `pop`, `pop_request`, `lease_request`, `len`, `is_empty`, and
    /// `next_ready_delay`).
    ///
    /// Implementations MUST NOT perform proactive disk or network probe I/O in
    /// this method, and inspecting health MUST NOT clear an unreported error.
    ///
    /// The default implementation returns `Ok(())`.
    async fn check_health(&self) -> Result<(), KumoError> {
        Ok(())
    }

    /// Mark a leased request as completed.
    ///
    /// Default frontiers use ephemeral leases and therefore have no durable
    /// state to clear.
    async fn ack_lease(&self, _lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        Ok(())
    }

    /// Return a leased request to the frontier for future delivery.
    ///
    /// Default frontiers use current pop semantics and cannot restore a request
    /// without a durable lease store, so this is a no-op unless overridden.
    async fn release_lease(&self, _lease_id: &FrontierLeaseId) -> Result<(), KumoError> {
        Ok(())
    }

    /// Move a leased request to a dead-letter queue.
    ///
    /// Default frontiers do not store dead letters. Durable frontiers can
    /// override this to persist terminal failures for audit or replay.
    async fn dead_letter(
        &self,
        _lease_id: &FrontierLeaseId,
        _reason: DeadLetterReason,
    ) -> Result<(), KumoError> {
        Ok(())
    }

    /// Whether this frontier persists leased in-flight requests.
    ///
    /// The scheduler only uses [`lease_request`](Self::lease_request) when this
    /// returns `true`; otherwise it keeps the existing pop/requeue behavior so
    /// legacy frontiers do not lose deferred requests.
    fn supports_leases(&self) -> bool {
        false
    }

    /// Duration until the next hidden/delayed request can become ready.
    ///
    /// Frontiers that keep delayed requests outside the normal pending queue
    /// can override this so the scheduler sleeps instead of treating the
    /// frontier as exhausted. Frontiers that store delayed requests in their
    /// regular queue can keep the default.
    async fn next_ready_delay(&self) -> Option<Duration> {
        None
    }

    /// Number of URLs waiting in the queue.
    async fn len(&self) -> usize;

    /// Returns `true` if the queue is empty.
    async fn is_empty(&self) -> bool {
        self.len().await == 0
    }

    /// Flush any pending frontier state to durable storage.
    async fn flush(&self) -> Result<(), KumoError> {
        Ok(())
    }
}
