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
    scheduler::{CrawlScheduler, SchedulerPoll},
    spider::Spider,
    stats::CrawlStats,
    store::ItemStore,
};

use super::{
    USER_AGENT,
    budget::CrawlBudgets,
    builder::CrawlEngine,
    erased::{ErasedSpider, SpiderErased},
    setup::{
        FetcherArgs, build_http_client, build_raw_fetcher, build_robots_cache, wrap_with_cache,
    },
    task::{RequestTaskOutput, TaskContext, is_cancelled, process_request_once, skip_reason},
};
use crate::scheduler::ScheduledRequest;

async fn update_live_stats(
    enabled: bool,
    live_stats: &Arc<tokio::sync::Mutex<CrawlStats>>,
    stats: &CrawlStats,
    start: std::time::Instant,
) {
    if enabled {
        let mut snap = live_stats.lock().await;
        *snap = stats.clone();
        snap.duration = start.elapsed();
    }
}

/// Owns a periodic background task, signaling cooperative cancellation and
/// aborting the task on drop if it has not already been shut down.
struct PeriodicTask {
    cancel: tokio::sync::watch::Sender<bool>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl PeriodicTask {
    fn spawn<F, Fut>(f: F) -> Self
    where
        F: FnOnce(tokio::sync::watch::Receiver<bool>) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (cancel, rx) = tokio::sync::watch::channel(false);
        let handle = tokio::spawn(f(rx));
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    fn request_stop(&self) {
        let _ = self.cancel.send(true);
    }

    async fn shutdown(&mut self) {
        self.request_stop();
        // Await via `&mut` so dropping `shutdown()` mid-await still leaves
        // `self.handle` populated for `Drop::drop` to abort.
        if let Some(handle) = self.handle.as_mut() {
            let _ = handle.await;
            self.handle = None;
        }
    }
}

impl Drop for PeriodicTask {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

async fn wait_for_tick(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    interval: std::time::Duration,
) -> bool {
    if *cancel.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        _ = cancel.changed() => false,
        _ = tokio::time::sleep(interval) => !*cancel.borrow(),
    }
}

async fn lock_live_stats<'a>(
    cancel: &mut tokio::sync::watch::Receiver<bool>,
    live: &'a tokio::sync::Mutex<CrawlStats>,
) -> Option<tokio::sync::MutexGuard<'a, CrawlStats>> {
    if *cancel.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        _ = cancel.changed() => None,
        guard = live.lock() => (!*cancel.borrow()).then_some(guard),
    }
}

async fn shutdown_periodic_tasks(
    metrics_task: &mut Option<PeriodicTask>,
    checkpoint_task: &mut Option<PeriodicTask>,
) {
    if let Some(task) = checkpoint_task.as_ref() {
        task.request_stop();
    }
    if let Some(task) = metrics_task.as_ref() {
        task.request_stop();
    }
    if let Some(task) = checkpoint_task.as_mut() {
        task.shutdown().await;
    }
    *checkpoint_task = None;
    if let Some(task) = metrics_task.as_mut() {
        task.shutdown().await;
    }
    *metrics_task = None;
}

struct CrawlLoopContext<'a> {
    start: std::time::Instant,
    budgets: &'a CrawlBudgets,
    live_stats_enabled: bool,
    live_stats: &'a Arc<tokio::sync::Mutex<CrawlStats>>,
    observer: &'a crate::hooks::CrawlObserver,
    stream_cancelled: &'a Option<Arc<std::sync::atomic::AtomicBool>>,
    spider: &'a Arc<dyn ErasedSpider>,
    scheduler: &'a CrawlScheduler,
    store: &'a Arc<dyn ItemStore>,
    middleware: &'a Arc<Vec<Arc<dyn Middleware>>>,
    pipelines: &'a Arc<Vec<Arc<dyn Pipeline>>>,
    concurrency: usize,
    retry_policy: &'a crate::retry::RetryPolicy,
    robots_cache: &'a Option<Arc<crate::robots::RobotsCache>>,
    client: &'a reqwest::Client,
    fetcher: &'a Arc<dyn crate::fetch::Fetcher>,
}

impl CrawlEngine {
    /// Consume the engine, run the spider, and return crawl statistics.
    pub async fn run<S>(self, spider: S) -> Result<CrawlStats, KumoError>
    where
        S: Spider + 'static,
    {
        let start = std::time::Instant::now();
        let budgets = CrawlBudgets {
            max_pages: self.max_pages,
            max_items: self.max_items,
            max_duration: self.max_duration,
            max_errors: self.max_errors,
        };
        let metrics_interval = self.metrics_interval;
        let stats_checkpoint = self.stats_checkpoint;
        let live_stats_enabled = metrics_interval.is_some() || stats_checkpoint.is_some();
        let observer = crate::hooks::CrawlObserver::new(
            self.events.clone(),
            crate::hooks::HookDispatcher::new(self.hooks, self.hook_error_policy),
        );
        let stream_cancelled = self.stream_cancelled.clone();
        let spider: Arc<dyn ErasedSpider> = Arc::new(SpiderErased(spider));
        let frontier: Arc<dyn Frontier> = self
            .frontier
            .unwrap_or_else(|| Arc::new(MemoryFrontier::new(self.max_urls)));
        let scheduler = CrawlScheduler::from_arc(frontier, self.politeness_policy)
            .with_fingerprint_policy(self.fingerprint_policy);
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

        // Warn if both AutoThrottle and RateLimiter are registered â€” they compound delays.
        {
            let has_throttle = middleware
                .iter()
                .any(|mw| std::any::type_name_of_val(mw.as_ref()).contains("AutoThrottle"));
            let has_limiter = middleware
                .iter()
                .any(|mw| std::any::type_name_of_val(mw.as_ref()).contains("RateLimiter"));
            if has_throttle && has_limiter {
                tracing::warn!(
                    target: target::CRAWL,
                    event = "crawl.middleware_conflict",
                    middleware_a = "AutoThrottle",
                    middleware_b = "RateLimiter",
                    "Both AutoThrottle and RateLimiter are registered. \
                     They apply delays independently and will compound. \
                     Consider using only one."
                );
            }
        }
        let concurrency = self.concurrency;
        let retry_policy = self.retry_policy;
        let robots_cache = build_robots_cache(self.respect_robots, self.robots_ttl);
        let client_policy = crate::fetch::client_policy::HttpClientPolicy::new(
            concurrency,
            self.request_timeout,
            USER_AGENT,
        );
        let client = build_http_client(&client_policy, self.http_client_builder)?;
        let fetcher = build_raw_fetcher(FetcherArgs {
            fetcher_override: self.fetcher_override,
            client: client.clone(),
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
        let fetcher = wrap_with_cache(fetcher, self.cache_dir, self.cache_ttl)?;

        let mut stats = CrawlStats::default();

        spider.open().await?;

        let start_urls = spider.start_urls();
        observer
            .notify_with(|| crate::events::CrawlEvent::CrawlStarted {
                spider: spider.name().to_string(),
                spider_index: None,
                start_urls: start_urls.len(),
            })
            .await?;
        info!(
            target: target::CRAWL,
            event = event::CRAWL_START,
            spider = spider.name(),
            start_urls = start_urls.len(),
            "crawl.start"
        );
        for url in start_urls {
            let request = CrawlRequest::get(url.clone());
            let domain = request.stats_domain().to_string();
            if let Some(reason) = skip_reason(&request, 0, spider.as_ref()) {
                observer
                    .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                        spider: spider.name().to_string(),
                        spider_index: None,
                        url,
                        domain,
                        depth: 0,
                        reason,
                    })
                    .await?;
                #[cfg(feature = "otel")]
                crate::otel::record_request_skipped(
                    spider.name(),
                    None,
                    request.stats_domain(),
                    reason,
                );
                continue;
            }
            if scheduler.push_request(request, 0).await {
                stats.record_scheduled(&domain);
                #[cfg(feature = "otel")]
                crate::otel::record_request_scheduled(spider.name(), None, &domain);
                observer
                    .notify_with(|| crate::events::CrawlEvent::RequestScheduled {
                        spider: spider.name().to_string(),
                        spider_index: None,
                        url,
                        domain,
                        depth: 0,
                    })
                    .await?;
            } else {
                stats.record_deduped(&domain);
                #[cfg(feature = "otel")]
                {
                    crate::otel::record_request_deduped(spider.name(), None, &domain);
                    crate::otel::record_request_skipped(
                        spider.name(),
                        None,
                        &domain,
                        crate::events::RequestSkipReason::Duplicate,
                    );
                }
                observer
                    .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                        spider: spider.name().to_string(),
                        spider_index: None,
                        url,
                        domain,
                        depth: 0,
                        reason: crate::events::RequestSkipReason::Duplicate,
                    })
                    .await?;
            }
        }

        // Spawn periodic metrics logger and checkpoint writer if configured.
        let live_stats = Arc::new(tokio::sync::Mutex::new(CrawlStats::default()));
        let mut metrics_task = metrics_interval.map(|interval| {
            let live = live_stats.clone();
            PeriodicTask::spawn(move |mut cancel| async move {
                while wait_for_tick(&mut cancel, interval).await {
                    let Some(s) = lock_live_stats(&mut cancel, &live).await else {
                        break;
                    };
                    tracing::info!(
                        target: target::CRAWL,
                        event = event::CRAWL_METRICS,
                        pages = s.pages_crawled,
                        items = s.items_scraped,
                        errors = s.errors,
                        retries = s.retries,
                        retry_exhausted = s.retry_exhausted,
                        store_queued = s.store.queued,
                        store_written = s.store.written,
                        store_failed_writes = s.store.failed_writes,
                        store_queue_full_waits = s.store.queue_full_waits,
                        bytes = s.bytes_downloaded,
                        elapsed_secs = s.duration.as_secs_f64(),
                        "crawl.metrics"
                    );
                }
            })
        });
        let mut checkpoint_task = stats_checkpoint.clone().map(|config| {
            let live = live_stats.clone();
            let checkpoint_start = start;
            PeriodicTask::spawn(move |mut cancel| async move {
                while wait_for_tick(&mut cancel, config.interval()).await {
                    let Some(guard) = lock_live_stats(&mut cancel, &live).await else {
                        break;
                    };
                    let mut stats = guard.clone();
                    drop(guard);
                    if *cancel.borrow() {
                        break;
                    }
                    stats.duration = checkpoint_start.elapsed();
                    if let Err(e) =
                        crate::stats_checkpoint::write_stats_checkpoint(&config, stats).await
                    {
                        tracing::warn!(
                            target: target::CRAWL,
                            event = "crawl.stats_checkpoint_failed",
                            path = %config.path().display(),
                            error = %e,
                            "crawl.stats_checkpoint_failed"
                        );
                    }
                }
            })
        });

        let crawl_result = run_crawl_loop(
            CrawlLoopContext {
                start,
                budgets: &budgets,
                live_stats_enabled,
                live_stats: &live_stats,
                observer: &observer,
                stream_cancelled: &stream_cancelled,
                spider: &spider,
                scheduler: &scheduler,
                store: &store,
                middleware: &middleware,
                pipelines: &pipelines,
                concurrency,
                retry_policy: &retry_policy,
                robots_cache: &robots_cache,
                client: &client,
                fetcher: &fetcher,
            },
            &mut stats,
        )
        .await;

        shutdown_periodic_tasks(&mut metrics_task, &mut checkpoint_task).await;
        crawl_result?;

        if let Some(buffered) = buffered_store {
            stats.store = buffered.stats();
        }
        stats.duration = start.elapsed();
        if stats.stop_reason.is_none() {
            stats.stop_reason = if stats.interrupted {
                Some(crate::stats::StopReason::Interrupted)
            } else {
                Some(crate::stats::StopReason::FrontierExhausted)
            };
        }
        if let Some(config) = &stats_checkpoint {
            crate::stats_checkpoint::write_stats_checkpoint(config, stats.clone()).await?;
        }

        // close() errors are intentionally not propagated â€” the crawl and store
        // flush completed successfully. Cleanup failures are logged only.
        if let Err(e) = spider.close(&stats).await {
            tracing::error!(
                target: target::CRAWL,
                event = event::SPIDER_CLOSE_FAILED,
                spider = spider.name(),
                error = %e,
                "spider.close_failed"
            );
        }

        let rps = if stats.duration.as_secs_f64() > 0.0 {
            stats.pages_crawled as f64 / stats.duration.as_secs_f64()
        } else {
            0.0
        };
        info!(
            target: target::CRAWL,
            event = event::CRAWL_COMPLETE,
            spider = spider.name(),
            pages = stats.pages_crawled,
            items = stats.items_scraped,
            errors = stats.errors,
            scheduled = stats.scheduled,
            deduped = stats.deduped,
            retries = stats.retries,
            retry_exhausted = stats.retry_exhausted,
            robots_blocked = stats.robots_blocked,
            store_buffered = stats.store.buffered,
            store_queued = stats.store.queued,
            store_written = stats.store.written,
            store_batches = stats.store.batches,
            store_failed_writes = stats.store.failed_writes,
            store_failed_batches = stats.store.failed_batches,
            store_queue_full_waits = stats.store.queue_full_waits,
            store_queue_wait_avg_secs = stats.store.average_queue_wait_per_item().as_secs_f64(),
            store_write_avg_batch_secs = stats.store.average_write_per_batch().as_secs_f64(),
            bytes = stats.bytes_downloaded,
            duration_secs = stats.duration.as_secs_f64(),
            pages_per_sec = format!("{rps:.1}"),
            interrupted = stats.interrupted,
            stop_reason = stats.stop_reason.map(crate::stats::StopReason::as_str),
            error_kinds = ?stats.error_kinds,
            "crawl.complete"
        );

        let report = crate::stats::CrawlReport::from(stats.clone());
        #[cfg(feature = "otel")]
        crate::otel::record_crawl_report(spider.name(), None, &report);

        observer
            .notify_with(|| crate::events::CrawlEvent::CrawlFinished {
                spider: spider.name().to_string(),
                spider_index: None,
                stop_reason: stats.stop_reason,
                report,
            })
            .await?;

        Ok(stats)
    }
}

async fn run_crawl_loop(
    ctx: CrawlLoopContext<'_>,
    stats: &mut CrawlStats,
) -> Result<(), KumoError> {
    let CrawlLoopContext {
        start,
        budgets,
        live_stats_enabled,
        live_stats,
        observer,
        stream_cancelled,
        spider,
        scheduler,
        store,
        middleware,
        pipelines,
        concurrency,
        retry_policy,
        robots_cache,
        client,
        fetcher,
    } = ctx;

    type TaskResult = (ScheduledRequest, Result<RequestTaskOutput, KumoError>);
    let mut join_set: JoinSet<TaskResult> = JoinSet::new();
    let mut task_context = HashMap::new();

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

    loop {
        if is_cancelled(stream_cancelled) {
            shutting_down = true;
            stats.interrupted = true;
            stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
        }

        if !shutting_down && budgets.mark_if_reached(stats, start) {
            shutting_down = true;
        }

        let mut next_scheduler_wait: Option<std::time::Duration> = None;

        if !shutting_down {
            // Fill up to the concurrency limit.
            while join_set.len() < concurrency {
                match scheduler.poll_ready().await {
                    SchedulerPoll::Ready(queued) => {
                        let scheduled = *queued;
                        let queued = scheduled.queued.clone();
                        // Check robots.txt before dispatching.
                        if let Some(cache) = robots_cache.as_ref()
                            && !cache.is_request_allowed(client, queued.request()).await
                        {
                            observer
                                .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                    spider: spider.name().to_string(),
                                    spider_index: None,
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
                                url = %queued.request.url(),
                                domain = %queued.request.stats_domain(),
                                depth = queued.depth,
                                attempt = queued.retry_count,
                                "request.robots_blocked"
                            );
                            stats.record_robots_blocked(queued.request.stats_domain());
                            #[cfg(feature = "otel")]
                            crate::otel::record_robots_blocked(
                                spider.name(),
                                None,
                                queued.request.stats_domain(),
                            );
                            update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                            scheduler.finish(&queued).await;
                            scheduler.ack(&scheduled).await?;
                            continue;
                        }
                        if let Some(cache) = robots_cache.as_ref()
                            && let Some(delay) =
                                cache.request_crawl_delay(client, queued.request()).await
                        {
                            scheduler
                                .observe_request_robots_crawl_delay(queued.request(), delay)
                                .await;
                        }

                        let ctx = TaskContext {
                            spider: spider.clone(),
                            spider_index: None,
                            store: store.clone(),
                            middleware: middleware.clone(),
                            pipelines: pipelines.clone(),
                            fetcher: fetcher.clone(),
                            observer: observer.clone(),
                            stream_cancelled: stream_cancelled.clone(),
                        };

                        let task_scheduled = scheduled.clone();
                        let task_id = join_set
                            .spawn(async move {
                                let result =
                                    process_request_once(&task_scheduled.queued, &ctx).await;
                                (task_scheduled, result)
                            })
                            .id();
                        task_context.insert(task_id, scheduled);
                    }
                    SchedulerPoll::Pending(wait) => {
                        next_scheduler_wait =
                            Some(next_scheduler_wait.map_or(wait, |current| current.min(wait)));
                        break;
                    }
                    // Frontier currently empty â€” tasks may still add URLs.
                    SchedulerPoll::Empty => break,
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
            if shutting_down {
                break;
            }
            if scheduler.is_empty().await {
                break;
            }
            tokio::time::sleep(next_wake.unwrap_or(std::time::Duration::from_millis(10))).await;
            continue;
        }

        let scheduler_sleep =
            tokio::time::sleep(next_wake.unwrap_or(std::time::Duration::from_secs(24 * 60 * 60)));
        tokio::pin!(scheduler_sleep);

        tokio::select! {
            _ = &mut scheduler_sleep, if next_wake.is_some() => {
                continue;
            }
            _ = &mut shutdown, if !shutting_down => {
                shutting_down = true;
                stats.interrupted = true;
                stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
            }
            result = join_set.join_next_with_id() => {
                match result {
                    Some(Ok((task_id, (scheduled, Ok(output))))) => {
                        task_context.remove(&task_id);
                        let queued = scheduled.queued.clone();
                        scheduler.finish(&queued).await;
                        stats.record_completed(queued.request.stats_domain());
                        stats.pages_crawled += 1;
                        stats.items_scraped += output.item_count;
                        stats.bytes_downloaded += output.bytes_downloaded;
                        stats.timings += output.timings;
                        stats.record_fetch_stats(output.fetch_stats);
                        #[cfg(feature = "otel")]
                        crate::otel::record_fetch_latency(
                            spider.name(),
                            None,
                            output.timings.fetch,
                        );
                        if is_cancelled(stream_cancelled) {
                            shutting_down = true;
                            stats.interrupted = true;
                            stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
                        }
                        update_live_stats(live_stats_enabled, live_stats, stats, start).await;

                        if !shutting_down && budgets.mark_if_reached(stats, start) {
                            shutting_down = true;
                        }

                        if !shutting_down {
                            for (follow_request, follow_depth) in output.follows {
                                if let Some(reason) =
                                    skip_reason(&follow_request, follow_depth, spider.as_ref())
                                {
                                    observer
                                        .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                            spider: spider.name().to_string(),
                                            spider_index: None,
                                            domain: follow_request.stats_domain().to_string(),
                                            url: follow_request.url().to_string(),
                                            depth: follow_depth,
                                            reason,
                                        })
                                        .await?;
                                    #[cfg(feature = "otel")]
                                    crate::otel::record_request_skipped(
                                        spider.name(),
                                        None,
                                        follow_request.stats_domain(),
                                        reason,
                                    );
                                } else {
                                    let domain = follow_request.stats_domain().to_string();
                                    let event_url = observer
                                        .is_enabled()
                                        .then(|| follow_request.url().to_string());
                                    if scheduler.push_request(follow_request, follow_depth).await {
                                        stats.record_scheduled(&domain);
                                        #[cfg(feature = "otel")]
                                        crate::otel::record_request_scheduled(
                                            spider.name(),
                                            None,
                                            &domain,
                                        );
                                        observer
                                            .notify_with(|| crate::events::CrawlEvent::RequestScheduled {
                                                spider: spider.name().to_string(),
                                                spider_index: None,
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
                                                None,
                                                &domain,
                                            );
                                            crate::otel::record_request_skipped(
                                                spider.name(),
                                                None,
                                                &domain,
                                                crate::events::RequestSkipReason::Duplicate,
                                            );
                                        }
                                        observer
                                            .notify_with(|| crate::events::CrawlEvent::RequestSkipped {
                                                spider: spider.name().to_string(),
                                                spider_index: None,
                                                url: event_url.expect(
                                                    "enabled observer has a request URL",
                                                ),
                                                domain,
                                                depth: follow_depth,
                                                reason: crate::events::RequestSkipReason::Duplicate,
                                            })
                                            .await?;
                                    }
                                    update_live_stats(
                                        live_stats_enabled,
                                        live_stats,
                                        stats,
                                        start,
                                    )
                                    .await;
                                }
                            }
                        }
                        scheduler.ack(&scheduled).await?;
                    }
                    Some(Ok((task_id, (scheduled, Err(e))))) => {
                        task_context.remove(&task_id);
                        let queued = scheduled.queued.clone();
                        scheduler.finish(&queued).await;
                        let url = queued.request.url();
                        if e.kind() == crate::error::KumoErrorKind::Hook {
                            scheduler.release(&scheduled).await?;
                            return Err(e);
                        }
                        // Notify all middleware of the permanent failure.
                        for mw in middleware.iter() {
                            mw.on_error(url, &e).await;
                        }
                        let domain = queued.request.stats_domain();
                        let retry_policy_exhausted = retry_policy.max_attempts > 0
                            && retry_policy.is_retriable(&e)
                            && queued.retry_count >= retry_policy.max_attempts;
                        if !shutting_down
                            && queued.retry_count < retry_policy.max_attempts
                            && retry_policy.is_retriable(&e)
                        {
                            let retry_delay_hint =
                                middleware.iter().find_map(|mw| mw.retry_delay(url, &e));
                            let delay = retry_policy
                                .delay_for_with_hint(queued.retry_count, retry_delay_hint);
                            stats.record_retry(domain);
                            #[cfg(feature = "otel")]
                            crate::otel::record_retry_scheduled(spider.name(), None, domain);
                            update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                            observer
                                .notify_with(|| crate::events::CrawlEvent::RequestRetried {
                                    spider: spider.name().to_string(),
                                    spider_index: None,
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
                            scheduler.ack(&scheduled).await?;
                            continue;
                        }

                        let mut retry_exhausted_recorded = false;
                        if retry_policy_exhausted {
                            stats.record_retry_exhausted(domain);
                            #[cfg(feature = "otel")]
                            crate::otel::record_retry_exhausted(spider.name(), None, domain);
                            retry_exhausted_recorded = true;
                        }
                        stats.record_error_kind(domain, e.kind());
                        #[cfg(feature = "otel")]
                        crate::otel::record_request_failed(
                            spider.name(),
                            None,
                            domain,
                            e.kind().as_str(),
                        );
                        observer
                            .notify_with(|| crate::events::CrawlEvent::RequestFailed {
                                spider: spider.name().to_string(),
                                spider_index: None,
                                url: url.to_string(),
                                domain: domain.to_string(),
                                depth: queued.depth,
                                attempt: queued.retry_count,
                                error_kind: e.kind(),
                                retry_exhausted: retry_policy_exhausted,
                            })
                            .await?;
                        update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                        if !shutting_down && budgets.mark_if_reached(stats, start) {
                            shutting_down = true;
                        }
                        match spider.on_error(url, &e) {
                            ErrorPolicy::Abort => {
                                error!(
                                    target: target::CRAWL,
                                    event = event::CRAWL_ABORT,
                                    spider = spider.name(),
                                    url = %url,
                                    domain = %domain,
                                    depth = queued.depth,
                                    attempt = queued.retry_count,
                                    error = %e,
                                    error_kind = e.kind().as_str(),
                                    "crawl.abort"
                                );
                                scheduler.release(&scheduled).await?;
                                return Err(e);
                            }
                            ErrorPolicy::Retry(max) if queued.retry_count < max => {
                                observer
                                    .notify_with(|| crate::events::CrawlEvent::RequestRetried {
                                        spider: spider.name().to_string(),
                                        spider_index: None,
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
                                if !shutting_down {
                                    stats.record_retry(domain);
                                    #[cfg(feature = "otel")]
                                    crate::otel::record_retry_scheduled(
                                        spider.name(),
                                        None,
                                        domain,
                                    );
                                    update_live_stats(
                                        live_stats_enabled,
                                        live_stats,
                                        stats,
                                        start,
                                    )
                                    .await;
                                    scheduler.push_request_force(FrontierRequest::new(
                                        queued.request.clone(),
                                        queued.depth,
                                        queued.retry_count + 1,
                                    )).await;
                                    scheduler.ack(&scheduled).await?;
                                    continue;
                                }
                            }
                            ErrorPolicy::Retry(_) => {
                                if !retry_exhausted_recorded {
                                    stats.record_retry_exhausted(domain);
                                    #[cfg(feature = "otel")]
                                    crate::otel::record_retry_exhausted(
                                        spider.name(),
                                        None,
                                        domain,
                                    );
                                    retry_exhausted_recorded = true;
                                    update_live_stats(
                                        live_stats_enabled,
                                        live_stats,
                                        stats,
                                        start,
                                    )
                                    .await;
                                }
                                tracing::warn!(
                                    target: target::REQUEST,
                                    event = event::REQUEST_RETRY_EXHAUSTED,
                                    spider = spider.name(),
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
                            ErrorPolicy::Skip => {
                                tracing::warn!(
                                    target: target::REQUEST,
                                    event = event::REQUEST_SKIP,
                                    spider = spider.name(),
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
                        if let Some(scheduled) = task_context.remove(&join_err.id()) {
                            let queued = scheduled.queued.clone();
                            scheduler.finish(&queued).await;
                            scheduler
                                .dead_letter(
                                    &scheduled,
                                    crate::frontier::DeadLetterReason::Failed,
                                )
                                .await?;
                            stats.record_error(queued.request.stats_domain());
                            #[cfg(feature = "otel")]
                            crate::otel::record_request_failed(
                                spider.name(),
                                None,
                                queued.request.stats_domain(),
                                "task_panic",
                            );
                            observer
                                .notify_with(|| crate::events::CrawlEvent::TaskPanicked {
                                    spider: spider.name().to_string(),
                                    spider_index: None,
                                    domain: Some(queued.request.stats_domain().to_string()),
                                    url: Some(queued.request.url().to_string()),
                                    depth: Some(queued.depth),
                                })
                                .await?;
                            update_live_stats(live_stats_enabled, live_stats, stats, start)
                                .await;
                            if !shutting_down && budgets.mark_if_reached(stats, start) {
                                shutting_down = true;
                            }
                        } else {
                            stats.errors += 1;
                            observer
                                .notify_with(|| crate::events::CrawlEvent::TaskPanicked {
                                    spider: spider.name().to_string(),
                                    spider_index: None,
                                    domain: None,
                                    url: None,
                                    depth: None,
                                })
                                .await?;
                            update_live_stats(live_stats_enabled, live_stats, stats, start)
                                .await;
                            if !shutting_down && budgets.mark_if_reached(stats, start) {
                                shutting_down = true;
                            }
                        }
                        error!(
                            target: target::CRAWL,
                            event = event::CRAWL_TASK_PANIC,
                            spider = spider.name(),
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

    scheduler.flush().await?;
    store.flush().await?;
    Ok(())
}
