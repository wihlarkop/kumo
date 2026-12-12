use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::{
    engine::erased::ErasedSpider,
    error::KumoError,
    events::{CrawlEvent, ItemDropReason, RequestSkipReason},
    fetch::redirect::{ManagedFailure, Recovery},
    hooks::CrawlObserver,
    logging::{event, target},
    middleware::{FetchRequest, Middleware},
    pipeline::Pipeline,
    request::{CrawlRequest, FrontierRequest},
    scheduler::ManagedAdmission,
    stats::CrawlTimingStats,
    store::ItemStore,
};

use super::setup::EngineFetcher;
use super::stream::StreamCancellation;

pub(super) struct TaskContext {
    pub(super) spider: Arc<dyn ErasedSpider>,
    pub(super) spider_index: Option<usize>,
    pub(super) store: Arc<dyn ItemStore>,
    pub(super) durable_output_started: Option<Arc<AtomicBool>>,
    pub(super) flush_request_output: bool,
    pub(super) middleware: Arc<Vec<Arc<dyn Middleware>>>,
    pub(super) pipelines: Arc<Vec<Arc<dyn Pipeline>>>,
    pub(super) fetcher: EngineFetcher,
    pub(super) managed_admission: Option<ManagedAdmission>,
    pub(super) lease_expiry: Option<std::time::SystemTime>,
    pub(super) observer: CrawlObserver,
    pub(super) stream_cancelled: Option<Arc<StreamCancellation>>,
    pub(super) stream_sender: Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
}

#[derive(Default)]
pub(super) struct RequestTaskOutput {
    pub(super) item_count: u64,
    pub(super) cancelled: bool,
    pub(super) bytes_downloaded: u64,
    pub(super) timings: CrawlTimingStats,
    pub(super) fetch_stats: crate::fetch::FetchStatsSnapshot,
    pub(super) follows: Vec<(CrawlRequest, usize)>,
}

pub(super) enum RequestTaskFailure {
    Error {
        error: KumoError,
        retry_hint: Option<(usize, Duration)>,
    },
    Skipped(RequestSkipReason),
    Deferred(Recovery),
}

impl From<KumoError> for RequestTaskFailure {
    fn from(error: KumoError) -> Self {
        Self::Error {
            error,
            retry_hint: None,
        }
    }
}

pub(super) async fn process_request_once(
    queued: &FrontierRequest,
    mut ctx: TaskContext,
) -> Result<RequestTaskOutput, RequestTaskFailure> {
    let url = queued.request.url();
    let depth = queued.depth;
    let domain = queued.request.stats_domain();
    let started_at = std::time::Instant::now();
    let mut timings = CrawlTimingStats::default();
    let observer_enabled = ctx.observer.is_enabled();
    if is_cancelled(&ctx.stream_cancelled) {
        return Ok(RequestTaskOutput {
            cancelled: true,
            ..RequestTaskOutput::default()
        });
    }

    ctx.observer
        .notify_with(|| CrawlEvent::RequestStarted {
            spider: ctx.spider.name().to_string(),
            spider_index: ctx.spider_index,
            url: url.to_string(),
            domain: domain.to_string(),
            depth,
            attempt: queued.retry_count,
        })
        .await?;

    let mut request = FetchRequest::from_crawl_request(&queued.request, depth);
    let managed = ctx.fetcher.is_managed();
    if managed {
        request.set_managed_identity(url);
    }
    let phase_start = std::time::Instant::now();
    for mw in ctx.middleware.iter() {
        if is_cancelled(&ctx.stream_cancelled) {
            break;
        }
        mw.before_request(&mut request).await?;
        if managed {
            request.set_managed_identity(url);
        }
    }
    timings.middleware_request += phase_start.elapsed();
    if is_cancelled(&ctx.stream_cancelled) {
        return Ok(RequestTaskOutput {
            cancelled: true,
            timings,
            ..RequestTaskOutput::default()
        });
    }

    let phase_start = std::time::Instant::now();
    let result = match &ctx.fetcher {
        EngineFetcher::Managed(fetcher) => {
            request.validate_proxy_assignment();
            let allowed_domains = ctx.spider.allowed_domains();
            let admission = ctx
                .managed_admission
                .take()
                .expect("managed task has its initial admission");
            fetcher
                .fetch(&request, admission, ctx.lease_expiry, |target| {
                    host_is_allowed(Some(target), &allowed_domains)
                })
                .await
        }
        EngineFetcher::Opaque(fetcher) => {
            fetcher.fetch(&request).await.map_err(ManagedFailure::Error)
        }
    };
    request.restore_managed_identity();
    let mut response = match result {
        Ok(response) => response,
        Err(ManagedFailure::Error(error)) => {
            for mw in ctx.middleware.iter() {
                mw.on_fetch_error(&request, &error).await;
            }
            return Err(error.into());
        }
        Err(ManagedFailure::Deferred(delay)) => return Err(RequestTaskFailure::Deferred(delay)),
        Err(denied @ (ManagedFailure::DomainDenied | ManagedFailure::RobotsDenied)) => {
            let reason = match denied {
                ManagedFailure::DomainDenied => RequestSkipReason::DomainDenied,
                _ => RequestSkipReason::RobotsTxt,
            };
            ctx.observer
                .notify_with(|| CrawlEvent::RequestSkipped {
                    spider: ctx.spider.name().to_string(),
                    spider_index: ctx.spider_index,
                    url: url.to_string(),
                    domain: domain.to_string(),
                    depth,
                    reason,
                })
                .await?;
            #[cfg(feature = "otel")]
            if reason == RequestSkipReason::RobotsTxt {
                crate::otel::record_robots_blocked(ctx.spider.name(), ctx.spider_index, domain);
            } else {
                crate::otel::record_request_skipped(
                    ctx.spider.name(),
                    ctx.spider_index,
                    domain,
                    reason,
                );
            }
            return Err(RequestTaskFailure::Skipped(reason));
        }
    };
    timings.fetch += phase_start.elapsed();
    let fetch_stats = response.fetch_stats();
    let bytes_downloaded = response.bytes().len() as u64;

    let phase_start = std::time::Instant::now();
    request.enable_retry_hint();
    for (index, mw) in ctx.middleware.iter().enumerate() {
        if let Err(error) = mw
            .after_response_with_request(&request, &mut response)
            .await
        {
            return Err(RequestTaskFailure::Error {
                error,
                retry_hint: request.take_retry_hint().map(|hint| (index, hint)),
            });
        }
        // Only the middleware that produces the current failure supplies its
        // attempt-local hint.
        let _ = request.take_retry_hint();
    }
    timings.middleware_response += phase_start.elapsed();

    let phase_start = std::time::Instant::now();
    let output = ctx.spider.parse_erased(&response).await?;
    timings.parse += phase_start.elapsed();

    let item_total = output.items.len();
    let follow_total = output.follow.len();
    let mut item_count = 0u64;
    'items: for (item_index, item) in output.items.into_iter().enumerate() {
        if is_cancelled(&ctx.stream_cancelled) {
            return Ok(RequestTaskOutput {
                item_count,
                cancelled: true,
                bytes_downloaded,
                timings,
                fetch_stats,
                follows: Vec::new(),
            });
        }

        let mut current = item;
        let phase_start = std::time::Instant::now();
        for pipeline in ctx.pipelines.iter() {
            let result = pipeline.process(current).await;
            match result {
                Ok(Some(v)) => {
                    if is_cancelled(&ctx.stream_cancelled) {
                        return Ok(RequestTaskOutput {
                            item_count,
                            cancelled: true,
                            bytes_downloaded,
                            timings,
                            fetch_stats,
                            follows: Vec::new(),
                        });
                    }
                    current = v;
                }
                Ok(None) => {
                    timings.pipeline += phase_start.elapsed();
                    #[cfg(feature = "otel")]
                    crate::otel::record_item_dropped(
                        ctx.spider.name(),
                        ctx.spider_index,
                        ItemDropReason::PipelineFiltered,
                        None,
                    );
                    if observer_enabled {
                        ctx.observer
                            .notify(CrawlEvent::ItemDropped {
                                spider: ctx.spider.name().to_string(),
                                spider_index: ctx.spider_index,
                                url: url.to_string(),
                                depth,
                                reason: ItemDropReason::PipelineFiltered,
                                error_kind: None,
                            })
                            .await?;
                    }
                    tracing::debug!(
                        target: target::ITEM,
                        event = event::ITEM_DROP,
                        spider = ctx.spider.name(),
                        url,
                        depth,
                        "item.drop"
                    );
                    continue 'items;
                }
                Err(e) => {
                    timings.pipeline += phase_start.elapsed();
                    #[cfg(feature = "otel")]
                    crate::otel::record_item_dropped(
                        ctx.spider.name(),
                        ctx.spider_index,
                        ItemDropReason::PipelineError,
                        Some(e.kind()),
                    );
                    if observer_enabled {
                        ctx.observer
                            .notify(CrawlEvent::ItemDropped {
                                spider: ctx.spider.name().to_string(),
                                spider_index: ctx.spider_index,
                                url: url.to_string(),
                                depth,
                                reason: ItemDropReason::PipelineError,
                                error_kind: Some(e.kind()),
                            })
                            .await?;
                    }
                    tracing::warn!(
                        target: target::ITEM,
                        event = event::ITEM_DROP_PIPELINE_ERROR,
                        spider = ctx.spider.name(),
                        url,
                        depth,
                        error = %e,
                        error_kind = e.kind().as_str(),
                        "item.drop.pipeline_error"
                    );
                    continue 'items;
                }
            }
        }
        timings.pipeline += phase_start.elapsed();
        let phase_start = std::time::Instant::now();
        if let Some(sender) = &ctx.stream_sender {
            if sender.send(current).await.is_err() {
                if let Some(cancelled) = &ctx.stream_cancelled {
                    cancelled.cancel();
                }
                return Ok(RequestTaskOutput {
                    item_count,
                    cancelled: true,
                    bytes_downloaded,
                    timings,
                    fetch_stats,
                    follows: Vec::new(),
                });
            }
            if let Some(cancelled) = &ctx.stream_cancelled {
                cancelled.record_delivery();
            }
            #[cfg(feature = "otel")]
            crate::otel::record_item_scraped(ctx.spider.name(), ctx.spider_index, domain);
        } else {
            if let Some(started) = &ctx.durable_output_started {
                // Cancellation or panic during the write can leave output unconfirmed.
                started.store(true, Ordering::Release);
            }
            ctx.store.store(&current).await?;
        }
        timings.store += phase_start.elapsed();
        if observer_enabled {
            ctx.observer
                .notify(CrawlEvent::ItemScraped {
                    spider: ctx.spider.name().to_string(),
                    spider_index: ctx.spider_index,
                    url: url.to_string(),
                    depth,
                })
                .await?;
        }
        item_count += 1;
        #[cfg(feature = "otel")]
        if ctx.stream_sender.is_none() {
            crate::otel::record_item_scraped(ctx.spider.name(), ctx.spider_index, domain);
        }
        if is_cancelled(&ctx.stream_cancelled) && (item_index + 1 < item_total || follow_total > 0)
        {
            return Ok(RequestTaskOutput {
                item_count,
                cancelled: true,
                bytes_downloaded,
                timings,
                fetch_stats,
                follows: Vec::new(),
            });
        }
    }

    // A managed buffer's send only accepts the item into its queue. Wait for
    // all items from this request to reach the backend before reporting success.
    if ctx.flush_request_output && item_count > 0 {
        let started = std::time::Instant::now();
        ctx.store.flush().await?;
        timings.store += started.elapsed();
    }

    tracing::debug!(
        target: target::REQUEST,
        event = event::REQUEST_OK,
        spider = ctx.spider.name(),
        url,
        status = response.status(),
        bytes = bytes_downloaded,
        depth,
        items = item_count,
        "request.ok"
    );

    if is_cancelled(&ctx.stream_cancelled) && follow_total > 0 {
        return Ok(RequestTaskOutput {
            item_count,
            cancelled: true,
            bytes_downloaded,
            timings,
            fetch_stats,
            follows: Vec::new(),
        });
    }
    let follows = output.follow.into_iter().map(|r| (r, depth + 1)).collect();
    let elapsed = started_at.elapsed();

    #[cfg(feature = "otel")]
    crate::otel::record_request_completed(ctx.spider.name(), ctx.spider_index, domain, elapsed);

    ctx.observer
        .notify_with(|| CrawlEvent::RequestCompleted {
            spider: ctx.spider.name().to_string(),
            spider_index: ctx.spider_index,
            url: url.to_string(),
            domain: domain.to_string(),
            depth,
            attempt: queued.retry_count,
            status: response.status(),
            bytes: bytes_downloaded,
            items: item_count,
            elapsed,
        })
        .await?;

    Ok(RequestTaskOutput {
        item_count,
        cancelled: false,
        bytes_downloaded,
        timings,
        fetch_stats,
        follows,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NormalizedHostRef<'a> {
    Domain(&'a str),
    Ipv4(std::net::Ipv4Addr),
    Ipv6(std::net::Ipv6Addr),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NormalizedHost {
    Domain(String),
    Ipv4(std::net::Ipv4Addr),
    Ipv6(std::net::Ipv6Addr),
}

impl NormalizedHost {
    fn as_ref(&self) -> NormalizedHostRef<'_> {
        match self {
            Self::Domain(domain) => NormalizedHostRef::Domain(domain),
            Self::Ipv4(addr) => NormalizedHostRef::Ipv4(*addr),
            Self::Ipv6(addr) => NormalizedHostRef::Ipv6(*addr),
        }
    }
}

fn normalize_dns_domain(domain: &str) -> Option<&str> {
    // Strip at most one trailing FQDN root dot (e.g. `example.com.` -> `example.com`).
    let domain = domain.strip_suffix('.').unwrap_or(domain);
    if domain.is_empty() {
        return None;
    }

    // Every DNS label must be non-empty and contain only valid ASCII hostname
    // characters after IDNA ToASCII normalization. This rejects leading dots,
    // double dots (`..`), wildcards (`*`), and non-hostname characters.
    let valid_labels = domain.split('.').all(|label| {
        !label.is_empty()
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    });

    valid_labels.then_some(domain)
}

fn normalize_candidate_host(url: &url::Url) -> Option<NormalizedHostRef<'_>> {
    match url.host()? {
        url::Host::Domain(domain) => normalize_dns_domain(domain).map(NormalizedHostRef::Domain),
        url::Host::Ipv4(addr) => Some(NormalizedHostRef::Ipv4(addr)),
        url::Host::Ipv6(addr) => Some(NormalizedHostRef::Ipv6(addr)),
    }
}

fn parse_allowed_host(raw: &str) -> Option<NormalizedHost> {
    if raw.is_empty() || raw.chars().any(char::is_whitespace) {
        return None;
    }

    // Accept bare IPv6 literals (e.g. `::1`) in addition to bracketed `[::1]`
    // accepted by `url::Host::parse`.
    if let Ok(addr) = raw.parse::<std::net::Ipv6Addr>() {
        return Some(NormalizedHost::Ipv6(addr));
    }

    // Allow a single leading dot for DNS domains (e.g. `.example.com`), while
    // rejecting leading dots on IP literals or multiple leading dots.
    let (had_leading_dot, candidate) = match raw.strip_prefix('.') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    if candidate.is_empty() {
        return None;
    }

    match url::Host::parse(candidate).ok()? {
        url::Host::Domain(domain) => {
            normalize_dns_domain(&domain).map(|d| NormalizedHost::Domain(d.to_string()))
        }
        url::Host::Ipv4(addr) => {
            // Require standard dotted-quad IPv4 literals without leading or
            // trailing dots so abbreviated numeric strings like `"1.1"` or
            // `"0.1"` are rejected instead of expanding to IPv4 addresses.
            if had_leading_dot || candidate.parse::<std::net::Ipv4Addr>().ok() != Some(addr) {
                return None;
            }
            Some(NormalizedHost::Ipv4(addr))
        }
        url::Host::Ipv6(addr) => {
            if had_leading_dot {
                return None;
            }
            Some(NormalizedHost::Ipv6(addr))
        }
    }
}

fn domain_matches_boundary(candidate: &str, allowed: &str) -> bool {
    if candidate.eq_ignore_ascii_case(allowed) {
        return true;
    }
    if candidate.len() <= allowed.len() {
        return false;
    }
    let split = candidate.len() - allowed.len();
    candidate.as_bytes()[split - 1] == b'.' && candidate[split..].eq_ignore_ascii_case(allowed)
}

fn host_matches_allowed(candidate: NormalizedHostRef<'_>, allowed: NormalizedHostRef<'_>) -> bool {
    match (candidate, allowed) {
        (NormalizedHostRef::Domain(cand), NormalizedHostRef::Domain(allow)) => {
            domain_matches_boundary(cand, allow)
        }
        (NormalizedHostRef::Ipv4(cand), NormalizedHostRef::Ipv4(allow)) => cand == allow,
        (NormalizedHostRef::Ipv6(cand), NormalizedHostRef::Ipv6(allow)) => cand == allow,
        _ => false,
    }
}

pub(super) fn skip_reason(
    request: &CrawlRequest,
    depth: usize,
    spider: &dyn ErasedSpider,
) -> Option<RequestSkipReason> {
    if spider.max_depth().is_some_and(|max| depth > max) {
        return Some(RequestSkipReason::DepthLimit);
    }
    (!host_is_allowed(request.parsed_url(), &spider.allowed_domains()))
        .then_some(RequestSkipReason::DomainDenied)
}

fn host_is_allowed(url: Option<&url::Url>, allowed: &[&str]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let Some(candidate) = url.and_then(normalize_candidate_host) else {
        return false;
    };
    allowed
        .iter()
        .filter_map(|entry| parse_allowed_host(entry))
        .any(|allowed_host| host_matches_allowed(candidate, allowed_host.as_ref()))
}

pub(super) fn is_cancelled(cancelled: &Option<Arc<StreamCancellation>>) -> bool {
    cancelled.as_ref().is_some_and(|flag| flag.is_cancelled())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url_matches(url: &str, allowed: &[&str]) -> bool {
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        let Some(candidate) = normalize_candidate_host(&parsed) else {
            return false;
        };
        allowed
            .iter()
            .filter_map(|entry| parse_allowed_host(entry))
            .any(|allowed_host| host_matches_allowed(candidate, allowed_host.as_ref()))
    }

    #[test]
    fn dns_boundary_exact_and_subdomains() {
        assert!(url_matches("https://example.com/", &["example.com"]));
        assert!(url_matches("https://a.example.com/", &["example.com"]));
        assert!(url_matches(
            "https://a.b.example.com/path",
            &["example.com"]
        ));
        assert!(url_matches(
            "https://example.com:8443/path",
            &["example.com"]
        ));
        assert!(url_matches("https://SUB.Example.COM/", &["Example.COM"]));
        assert!(url_matches("https://a.example.com./p", &["example.com."]));
        assert!(url_matches("https://example.com/", &[".example.com"]));
        assert!(url_matches("https://a.example.com/", &[".example.com"]));
    }

    #[test]
    fn dns_boundary_rejects_arbitrary_suffix_and_tricks() {
        assert!(!url_matches("https://notexample.com/", &["example.com"]));
        assert!(!url_matches("https://evil-example.com/", &["example.com"]));
        assert!(!url_matches(
            "https://example.com.evil.test/",
            &["example.com"]
        ));
        assert!(!url_matches(
            "https://example.com@evil.com/",
            &["example.com"]
        ));
        assert!(!url_matches(
            "https://evil.com/example.com",
            &["example.com"]
        ));
        assert!(!url_matches("https://example.com../", &["example.com"]));
        assert!(!url_matches("https://.example.com/", &["example.com"]));
        assert!(!url_matches("https://a..example.com/", &["example.com"]));
        assert!(!url_matches("file:///etc/passwd", &["example.com"]));
        assert!(!url_matches("mailto:user@example.com", &["example.com"]));
        assert!(!url_matches("not-a-url", &["example.com"]));
    }

    #[test]
    fn idna_and_punycode_normalization() {
        assert!(url_matches("https://xn--mnchen-3ya.de/", &["münchen.de"]));
        assert!(url_matches("https://münchen.de/", &["xn--mnchen-3ya.de"]));
        assert!(url_matches("https://shop.münchen.de/p", &["münchen.de"]));
        assert!(url_matches("https://shop.münchen.de./p", &["münchen.de."]));
        assert!(url_matches("https://xn--mnchen-3ya.de./", &["MÜNCHEN.DE."]));
        assert!(!url_matches("https://notmünchen.de/", &["münchen.de"]));
        assert!(!url_matches(
            "https://xn--notmnchen-t9a.de/",
            &["münchen.de"]
        ));
    }

    #[test]
    fn ip_addresses_require_exact_equality() {
        assert!(url_matches("http://127.0.0.1:8080/a", &["127.0.0.1"]));
        assert!(!url_matches("http://127.0.0.2/", &["127.0.0.1"]));
        assert!(!url_matches("http://10.0.1.1/", &["1.1"]));
        assert!(!url_matches("http://127.0.0.1/", &["0.1"]));
        assert!(!url_matches("http://0.0.0.1/", &["0.1"]));
        assert!(!url_matches("http://1.0.0.1/", &["1.1"]));
        assert!(!url_matches("http://127.0.0.1/", &[".127.0.0.1"]));
        assert!(!url_matches("http://127.0.0.1/", &["127.0.0.1."]));

        assert!(url_matches("http://[::1]:8080/a", &["::1"]));
        assert!(url_matches("http://[::1]:8080/a", &["[::1]"]));
        assert!(url_matches("http://[0:0:0:0:0:0:0:1]/a", &["::1"]));
        assert!(!url_matches("http://[2001:db8::1]/", &["::1"]));
        assert!(!url_matches("http://[2001:db8::1]/", &["[::1]"]));
        assert!(url_matches("http://[2001:db8::1]/", &["2001:db8::1"]));
        assert!(url_matches("http://[2001:0db8::1]/", &["[2001:db8::1]"]));
    }

    #[test]
    fn invalid_allowed_entries_are_ignored() {
        let invalid = [
            "",
            " ",
            "   ",
            " example.com ",
            ".",
            "..",
            "...",
            "..example.com",
            "example.com..",
            "example..com",
            "example.com:8080",
            "[::1]:8080",
            "https://example.com",
            "foo/bar",
            "*",
            "*.example.com",
            ".127.0.0.1",
            ".[::1]",
            "0.1",
            "1.1",
        ];
        for entry in invalid {
            assert!(
                parse_allowed_host(entry).is_none(),
                "expected invalid allowed_domains entry {entry:?} to be rejected"
            );
        }
        assert!(!url_matches("https://example.com/", &invalid));
    }
}
