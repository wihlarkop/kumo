use std::{sync::Arc, time::Duration};

use crate::{
    error::KumoError,
    fetch::Fetcher,
    frontier::{Frontier, memory::DEFAULT_EXPECTED_URLS},
    logging::target,
    middleware::Middleware,
    pipeline::Pipeline,
    spider::Spider,
    store::ItemStore,
};

use super::erased::{ErasedSpider, SpiderErased};

#[cfg(feature = "browser")]
use crate::fetch::{BrowserConfig, BrowserFallbackConfig};

type FrontierOverride = Option<Arc<dyn Frontier>>;

/// Fluent builder for configuring and launching a crawl.
///
/// # Example
/// ```rust,no_run
/// use kumo::prelude::*;
///
/// async fn crawl(spider: impl Spider + 'static) -> Result<CrawlStats, KumoError> {
///     let store = JsonlStore::new("items.jsonl")?;
///     CrawlEngine::builder()
///         .concurrency(8)
///         .middleware(DefaultHeaders::new().user_agent("my-crawler/1.0"))
///         .store(store)
///         .run(spider)
///         .await
/// }
/// ```
pub struct CrawlEngine {
    pub(super) concurrency: usize,
    pub(super) middleware: Vec<Arc<dyn Middleware>>,
    pub(super) pipelines: Vec<Arc<dyn Pipeline>>,
    pub(super) store: Option<Arc<dyn ItemStore>>,
    supported_durable_store: bool,
    pub(super) store_buffer: Option<crate::store::StoreBufferConfig>,
    pub(super) respect_robots: bool,
    pub(super) retry_policy: crate::retry::RetryPolicy,
    pub(super) politeness_policy: crate::scheduler::PolitenessPolicy,
    pub(super) fingerprint_policy: crate::scheduler::FingerprintPolicy,
    pub(super) frontier: FrontierOverride,
    supported_lease_frontier: bool,
    /// Expected unique URL count for Bloom filter sizing (default: 1_000_000).
    pub(super) max_urls: usize,
    pub(super) robots_ttl: Duration,
    pub(super) metrics_interval: Option<Duration>,
    pub(super) stats_checkpoint: Option<crate::StatsCheckpointConfig>,
    pub(super) stream_buffer: usize,
    pub(super) events: Option<crate::events::EventEmitter>,
    pub(super) hooks: Vec<Arc<dyn crate::hooks::CrawlHook>>,
    pub(super) hook_error_policy: crate::hooks::HookErrorPolicy,
    pub(super) request_timeout: Option<Duration>,
    pub(super) response_read_timeout: Option<Duration>,
    pub(super) max_response_bytes: Option<usize>,
    pub(super) max_pages: Option<u64>,
    pub(super) max_items: Option<u64>,
    pub(super) max_duration: Option<Duration>,
    pub(super) max_errors: Option<u64>,
    pub(super) spiders: Vec<Arc<dyn ErasedSpider>>,
    pub(super) fetcher_override: Option<Arc<dyn Fetcher>>,
    pub(super) cache_dir: Option<std::path::PathBuf>,
    pub(super) cache_ttl: Option<Duration>,
    pub(super) http_client_builder:
        Option<Box<dyn FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send>>,
    pub(super) stream_cancelled: Option<Arc<super::stream::StreamCancellation>>,
    pub(super) stream_sender: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    #[cfg(feature = "browser")]
    pub(super) browser: Option<BrowserConfig>,
    #[cfg(feature = "browser")]
    pub(super) browser_fallback: Option<BrowserFallbackConfig>,
    #[cfg(feature = "stealth")]
    pub(super) stealth_profile: Option<crate::fetch::StealthProfile>,
}

impl Default for CrawlEngine {
    fn default() -> Self {
        Self {
            concurrency: 8,
            middleware: Vec::new(),
            store: None,
            supported_durable_store: false,
            store_buffer: None,
            respect_robots: true,
            pipelines: Vec::new(),
            frontier: None,
            supported_lease_frontier: false,
            retry_policy: crate::retry::RetryPolicy::new(0),
            politeness_policy: crate::scheduler::PolitenessPolicy::default(),
            fingerprint_policy: crate::scheduler::FingerprintPolicy::default(),
            max_urls: DEFAULT_EXPECTED_URLS,
            robots_ttl: Duration::from_secs(24 * 60 * 60),
            metrics_interval: None,
            stats_checkpoint: None,
            stream_buffer: 100,
            events: None,
            hooks: Vec::new(),
            hook_error_policy: crate::hooks::HookErrorPolicy::default(),
            request_timeout: None,
            response_read_timeout: None,
            max_response_bytes: None,
            max_pages: None,
            max_items: None,
            max_duration: None,
            max_errors: None,
            spiders: Vec::new(),
            fetcher_override: None,
            cache_dir: None,
            cache_ttl: None,
            http_client_builder: None,
            stream_cancelled: None,
            stream_sender: None,
            #[cfg(feature = "browser")]
            browser: None,
            #[cfg(feature = "browser")]
            browser_fallback: None,
            #[cfg(feature = "stealth")]
            stealth_profile: None,
        }
    }
}

impl CrawlEngine {
    /// Begin building a new engine. Defaults: concurrency=8, StdoutStore, no delay.
    pub fn builder() -> Self {
        Self::default()
    }

    /// Set the maximum number of concurrent in-flight requests across the engine (default: 8).
    ///
    /// Passing `0` is normalized to `1` (with a warning log) so the crawl can always make forward
    /// progress.
    pub fn concurrency(mut self, n: usize) -> Self {
        if n == 0 {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.invalid_concurrency",
                requested = 0usize,
                effective = 1usize,
                "CrawlEngine::concurrency(0) is invalid; clamping global concurrency to 1."
            );
            self.concurrency = 1;
        } else {
            self.concurrency = n;
        }
        self
    }

    /// Register a middleware (applied in registration order).
    pub fn middleware(mut self, mw: impl Middleware + 'static) -> Self {
        self.middleware.push(Arc::new(mw));
        self
    }

    /// Register an item pipeline stage (applied in registration order before the store).
    pub fn pipeline(mut self, p: impl Pipeline + 'static) -> Self {
        self.pipelines.push(Arc::new(p));
        self
    }

    /// Use a custom frontier (e.g. `FileFrontier`) instead of the default in-memory frontier.
    ///
    /// [`run_all`](CrawlEngine::run_all) requires its per-spider in-memory frontiers and
    /// returns an unsupported-configuration error when this option is set.
    /// Lease-backed [`run`](Self::run) requires an approved concrete frontier and SQL store.
    pub fn frontier(mut self, f: impl Frontier + 'static) -> Self {
        self.supported_lease_frontier = false;
        #[cfg(feature = "persistence")]
        {
            self.supported_lease_frontier |= std::any::Any::type_id(&f)
                == std::any::TypeId::of::<crate::frontier::FileFrontier>();
        }
        #[cfg(feature = "redis-frontier")]
        {
            self.supported_lease_frontier |= std::any::Any::type_id(&f)
                == std::any::TypeId::of::<crate::frontier::RedisFrontier>();
        }
        self.frontier = Some(Arc::new(f));
        self
    }

    /// Set the output store. Defaults to `StdoutStore` if not called.
    pub fn store(mut self, store: impl ItemStore + 'static) -> Self {
        self.supported_durable_store = false;
        #[cfg(feature = "postgres")]
        {
            self.supported_durable_store |= std::any::Any::type_id(&store)
                == std::any::TypeId::of::<crate::store::PostgresStore>();
        }
        #[cfg(feature = "sqlite")]
        {
            self.supported_durable_store |= std::any::Any::type_id(&store)
                == std::any::TypeId::of::<crate::store::SqliteStore>();
        }
        self.store = Some(Arc::new(store));
        self
    }

    pub(super) fn validate_durable_pairing(&self, streaming: bool) -> Result<bool, KumoError> {
        if !self
            .frontier
            .as_ref()
            .is_some_and(|frontier| frontier.supports_leases())
        {
            return Ok(false);
        }
        let reason = if streaming {
            "ItemStream cannot commit durable output. Use run() with a concrete PostgresStore or SqliteStore and a built-in FileFrontier or RedisFrontier, or use a non-lease frontier with stream()."
        } else if !self.supported_lease_frontier {
            "This lease-enabled frontier is unsupported. Use the built-in FileFrontier or RedisFrontier, or a non-lease frontier."
        } else if !self.supported_durable_store {
            "A lease-backed crawl requires a concrete PostgresStore or SqliteStore. Enable the corresponding feature and configure .store(...), or use a non-lease frontier."
        } else {
            return Ok(true);
        };
        Err(KumoError::store(
            "unsupported durable crawl configuration",
            std::io::Error::new(std::io::ErrorKind::InvalidInput, reason),
        ))
    }

    /// Enable a bounded asynchronous store buffer.
    ///
    /// Accepted items are queued into a background writer. When the queue is
    /// full, request tasks wait for capacity, making slow stores visible as
    /// backpressure instead of unbounded memory growth. `batch_size` controls
    /// how many queued items are passed to `ItemStore::store_many` at once.
    ///
    /// Passing `0` for `queue_capacity` or `batch_size` is clamped to `1`.
    ///
    /// Defaults keep direct store writes. Call this only when you want the
    /// crawler to decouple parsing from slower item persistence.
    pub fn store_buffer(mut self, queue_capacity: usize, batch_size: usize) -> Self {
        self.store_buffer = Some(crate::store::StoreBufferConfig::new(
            queue_capacity,
            batch_size,
        ));
        self
    }

    /// Enable a bounded asynchronous store buffer with explicit configuration.
    ///
    /// Use this when you want to make the store failure policy explicit. The
    /// default policy is [`StoreFailurePolicy::Abort`], which preserves store
    /// errors instead of silently dropping accepted items. Zero `queue_capacity`
    /// or `batch_size` values in `config` are clamped to `1` when the buffer is
    /// constructed.
    ///
    /// [`StoreFailurePolicy::Abort`]: crate::store::StoreFailurePolicy::Abort
    pub fn store_buffer_config(mut self, config: crate::store::StoreBufferConfig) -> Self {
        self.store_buffer = Some(config);
        self
    }

    /// Insert a fixed delay between requests (applied per task, not globally).
    pub fn crawl_delay(mut self, delay: Duration) -> Self {
        self.politeness_policy = self.politeness_policy.per_domain_delay(delay);
        self
    }

    /// Configure production crawl politeness such as per-domain concurrency and delay.
    pub fn politeness(mut self, policy: crate::scheduler::PolitenessPolicy) -> Self {
        self.politeness_policy = policy;
        self
    }

    /// Configure request fingerprinting used for scheduler/frontier deduplication.
    pub fn fingerprint_policy(mut self, policy: crate::scheduler::FingerprintPolicy) -> Self {
        self.fingerprint_policy = policy;
        self
    }

    /// Set a retry policy with full control over attempts, delay, jitter, and status filtering.
    ///
    /// # Example
    /// ```rust,ignore
    /// .retry_policy(
    ///     RetryPolicy::new(3)
    ///         .base_delay(Duration::from_millis(200))
    ///         .max_delay(Duration::from_secs(30))
    ///         .jitter(true)
    ///         .on_status(429)
    ///         .on_status(503),
    /// )
    /// ```
    pub fn retry_policy(mut self, policy: crate::retry::RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    /// Convenience wrapper: retry up to `max_attempts` times with exponential backoff
    /// starting at `base_delay`. Retries on any transient HTTP or network error.
    pub fn retry(mut self, max_attempts: u32, base_delay: Duration) -> Self {
        self.retry_policy = crate::retry::RetryPolicy::new(max_attempts).base_delay(base_delay);
        self
    }

    /// Whether to respect robots.txt (default: true).
    pub fn respect_robots_txt(mut self, v: bool) -> Self {
        self.respect_robots = v;
        self
    }

    /// Emit a `tracing::info!` stats snapshot every `interval` during the crawl.
    /// Useful for monitoring long-running crawls without an external metrics system.
    pub fn metrics_interval(mut self, interval: Duration) -> Self {
        self.metrics_interval = Some(interval);
        self
    }

    /// Write `CrawlReport` JSON checkpoints during the crawl and at shutdown.
    ///
    /// The default interval is 30 seconds. Use
    /// [`stats_checkpoint_interval`](Self::stats_checkpoint_interval) for a
    /// custom cadence.
    pub fn stats_checkpoint(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.stats_checkpoint = Some(crate::StatsCheckpointConfig::new(path));
        self
    }

    /// Write `CrawlReport` JSON checkpoints at a custom interval.
    pub fn stats_checkpoint_interval(
        mut self,
        path: impl Into<std::path::PathBuf>,
        interval: Duration,
    ) -> Self {
        self.stats_checkpoint = Some(crate::StatsCheckpointConfig::with_interval(path, interval));
        self
    }

    /// Send typed crawl lifecycle events to a caller-owned broadcast channel.
    ///
    /// Event delivery is best-effort. If there are no receivers or a receiver lags,
    /// the crawl continues normally.
    pub fn events(mut self, tx: tokio::sync::broadcast::Sender<crate::events::CrawlEvent>) -> Self {
        self.events = Some(crate::events::EventEmitter::new(tx));
        self
    }

    /// Register a crawl lifecycle hook.
    ///
    /// Hooks run in registration order. By default, hook failures are logged and
    /// the crawl continues; use [`hook_error_policy`](Self::hook_error_policy)
    /// to make hook failures abort the crawl.
    pub fn hook<H>(mut self, hook: H) -> Self
    where
        H: crate::hooks::CrawlHook + 'static,
    {
        self.hooks.push(Arc::new(hook));
        self
    }

    /// Register multiple crawl lifecycle hooks in iterator order.
    pub fn hooks<I, H>(mut self, hooks: I) -> Self
    where
        I: IntoIterator<Item = H>,
        H: crate::hooks::CrawlHook + 'static,
    {
        for hook in hooks {
            self.hooks.push(Arc::new(hook));
        }
        self
    }

    /// Configure how hook failures affect the crawl.
    pub fn hook_error_policy(mut self, policy: crate::hooks::HookErrorPolicy) -> Self {
        self.hook_error_policy = policy;
        self
    }

    /// Create a typed crawl event channel and attach it to the engine.
    ///
    /// Returns the configured engine and the receiving side of the channel.
    pub fn event_channel(
        mut self,
        capacity: usize,
    ) -> (
        Self,
        tokio::sync::broadcast::Receiver<crate::events::CrawlEvent>,
    ) {
        let capacity = capacity.max(1);
        let (tx, rx) = tokio::sync::broadcast::channel(capacity);
        self.events = Some(crate::events::EventEmitter::new(tx));
        (self, rx)
    }

    /// TTL for cached robots.txt entries (default: 24 hours).
    pub fn robots_ttl(mut self, ttl: Duration) -> Self {
        self.robots_ttl = ttl;
        self
    }

    /// Expected number of unique URLs this crawl will visit (default: 1_000_000).
    ///
    /// This is a sizing hint for the default [`MemoryFrontier`](crate::frontier::MemoryFrontier)
    /// deduplication Bloom filter (at a 0.1% target false-positive rate), not a
    /// hard cap on crawled pages — use [`max_pages`](Self::max_pages) to stop
    /// after a fixed page count. Set lower for small crawls to save memory, or
    /// higher for large crawls so the filter does not exceed its target capacity
    /// and experience an elevated false-positive skip rate.
    ///
    /// Passing `0` is normalized to the default `1_000_000` (with a warning log)
    /// to avoid a zero-capacity Bloom filter panic without undersizing the filter.
    pub fn max_urls(mut self, n: usize) -> Self {
        if n == 0 {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.invalid_max_urls",
                requested = 0usize,
                effective = DEFAULT_EXPECTED_URLS,
                "CrawlEngine::max_urls(0) is invalid; falling back to default expected URL capacity of 1_000_000."
            );
            self.max_urls = DEFAULT_EXPECTED_URLS;
        } else {
            self.max_urls = n;
        }
        self
    }

    /// Stop after crawling at least `max_pages` pages.
    ///
    /// In-flight requests are allowed to finish before the engine returns.
    pub fn max_pages(mut self, max_pages: u64) -> Self {
        self.max_pages = Some(max_pages);
        self
    }

    /// Stop after scraping at least `max_items` items.
    ///
    /// In-flight requests are allowed to finish before the engine returns.
    pub fn max_items(mut self, max_items: u64) -> Self {
        self.max_items = Some(max_items);
        self
    }

    /// Stop after the crawl has run for at least `max_duration`.
    ///
    /// In-flight requests are allowed to finish before the engine returns.
    pub fn max_duration(mut self, max_duration: Duration) -> Self {
        self.max_duration = Some(max_duration);
        self
    }

    /// Stop after at least `max_errors` permanent request failures.
    ///
    /// Retry attempts do not count as permanent errors until retries are exhausted.
    pub fn max_errors(mut self, max_errors: u64) -> Self {
        self.max_errors = Some(max_errors);
        self
    }

    /// Use a headless/headed browser to fetch pages instead of plain HTTP.
    /// Enables JavaScript rendering for SPAs (React, Vue, etc.).
    ///
    /// Requires the `browser` feature flag.
    #[cfg(feature = "browser")]
    pub fn browser(mut self, cfg: BrowserConfig) -> Self {
        self.browser = Some(cfg);
        self.browser_fallback = None;
        self
    }

    /// Fetch with plain HTTP first, then retry through a browser only when the
    /// HTTP body appears to require client-side rendering.
    ///
    /// Requires the `browser` feature flag.
    #[cfg(feature = "browser")]
    pub fn browser_fallback(mut self, cfg: BrowserConfig) -> Self {
        self.browser = None;
        self.browser_fallback = Some(BrowserFallbackConfig::new(cfg));
        self
    }

    /// Fetch with plain HTTP first, then retry through a browser when the
    /// supplied fallback detector matches the HTTP response.
    ///
    /// Requires the `browser` feature flag.
    #[cfg(feature = "browser")]
    pub fn browser_fallback_on(mut self, cfg: BrowserFallbackConfig) -> Self {
        self.browser = None;
        self.browser_fallback = Some(cfg);
        self
    }

    /// Register a spider for multi-spider execution via [`run_all`](Self::run_all).
    /// Each registered spider gets its own in-memory URL frontier. A custom frontier
    /// configured with [`frontier`](Self::frontier) is rejected before startup.
    pub fn add_spider<S: Spider + 'static>(mut self, spider: S) -> Self {
        self.spiders.push(Arc::new(SpiderErased(spider)));
        self
    }

    /// Use a custom fetcher instead of the default `HttpFetcher`.
    ///
    /// Primarily useful for testing - inject a [`MockFetcher`](crate::fetch::MockFetcher)
    /// to run spiders against predefined HTML without any network access.
    pub fn fetcher(mut self, f: impl Fetcher + 'static) -> Self {
        self.fetcher_override = Some(Arc::new(f));
        self
    }

    /// Cache eligible opaque fetcher responses to disk in `dir`.
    ///
    /// Cached responses can be reused during development. Managed standard HTTP
    /// bypasses this cache.
    /// Use `.cache_ttl()` to set an expiry duration.
    pub fn http_cache(mut self, dir: impl Into<std::path::PathBuf>) -> Result<Self, KumoError> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir).map_err(|e| KumoError::store("http cache", e))?;
        self.cache_dir = Some(dir);
        Ok(self)
    }

    /// Expire cached HTTP responses older than `ttl` (used with `.http_cache()`).
    /// Default: entries never expire.
    pub fn cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = Some(ttl);
        self
    }

    /// Customize the underlying `reqwest::Client` before it is built.
    ///
    /// Use this to set custom timeouts, DNS resolvers, TLS configuration, or
    /// any other reqwest option not exposed by the engine builder.
    ///
    /// Supplying this callback opts the engine into the opaque reqwest path.
    /// The client owns redirect handling and its timeout behavior.
    ///
    /// This callback configures the default reqwest client only. Lazily
    /// created per-proxy clients inherit Kumo's concurrency, request timeout,
    /// response read timeout, max response byte policy, User-Agent, cookie,
    /// and TCP keepalive policy, but arbitrary callback customization is not
    /// replayed. The wreq-backed stealth client is also configured separately.
    ///
    /// # Example
    /// ```rust,ignore
    /// CrawlEngine::builder()
    ///     .http_client_builder(|b| b.timeout(Duration::from_secs(10)))
    ///     .run(MySpider)
    ///     .await?;
    /// ```
    pub fn http_client_builder(
        mut self,
        f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + 'static,
    ) -> Self {
        self.http_client_builder = Some(Box::new(f));
        self
    }

    /// Use a stealth HTTP fetcher with TLS + HTTP/2 fingerprint spoofing.
    ///
    /// Requires the `stealth` feature flag (and cmake/NASM build tools for BoringSSL).
    /// Replaces the default `HttpFetcher` with one backed by `wreq` that reproduces
    /// the exact TLS client hello of a real browser, defeating JA3/JA4 fingerprinting.
    #[cfg(feature = "stealth")]
    pub fn stealth(mut self, profile: crate::fetch::StealthProfile) -> Self {
        self.stealth_profile = Some(profile);
        self
    }

    /// Set the internal channel buffer size for [`CrawlEngine::stream`].
    ///
    /// When the buffer is full the crawl pauses until the consumer reads more
    /// items - this is the natural backpressure mechanism. Default: `100`.
    ///
    /// Passing `0` is normalized to `1` (with a warning log) because bounded
    /// stream channels require a capacity of at least `1`.
    pub fn stream_buffer(mut self, n: usize) -> Self {
        if n == 0 {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.invalid_stream_buffer",
                requested = 0usize,
                effective = 1usize,
                "CrawlEngine::stream_buffer(0) is invalid; clamping stream buffer capacity to 1."
            );
            self.stream_buffer = 1;
        } else {
            self.stream_buffer = n;
        }
        self
    }

    /// Set the total request timeout. Managed standard HTTP uses one budget
    /// across robots and admission waits, application sends, and body reads.
    /// Expiry returns `KumoError::ManagedHttp(ManagedHttpError::DeadlineExceeded)`.
    /// The opaque reqwest path keeps reqwest's own timeout and error.
    /// Default: `None` (no configured total request timeout).
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = Some(timeout);
        self
    }

    /// Set a per-read idle timeout for HTTP response headers and body frames
    /// (forwarded to `reqwest::ClientBuilder::read_timeout`).
    ///
    /// Applies to both the primary `reqwest::Client` and lazily built per-proxy
    /// clients. Unlike [`request_timeout`](Self::request_timeout), the timer
    /// resets after each received chunk and leaves total request deadline
    /// semantics intact. Requests exceeding this idle window return
    /// `KumoError::Fetch`.
    ///
    /// Passing `Duration::ZERO` forwards `Duration::ZERO` without disabling the
    /// timeout or introducing a new error variant, imposing a zero idle-read
    /// budget where any read not immediately ready times out as `KumoError::Fetch`.
    ///
    /// This read timeout also applies to robots.txt retrieval. On the managed
    /// path a retrieval timeout temporarily denies application sends. The
    /// opaque path retains the original fail-open robots preflight.
    ///
    /// Default: `None` (no idle read timeout).
    pub fn response_read_timeout(mut self, timeout: Duration) -> Self {
        self.response_read_timeout = Some(timeout);
        self
    }

    /// Set a maximum decoded entity-body size in bytes for standard and proxy
    /// `HttpFetcher` responses.
    ///
    /// Enforced incrementally via `reqwest::Response::chunk()` after
    /// `Content-Encoding` decompression (`gzip`, `brotli`, `deflate`) and before
    /// text charset transcoding. Oversized responses fail with
    /// `KumoError::ResponseTooLarge` without silent truncation, and are never
    /// retried by `RetryPolicy` or `ErrorPolicy::Retry`.
    ///
    /// Passing `0` permits only empty (0-byte) entity bodies.
    ///
    /// Note: this caps decoded entity-body bytes only—it does not bound total
    /// process RSS, compressed wire bytes, response headers, or UTF-8 expansion
    /// during charset transcoding. Out of scope for stealth, browser, robots,
    /// custom `Fetcher` implementations, and local disk cache hits.
    ///
    /// Default: `None` (unlimited).
    pub fn max_response_bytes(mut self, max_bytes: usize) -> Self {
        self.max_response_bytes = Some(max_bytes);
        self
    }
}
