use std::{collections::HashMap, sync::Arc};

use tokio::task::JoinSet;
use tracing::{error, info};

use crate::{
    error::{ErrorPolicy, KumoError},
    frontier::{Frontier, memory::MemoryFrontier},
    logging::{event, target},
    middleware::Middleware,
    pipeline::Pipeline,
    request::{CrawlRequest, FrontierRequest},
    scheduler::{AdmittedRequest, CrawlScheduler, SchedulerPoll},
    stats::CrawlStats,
    store::ItemStore,
};

use super::{
    USER_AGENT,
    budget::CrawlBudgets,
    builder::CrawlEngine,
    erased::ErasedSpider,
    setup::{EngineFetch, FetcherArgs, build_fetcher},
    task::{RequestTaskFailure, RequestTaskOutput, TaskContext, process_request_once, skip_reason},
};

impl CrawlEngine {
    /// Run all spiders registered via [`add_spider`](Self::add_spider) concurrently
    /// within the same engine (shared middleware, store, and concurrency limit).
    ///
    /// Returns one [`CrawlStats`] per spider, in registration order.
    pub async fn run_all(self) -> Result<Vec<CrawlStats>, KumoError> {
        if self.spiders.is_empty() {
            return Ok(Vec::new());
        }
        if self.frontier.is_some() {
            let message = "run_all uses an in-memory frontier per spider and does not support a custom frontier";
            return Err(KumoError::Store {
                context: "unsupported frontier configuration for run_all".to_string(),
                source: Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    message,
                )),
            });
        }

        let start = std::time::Instant::now();
        let observer = crate::hooks::CrawlObserver::new(
            self.events.clone(),
            crate::hooks::HookDispatcher::new(self.hooks, self.hook_error_policy),
        );
        let budgets = CrawlBudgets {
            max_pages: self.max_pages,
            max_items: self.max_items,
            max_duration: self.max_duration,
            max_errors: self.max_errors,
        };
        let n = self.spiders.len();
        let politeness_policy = self.politeness_policy;
        let fingerprint_policy = self.fingerprint_policy;
        let stats_checkpoint = self.stats_checkpoint;
        let managed_wake = Arc::new(tokio::sync::Notify::new());

        let spider_entries: Vec<(Arc<dyn ErasedSpider>, Arc<CrawlScheduler>)> = self
            .spiders
            .into_iter()
            .map(|sp| {
                let frontier: Arc<dyn Frontier> = Arc::new(MemoryFrontier::new(self.max_urls));
                let scheduler = Arc::new(
                    CrawlScheduler::from_arc_with_managed_wake(
                        frontier,
                        politeness_policy.clone(),
                        managed_wake.clone(),
                    )
                    .with_fingerprint_policy(fingerprint_policy.clone()),
                );
                (sp, scheduler)
            })
            .collect();

        let store = self
            .store
            .unwrap_or_else(|| Arc::new(crate::store::stdout::StdoutStore));
        let buffered_store = self
            .store_buffer
            .map(|config| Arc::new(crate::store::BufferedStore::new(store.clone(), config)));
        let store: Arc<dyn ItemStore> = match buffered_store.clone() {
            Some(buffered) => buffered,
            None => store,
        };
        let middleware: Arc<Vec<Arc<dyn Middleware>>> = Arc::new(self.middleware);
        let pipelines: Arc<Vec<Arc<dyn Pipeline>>> = Arc::new(self.pipelines);
        let concurrency = self.concurrency;
        let retry_policy = self.retry_policy;

        let client_policy = crate::fetch::client_policy::HttpClientPolicy::new(
            concurrency,
            self.request_timeout,
            USER_AGENT,
        )
        .with_response_read_timeout(self.response_read_timeout)
        .with_max_response_bytes(self.max_response_bytes);
        let EngineFetch {
            fetcher,
            client,
            robots_cache,
        } = build_fetcher(FetcherArgs {
            fetcher_override: self.fetcher_override,
            customize: self.http_client_builder,
            respect_robots: self.respect_robots,
            robots_ttl: self.robots_ttl,
            cache_dir: self.cache_dir,
            cache_ttl: self.cache_ttl,
            client_policy,
            concurrency,
            #[cfg(feature = "stealth")]
            stealth_profile: self.stealth_profile,
            #[cfg(feature = "browser")]
            browser: self.browser,
            #[cfg(feature = "browser")]
            browser_fallback: self.browser_fallback,
        })
        .await?;

        let mut stats_vec: Vec<CrawlStats> = (0..n).map(|_| CrawlStats::default()).collect();
        let mut opened_spiders = Vec::with_capacity(n);
        let mut join_set: JoinSet<Result<RequestTaskOutput, RequestTaskFailure>> = JoinSet::new();
        let mut task_context = HashMap::new();

        let run_result: Result<(), KumoError> = async {
            for (idx, (spider, _)) in spider_entries.iter().enumerate() {
                spider.open().await?;
                opened_spiders.push(idx);
            }

        for (idx, (spider, scheduler)) in spider_entries.iter().enumerate() {
            let start_urls = spider.start_urls();
            info!(
                target: target::CRAWL,
                event = event::CRAWL_START,
                spider = spider.name(),
                spider_index = idx,
                start_urls = start_urls.len(),
                "crawl.start"
            );
            observer
                .notify_with(|| crate::events::CrawlEvent::CrawlStarted {
                    spider: spider.name().to_string(),
                    spider_index: Some(idx),
                    start_urls: start_urls.len(),
                })
                .await?;
            for url in start_urls {
                let request = CrawlRequest::get(url.clone());
                let domain = request.stats_domain().to_string();
                if let Some(reason) = skip_reason(&request, 0, spider.as_ref()) {
                    observer
                        .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                            spider: spider.name().to_string(),
                            spider_index: Some(idx),
                            url,
                            domain,
                            depth: 0,
                            reason,
                        })
                        .await?;
                    #[cfg(feature = "otel")]
                    crate::otel::record_request_skipped(
                        spider.name(),
                        Some(idx),
                        request.stats_domain(),
                        reason,
                    );
                    continue;
                }
                let pushed = scheduler.push_request(request, 0).await;
                scheduler.check_health().await?;
                let stats = &mut stats_vec[idx];
                if pushed {
                    stats.record_scheduled(&domain);
                    #[cfg(feature = "otel")]
                    crate::otel::record_request_scheduled(spider.name(), Some(idx), &domain);
                    observer
                        .notify_with(|| crate::events::CrawlEvent::RequestScheduled {
                            spider: spider.name().to_string(),
                            spider_index: Some(idx),
                            url,
                            domain,
                            depth: 0,
                        })
                        .await?;
                } else {
                    stats.record_deduped(&domain);
                    #[cfg(feature = "otel")]
                    {
                        crate::otel::record_request_deduped(spider.name(), Some(idx), &domain);
                        crate::otel::record_request_skipped(
                            spider.name(),
                            Some(idx),
                            &domain,
                            crate::events::RequestSkipReason::Duplicate,
                        );
                    }
                    observer
                        .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                            spider: spider.name().to_string(),
                            spider_index: Some(idx),
                            url,
                            domain,
                            depth: 0,
                            reason: crate::events::RequestSkipReason::Duplicate,
                        })
                        .await?;
                }
            }
        }

        let shutdown = async {
            #[cfg(not(target_arch = "wasm32"))]
            {
                tokio::signal::ctrl_c().await.ok();
                tracing::info!(
                    target: target::CRAWL,
                    event = event::CRAWL_INTERRUPTED,
                    "crawl.interrupted"
                );
            }
            #[cfg(target_arch = "wasm32")]
            std::future::pending::<()>().await
        };
        tokio::pin!(shutdown);
        let mut shutting_down = false;
        let mut fill_cursor = 0usize;

        loop {
            for stats in &mut stats_vec {
                if stats.stop_reason.is_none() && budgets.mark_if_reached(stats, start) {
                    // This spider is done, but other spiders may still have work.
                }
            }

            let mut next_scheduler_wait: Option<std::time::Duration> = None;

            if !shutting_down {
                'fill: while join_set.len() < concurrency {
                    let mut any_popped = false;
                    for attempt in 0..n {
                        let idx = (fill_cursor + attempt) % n;
                        if stats_vec[idx].stop_reason.is_some() {
                            continue;
                        }
                        let (spider, scheduler) = &spider_entries[idx];
                        match scheduler.poll_ready(fetcher.is_managed()).await? {
                            SchedulerPoll::Ready(mut admitted) => {
                                let queued = admitted.scheduled.queued().clone();
                                if let Some(ref cache) = robots_cache
                                    && !cache.is_request_allowed(&client, queued.request()).await
                                {
                                    observer
                                        .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                            spider: spider.name().to_string(),
                                            spider_index: Some(idx),
                                            domain: queued.request.stats_domain().to_string(),
                                            url: queued.request.url().to_string(),
                                            depth: queued.depth,
                                            reason: crate::events::RequestSkipReason::RobotsTxt,
                                        })
                                        .await?;
                                    tracing::debug!(
                                        target: target::REQUEST,
                                        event = event::REQUEST_ROBOTS_BLOCKED,
                                        spider = spider.name(),
                                        spider_index = idx,
                                        url = %queued.request.url(),
                                        domain = %queued.request.stats_domain(),
                                        depth = queued.depth,
                                        attempt = queued.retry_count,
                                        "request.robots_blocked"
                                    );
                                    stats_vec[idx]
                                        .record_robots_blocked(queued.request.stats_domain());
                                    #[cfg(feature = "otel")]
                                    crate::otel::record_robots_blocked(
                                        spider.name(),
                                        Some(idx),
                                        queued.request.stats_domain(),
                                    );
                                    admitted.admission.finish();
                                    scheduler.ack(&admitted.scheduled).await?;
                                    continue;
                                }
                                if let Some(ref cache) = robots_cache
                                    && let Some(delay) =
                                        cache.request_crawl_delay(&client, queued.request()).await
                                {
                                    scheduler
                                        .observe_request_robots_crawl_delay(queued.request(), delay)
                                        .await;
                                }
                                let ctx = TaskContext {
                                    spider: spider.clone(),
                                    spider_index: Some(idx),
                                    store: store.clone(),
                                    middleware: middleware.clone(),
                                    pipelines: pipelines.clone(),
                                    fetcher: fetcher.clone(),
                                    managed_admission: admitted.admission.take_managed(),
                                    lease_expiry: admitted.scheduled.expires_at(),
                                    observer: observer.clone(),
                                    stream_cancelled: None,
                                };
                                let task_id = join_set
                                    .spawn(async move { process_request_once(&queued, ctx).await })
                                    .id();
                                task_context.insert(task_id, (idx, *admitted));
                                fill_cursor = idx + 1;
                                any_popped = true;
                                break;
                            }
                            SchedulerPoll::Pending(wait) => {
                                next_scheduler_wait = Some(
                                    next_scheduler_wait.map_or(wait, |current| current.min(wait)),
                                );
                            }
                            SchedulerPoll::Empty => {}
                        }
                    }
                    if !any_popped {
                        break 'fill;
                    }
                }
            }

            let next_wake = match (next_scheduler_wait, budgets.remaining_duration(start)) {
                (Some(scheduler_wait), Some(budget_wait)) => Some(scheduler_wait.min(budget_wait)),
                (Some(scheduler_wait), None) => Some(scheduler_wait),
                (None, Some(budget_wait)) => Some(budget_wait),
                (None, None) => None,
            };

            if join_set.is_empty() {
                let mut all_empty = true;
                for (idx, (_, scheduler)) in spider_entries.iter().enumerate() {
                    if stats_vec[idx].stop_reason.is_none() && !scheduler.try_is_empty().await? {
                        all_empty = false;
                        break;
                    }
                }
                if all_empty {
                    for stats in &mut stats_vec {
                        if stats.stop_reason.is_none() {
                            stats.stop_reason = if stats.interrupted {
                                Some(crate::stats::StopReason::Interrupted)
                            } else {
                                Some(crate::stats::StopReason::FrontierExhausted)
                            };
                        }
                    }
                    break;
                }
                tokio::select! {
                    _ = &mut shutdown => {
                        for stats in &mut stats_vec {
                            if stats.stop_reason.is_none() {
                                stats.interrupted = true;
                                stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
                            }
                        }
                        break;
                    }
                    _ = managed_wake.notified(), if fetcher.is_managed() => {}
                    _ = tokio::time::sleep(next_wake.unwrap_or(std::time::Duration::from_millis(10))) => {}
                }
                continue;
            }

            let scheduler_sleep = tokio::time::sleep(
                next_wake.unwrap_or(std::time::Duration::from_secs(24 * 60 * 60)),
            );
            tokio::pin!(scheduler_sleep);

            tokio::select! {
                _ = managed_wake.notified(),
                    if fetcher.is_managed() && !shutting_down && join_set.len() < concurrency => {
                    continue;
                }
                _ = &mut scheduler_sleep, if next_wake.is_some() => {
                    continue;
                }
                _ = &mut shutdown, if !shutting_down => {
                    shutting_down = true;
                    for s in &mut stats_vec {
                        s.interrupted = true;
                        if s.stop_reason.is_none() {
                            s.stop_reason = Some(crate::stats::StopReason::Interrupted);
                        }
                    }
                }
                result = join_set.join_next_with_id() => {
                    match result {
                        Some(Ok((task_id, Ok(output)))) => {
                            let (spider_idx, AdmittedRequest { scheduled, admission }) = task_context
                                .remove(&task_id)
                                .expect("joined request tracked before polling");
                            let queued = scheduled.queued();
                            let (_, scheduler) = &spider_entries[spider_idx];
                            admission.finish();
                            let stats = &mut stats_vec[spider_idx];
                            stats.record_completed(queued.request.stats_domain());
                            stats.pages_crawled += 1;
                            stats.items_scraped += output.item_count;
                            stats.bytes_downloaded += output.bytes_downloaded;
                            stats.timings += output.timings;
                            stats.record_fetch_stats(output.fetch_stats);
                            #[cfg(feature = "otel")]
                            crate::otel::record_fetch_latency(
                                spider_entries[spider_idx].0.name(),
                                Some(spider_idx),
                                output.timings.fetch,
                            );
                            let budget_reached = budgets.mark_if_reached(stats, start);
                            if !shutting_down {
                                let (spider, scheduler) = &spider_entries[spider_idx];
                                if !budget_reached {
                                    for (follow_request, follow_depth) in output.follows {
                                        if let Some(reason) =
                                            skip_reason(&follow_request, follow_depth, spider.as_ref())
                                        {
                                            observer
                                                .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                                    spider: spider.name().to_string(),
                                                    spider_index: Some(spider_idx),
                                                    domain: follow_request.stats_domain().to_string(),
                                                    url: follow_request.url().to_string(),
                                                    depth: follow_depth,
                                                    reason,
                                                })
                                                .await?;
                                            #[cfg(feature = "otel")]
                                            crate::otel::record_request_skipped(
                                                spider.name(),
                                                Some(spider_idx),
                                                follow_request.stats_domain(),
                                                reason,
                                            );
                                        } else {
                                            let domain = follow_request.stats_domain().to_string();
                                            let event_url = observer
                                                .is_enabled()
                                                .then(|| follow_request.url().to_string());
                                            let pushed = scheduler
                                                .push_request(follow_request, follow_depth)
                                                .await;
                                            scheduler.check_health().await?;
                                            if pushed {
                                                stats.record_scheduled(&domain);
                                                #[cfg(feature = "otel")]
                                                crate::otel::record_request_scheduled(
                                                    spider.name(),
                                                    Some(spider_idx),
                                                    &domain,
                                                );
                                                observer
                                                    .notify_with(|| crate::events::CrawlEvent::RequestScheduled {
                                                        spider: spider.name().to_string(),
                                                        spider_index: Some(spider_idx),
                                                        url: event_url.expect(
                                                            "enabled observer has a request URL",
                                                        ),
                                                        domain,
                                                        depth: follow_depth,
                                                    })
                                                    .await?;
                                            } else {
                                                stats.record_deduped(&domain);
                                                #[cfg(feature = "otel")]
                                                {
                                                    crate::otel::record_request_deduped(
                                                        spider.name(),
                                                        Some(spider_idx),
                                                        &domain,
                                                    );
                                                    crate::otel::record_request_skipped(
                                                        spider.name(),
                                                        Some(spider_idx),
                                                        &domain,
                                                        crate::events::RequestSkipReason::Duplicate,
                                                    );
                                                }
                                                observer
                                                    .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                                        spider: spider.name().to_string(),
                                                        spider_index: Some(spider_idx),
                                                        url: event_url.expect(
                                                            "enabled observer has a request URL",
                                                        ),
                                                        domain,
                                                        depth: follow_depth,
                                                        reason: crate::events::RequestSkipReason::Duplicate,
                                                    })
                                                    .await?;
                                            }
                                        }
                                    }
                                }
                            }
                            scheduler.ack(&scheduled).await?;
                        }
                        Some(Ok((task_id, Err(RequestTaskFailure::Skipped(reason))))) => {
                            let (spider_idx, AdmittedRequest { scheduled, admission }) = task_context
                                .remove(&task_id).expect("joined request tracked before polling");
                            admission.finish();
                            if reason == crate::events::RequestSkipReason::RobotsTxt {
                                stats_vec[spider_idx].record_robots_blocked(scheduled.queued().request.stats_domain());
                            }
                            spider_entries[spider_idx].1.ack(&scheduled).await?;
                        }
                        Some(Ok((task_id, Err(RequestTaskFailure::Deferred(recovery))))) => {
                            let (spider_idx, AdmittedRequest { scheduled, admission }) = task_context
                                .remove(&task_id).expect("joined request tracked before polling");
                            admission.finish();
                            let scheduler = &spider_entries[spider_idx].1;
                            scheduler.defer(&scheduled, recovery.delay(), recovery.reason());
                            scheduler.return_deferred(&scheduled).await?;
                        }
                        Some(Ok((task_id, Err(RequestTaskFailure::Error(e))))) => {
                            let (spider_idx, AdmittedRequest { scheduled, admission }) = task_context
                                .remove(&task_id)
                                .expect("joined request tracked before polling");
                            let queued = scheduled.queued();
                            let (_, scheduler) = &spider_entries[spider_idx];
                            admission.finish();
                            let url = queued.request.url();
                            if e.kind() == crate::error::KumoErrorKind::Hook {
                                if let Err(cleanup_error) = scheduler.release(&scheduled).await {
                                    tracing::error!(
                                        target: target::CRAWL,
                                        event = event::CRAWL_ABORT,
                                        error = %cleanup_error,
                                        primary_error = %e,
                                        "crawl.hook_request_release_failed"
                                    );
                                }
                                return Err(e);
                            }
                            for mw in middleware.iter() {
                                mw.on_error(url, &e).await;
                            }
                            let domain = queued.request.stats_domain();
                            let retry_policy_exhausted = retry_policy.max_attempts > 0
                                && retry_policy.is_retriable(&e)
                                && queued.retry_count >= retry_policy.max_attempts;
                            let (spider, scheduler) = &spider_entries[spider_idx];
                            if !shutting_down
                                && queued.retry_count < retry_policy.max_attempts
                                && retry_policy.is_retriable(&e)
                            {
                                let retry_delay_hint =
                                    middleware.iter().find_map(|mw| mw.retry_delay(url, &e));
                                let delay = retry_policy
                                    .delay_for_with_hint(queued.retry_count, retry_delay_hint);
                                stats_vec[spider_idx].record_retry(domain);
                                #[cfg(feature = "otel")]
                                crate::otel::record_retry_scheduled(
                                    spider.name(),
                                    Some(spider_idx),
                                    domain,
                                );
                                observer
                                    .notify_with(|| crate::events::CrawlEvent::RequestRetried {
                                        spider: spider.name().to_string(),
                                        spider_index: Some(spider_idx),
                                        url: url.to_string(),
                                        domain: domain.to_string(),
                                        depth: queued.depth,
                                        attempt: queued.retry_count + 1,
                                        max_attempts: retry_policy.max_attempts,
                                        delay,
                                        error_kind: e.kind(),
                                    })
                                    .await?;
                                tracing::info!(
                                    target: target::REQUEST,
                                    event = event::REQUEST_RETRY,
                                    spider = spider.name(),
                                    spider_index = spider_idx,
                                    url = %url,
                                    domain = %domain,
                                    depth = queued.depth,
                                    attempt = queued.retry_count + 1,
                                    max_attempts = retry_policy.max_attempts,
                                    retry_in_ms = delay.as_millis(),
                                    error = %e,
                                    error_kind = e.kind().as_str(),
                                    "request.retry"
                                );
                                scheduler
                                    .push_request_force(
                                        FrontierRequest::new(
                                            queued.request.clone(),
                                            queued.depth,
                                            queued.retry_count + 1,
                                        )
                                        .scheduled_after(delay),
                                    )
                                    .await;
                                scheduler.check_health().await?;
                                scheduler.ack(&scheduled).await?;
                                continue;
                            }

                            let mut retry_exhausted_recorded = false;
                            if retry_policy_exhausted {
                                stats_vec[spider_idx].record_retry_exhausted(domain);
                                #[cfg(feature = "otel")]
                                crate::otel::record_retry_exhausted(
                                    spider.name(),
                                    Some(spider_idx),
                                    domain,
                                );
                                retry_exhausted_recorded = true;
                            }
                            stats_vec[spider_idx].record_error_kind(domain, e.kind());
                            #[cfg(feature = "otel")]
                            crate::otel::record_request_failed(
                                spider.name(),
                                Some(spider_idx),
                                domain,
                                e.kind().as_str(),
                            );
                            observer
                                .notify_with(|| crate::events::CrawlEvent::RequestFailed {
                                    spider: spider.name().to_string(),
                                    spider_index: Some(spider_idx),
                                    url: url.to_string(),
                                    domain: domain.to_string(),
                                    depth: queued.depth,
                                    attempt: queued.retry_count,
                                    error_kind: e.kind(),
                                    retry_exhausted: retry_policy_exhausted,
                                })
                                .await?;
                            budgets.mark_if_reached(&mut stats_vec[spider_idx], start);
                            match spider.on_error(url, &e) {
                                ErrorPolicy::Abort => {
                                    error!(
                                        target: target::CRAWL,
                                        event = event::CRAWL_ABORT,
                                        spider = spider.name(),
                                        spider_index = spider_idx,
                                        url = %url,
                                        domain = %domain,
                                        depth = queued.depth,
                                        attempt = queued.retry_count,
                                        error = %e,
                                        error_kind = e.kind().as_str(),
                                        "crawl.abort"
                                    );
                                    if let Err(cleanup_error) = scheduler.release(&scheduled).await {
                                        tracing::error!(
                                            target: target::CRAWL,
                                            event = event::CRAWL_ABORT,
                                            error = %cleanup_error,
                                            primary_error = %e,
                                            "crawl.request_release_failed"
                                        );
                                    }
                                    return Err(e);
                                }
                                ErrorPolicy::Retry(max)
                                    if retry_policy.allows_spider_retry(&e)
                                        && queued.retry_count < max =>
                                {
                                    observer
                                        .notify_with(|| crate::events::CrawlEvent::RequestRetried {
                                            spider: spider.name().to_string(),
                                            spider_index: Some(spider_idx),
                                            url: url.to_string(),
                                            domain: domain.to_string(),
                                            depth: queued.depth,
                                            attempt: queued.retry_count + 1,
                                            max_attempts: max,
                                            delay: std::time::Duration::ZERO,
                                            error_kind: e.kind(),
                                        })
                                        .await?;
                                    tracing::info!(
                                        target: target::REQUEST,
                                        event = event::REQUEST_RETRY,
                                        spider = spider.name(),
                                        spider_index = spider_idx,
                                        url = %url,
                                        domain = %domain,
                                        depth = queued.depth,
                                        attempt = queued.retry_count + 1,
                                        max_attempts = max,
                                        retry_in_ms = 0u128,
                                        error = %e,
                                        error_kind = e.kind().as_str(),
                                        "request.retry"
                                    );
                                    if !shutting_down
                                        && stats_vec[spider_idx].stop_reason.is_none()
                                    {
                                        stats_vec[spider_idx].record_retry(domain);
                                        #[cfg(feature = "otel")]
                                        crate::otel::record_retry_scheduled(
                                            spider.name(),
                                            Some(spider_idx),
                                            domain,
                                        );
                                        scheduler
                                            .push_request_force(FrontierRequest::new(
                                                queued.request.clone(),
                                                queued.depth,
                                                queued.retry_count + 1,
                                            ))
                                            .await;
                                        scheduler.check_health().await?;
                                        scheduler.ack(&scheduled).await?;
                                        continue;
                                    }
                                }
                                ErrorPolicy::Retry(_)
                                    if retry_policy.allows_spider_retry(&e) =>
                                {
                                    if !retry_exhausted_recorded {
                                        stats_vec[spider_idx].record_retry_exhausted(domain);
                                        #[cfg(feature = "otel")]
                                        crate::otel::record_retry_exhausted(
                                            spider.name(),
                                            Some(spider_idx),
                                            domain,
                                        );
                                        retry_exhausted_recorded = true;
                                    }
                                    tracing::warn!(
                                        target: target::REQUEST,
                                        event = event::REQUEST_RETRY_EXHAUSTED,
                                        spider = spider.name(),
                                        spider_index = spider_idx,
                                        url = %url,
                                        domain = %domain,
                                        depth = queued.depth,
                                        attempt = queued.retry_count,
                                        max_attempts = retry_policy.max_attempts,
                                        error = %e,
                                        error_kind = e.kind().as_str(),
                                        "request.retry_exhausted"
                                    );
                                }
                                ErrorPolicy::Retry(_) | ErrorPolicy::Skip => {
                                    tracing::warn!(
                                        target: target::REQUEST,
                                        event = event::REQUEST_SKIP,
                                        spider = spider.name(),
                                        spider_index = spider_idx,
                                        url = %url,
                                        domain = %domain,
                                        depth = queued.depth,
                                        attempt = queued.retry_count,
                                        error = %e,
                                        error_kind = e.kind().as_str(),
                                        "request.skip"
                                    );
                                }
                            }
                            if retry_exhausted_recorded {
                                scheduler
                                    .dead_letter(
                                        &scheduled,
                                        crate::frontier::DeadLetterReason::RetryExhausted,
                                    )
                                    .await?;
                            } else {
                                scheduler.ack(&scheduled).await?;
                            }
                        }
                        Some(Err(join_err)) => {
                            if let Some((spider_idx, AdmittedRequest { scheduled, admission })) =
                                task_context.remove(&join_err.id())
                            {
                                let (_, scheduler) = &spider_entries[spider_idx];
                                admission.finish();
                                scheduler
                                    .dead_letter(&scheduled, crate::frontier::DeadLetterReason::Failed)
                                    .await?;
                                let queued = scheduled.queued();
                                let (spider, _) = &spider_entries[spider_idx];
                                stats_vec[spider_idx]
                                    .record_error(queued.request.stats_domain());
                                #[cfg(feature = "otel")]
                                crate::otel::record_request_failed(
                                    spider.name(),
                                    Some(spider_idx),
                                    queued.request.stats_domain(),
                                    "task_panic",
                                );
                                observer
                                    .notify_with(|| crate::events::CrawlEvent::TaskPanicked {
                                        spider: spider.name().to_string(),
                                        spider_index: Some(spider_idx),
                                        domain: Some(queued.request.stats_domain().to_string()),
                                        url: Some(queued.request.url().to_string()),
                                        depth: Some(queued.depth),
                                    })
                                    .await?;
                                budgets.mark_if_reached(&mut stats_vec[spider_idx], start);
                            }
                            error!(
                                target: target::CRAWL,
                                event = event::CRAWL_TASK_PANIC,
                                error = %join_err,
                                "crawl.task_panic"
                            );
                        }
                        None => break,
                    }
                    if shutting_down && join_set.is_empty() {
                        break;
                    }
                }
            }
        }

        Ok(())
        }
        .await;

        if run_result.is_err() {
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
            for (_, admitted) in task_context.drain() {
                admitted.admission.finish();
            }
        }

        let mut teardown_error = None;
        for (_, scheduler) in &spider_entries {
            if let Err(e) = scheduler.flush().await {
                tracing::error!(
                    target: target::CRAWL,
                    event = event::CRAWL_ABORT,
                    error = %e,
                    "crawl.scheduler_flush_failed"
                );
                if teardown_error.is_none() {
                    teardown_error = Some(e);
                }
            }
        }
        if let Err(e) = store.flush().await {
            tracing::error!(
                target: target::CRAWL,
                event = event::CRAWL_ABORT,
                error = %e,
                "crawl.store_flush_failed"
            );
            if teardown_error.is_none() {
                teardown_error = Some(e);
            }
        }
        if let Some(buffered) = buffered_store {
            let store_stats = buffered.stats();
            for stats in &mut stats_vec {
                stats.store = store_stats;
            }
        }
        let elapsed = start.elapsed();
        for stats in &mut stats_vec {
            stats.duration = elapsed;
            if stats.stop_reason.is_none() {
                if stats.interrupted {
                    stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
                } else if run_result.is_ok() {
                    stats.stop_reason = Some(crate::stats::StopReason::FrontierExhausted);
                }
            }
        }

        for &i in &opened_spiders {
            let spider = &spider_entries[i].0;
            if let Err(e) = spider.close(&stats_vec[i]).await {
                tracing::error!(
                    target: target::CRAWL,
                    event = event::SPIDER_CLOSE_FAILED,
                    spider = spider.name(),
                    spider_index = i,
                    error = %e,
                    "spider.close_failed"
                );
            }
        }

        if let Err(e) = run_result {
            return Err(e);
        }
        if let Some(e) = teardown_error {
            return Err(e);
        }

        if let Some(config) = &stats_checkpoint {
            crate::stats_checkpoint::write_stats_checkpoints(config, stats_vec.clone()).await?;
        }

        for (i, (spider, _)) in spider_entries.iter().enumerate() {
            let rps = if elapsed.as_secs_f64() > 0.0 {
                stats_vec[i].pages_crawled as f64 / elapsed.as_secs_f64()
            } else {
                0.0
            };
            info!(
                target: target::CRAWL,
                event = event::CRAWL_COMPLETE,
                spider = spider.name(),
                spider_index = i,
                pages = stats_vec[i].pages_crawled,
                items = stats_vec[i].items_scraped,
                errors = stats_vec[i].errors,
                scheduled = stats_vec[i].scheduled,
                deduped = stats_vec[i].deduped,
                retries = stats_vec[i].retries,
                retry_exhausted = stats_vec[i].retry_exhausted,
                robots_blocked = stats_vec[i].robots_blocked,
                store_buffered = stats_vec[i].store.buffered,
                store_queued = stats_vec[i].store.queued,
                store_written = stats_vec[i].store.written,
                store_batches = stats_vec[i].store.batches,
                store_failed_writes = stats_vec[i].store.failed_writes,
                store_failed_batches = stats_vec[i].store.failed_batches,
                store_queue_full_waits = stats_vec[i].store.queue_full_waits,
                store_queue_wait_avg_secs =
                    stats_vec[i].store.average_queue_wait_per_item().as_secs_f64(),
                store_write_avg_batch_secs =
                    stats_vec[i].store.average_write_per_batch().as_secs_f64(),
                bytes = stats_vec[i].bytes_downloaded,
                pages_per_sec = format!("{rps:.1}"),
                stop_reason = stats_vec[i].stop_reason.map(crate::stats::StopReason::as_str),
                error_kinds = ?stats_vec[i].error_kinds,
                "crawl.complete"
            );
            let report = crate::stats::CrawlReport::from(stats_vec[i].clone());
            #[cfg(feature = "otel")]
            crate::otel::record_crawl_report(spider.name(), Some(i), &report);

            observer
                .notify_with(|| crate::events::CrawlEvent::CrawlFinished {
                    spider: spider.name().to_string(),
                    spider_index: Some(i),
                    stop_reason: stats_vec[i].stop_reason,
                    report,
                })
                .await?;
        }

        Ok(stats_vec)
    }
}
