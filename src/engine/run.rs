use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use tokio::task::JoinSet;
use tracing::{error, info};

use crate::{
    error::KumoError,
    fetch::redirect::Recovery,
    frontier::{Frontier, memory::MemoryFrontier},
    logging::{event, target},
    middleware::{Middleware, retry_delay_for_attempt},
    pipeline::Pipeline,
    request::{CrawlRequest, FrontierRequest},
    retry::RetryDecision,
    scheduler::{
        AdmittedRequest, CrawlScheduler, InitialAdmission, ScheduledRequest, SchedulerPoll,
    },
    spider::Spider,
    stats::CrawlStats,
    store::ItemStore,
};

use super::{
    USER_AGENT,
    budget::CrawlBudgets,
    builder::CrawlEngine,
    erased::{ErasedSpider, SpiderErased},
    setup::{EngineFetch, EngineFetcher, FetcherArgs, build_fetcher},
    task::{
        RequestTaskFailure, RequestTaskOutput, TaskContext, is_cancelled, process_request_once,
        skip_reason,
    },
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaseState {
    /// Lease was acquired via `scheduler.poll_ready()` and no settlement
    /// (`ack`, `release`, or `dead_letter`) has been attempted yet.
    ConfirmedUnsettled,
    /// A settlement operation (`ack`, `release`, or `dead_letter`) succeeded.
    ConfirmedSettled,
    /// Actual backend expiry passed and recovery belongs to the frontier.
    Expired,
    /// A settlement operation was attempted and failed, leaving durable lease
    /// state unknown (e.g., partial flush or dropped network reply). Must not
    /// be blindly re-released during teardown.
    UnknownOutcome,
}

struct TrackedRequest {
    scheduled: ScheduledRequest,
    admission: InitialAdmission,
    lease_state: LeaseState,
    durable_output_started: Option<Arc<AtomicBool>>,
}

impl TrackedRequest {
    fn new(
        AdmittedRequest {
            scheduled,
            admission,
        }: AdmittedRequest,
    ) -> Self {
        Self {
            scheduled,
            admission,
            lease_state: LeaseState::ConfirmedUnsettled,
            durable_output_started: None,
        }
    }

    fn queued(&self) -> &FrontierRequest {
        self.scheduled.queued()
    }

    fn finish_admission(&mut self) {
        std::mem::take(&mut self.admission).finish();
    }

    fn output_started(&self) -> bool {
        self.durable_output_started
            .as_ref()
            .is_some_and(|started| started.load(Ordering::Acquire))
    }

    fn can_settle(&mut self) -> bool {
        if self.lease_state != LeaseState::ConfirmedUnsettled {
            return false;
        }
        if self
            .scheduled
            .expires_at()
            .is_some_and(|expiry| expiry <= SystemTime::now())
        {
            self.lease_state = LeaseState::Expired;
            return false;
        }
        true
    }

    async fn defer(
        &mut self,
        scheduler: &CrawlScheduler,
        recovery: Recovery,
    ) -> Result<(), KumoError> {
        if !self.can_settle() {
            return Ok(());
        }
        scheduler.defer(&self.scheduled, recovery.delay(), recovery.reason());
        self.lease_state = LeaseState::UnknownOutcome;
        self.lease_state = if scheduler.return_deferred(&self.scheduled).await? {
            LeaseState::ConfirmedSettled
        } else {
            LeaseState::Expired
        };
        Ok(())
    }

    async fn ack(&mut self, scheduler: &CrawlScheduler) -> Result<(), KumoError> {
        if !self.can_settle() {
            return Ok(());
        }
        // Transition to `UnknownOutcome` before awaiting so any settlement
        // failure leaves the lease ineligible for blind re-release.
        self.lease_state = LeaseState::UnknownOutcome;
        scheduler.ack(&self.scheduled).await?;
        self.lease_state = LeaseState::ConfirmedSettled;
        Ok(())
    }

    async fn dead_letter(
        &mut self,
        scheduler: &CrawlScheduler,
        reason: crate::frontier::DeadLetterReason,
    ) -> Result<(), KumoError> {
        if !self.can_settle() {
            return Ok(());
        }
        self.lease_state = LeaseState::UnknownOutcome;
        scheduler.dead_letter(&self.scheduled, reason).await?;
        self.lease_state = LeaseState::ConfirmedSettled;
        Ok(())
    }

    async fn release_if_unsettled(&mut self, scheduler: &CrawlScheduler) -> Result<(), KumoError> {
        if !self.can_settle() {
            return Ok(());
        }
        self.lease_state = LeaseState::UnknownOutcome;
        scheduler.release(&self.scheduled).await?;
        self.lease_state = LeaseState::ConfirmedSettled;
        Ok(())
    }
}

struct CrawlLoopState {
    join_set: JoinSet<Result<RequestTaskOutput, RequestTaskFailure>>,
    task_context: HashMap<tokio::task::Id, TrackedRequest>,
    current_request: Option<TrackedRequest>,
}

impl CrawlLoopState {
    fn new() -> Self {
        Self {
            join_set: JoinSet::new(),
            task_context: HashMap::new(),
            current_request: None,
        }
    }
}

fn mark_stream_interrupted(shutting_down: &mut bool, stats: &mut CrawlStats) {
    *shutting_down = true;
    stats.interrupted = true;
    stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
}

async fn release_current_request(
    state: &mut CrawlLoopState,
    scheduler: &CrawlScheduler,
) -> Result<(), KumoError> {
    if let Some(tracked) = state.current_request.as_mut() {
        tracked.finish_admission();
        tracked.release_if_unsettled(scheduler).await?;
    }
    state.current_request = None;
    Ok(())
}

async fn wait_for_stream_cancellation(cancelled: &Option<Arc<super::stream::StreamCancellation>>) {
    if let Some(cancelled) = cancelled {
        cancelled.cancelled().await;
    } else {
        std::future::pending::<()>().await;
    }
}

async fn seed_crawl(
    spider: &Arc<dyn ErasedSpider>,
    scheduler: &CrawlScheduler,
    observer: &crate::hooks::CrawlObserver,
    stream_cancelled: &Option<Arc<super::stream::StreamCancellation>>,
    stats: &mut CrawlStats,
) -> Result<(), KumoError> {
    let start_urls = spider.start_urls();
    observer
        .notify_with(|| crate::events::CrawlEvent::CrawlStarted {
            spider: spider.name().to_string(),
            spider_index: None,
            start_urls: start_urls.len(),
        })
        .await?;
    if is_cancelled(stream_cancelled) {
        return Ok(());
    }
    info!(
        target: target::CRAWL,
        event = event::CRAWL_START,
        spider = spider.name(),
        start_urls = start_urls.len(),
        "crawl.start"
    );
    for url in start_urls {
        if is_cancelled(stream_cancelled) {
            break;
        }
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
        if is_cancelled(stream_cancelled) {
            break;
        }
        let pushed = scheduler.push_request(request, 0).await;
        scheduler.check_health().await?;
        if pushed {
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
    Ok(())
}

async fn flush_scheduler_and_store(
    scheduler: &CrawlScheduler,
    store: &Arc<dyn ItemStore>,
    spider_name: &str,
    primary_error: Option<KumoError>,
) -> Option<KumoError> {
    let mut primary = primary_error;

    if let Err(err) = scheduler.flush().await {
        if primary.is_some() {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.teardown_scheduler_flush_failed",
                spider = spider_name,
                error = %err,
                error_kind = err.kind().as_str(),
                "scheduler.flush failed during error teardown"
            );
        } else {
            primary = Some(err);
        }
    }

    if let Err(err) = store.flush().await {
        if primary.is_some() {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.teardown_store_flush_failed",
                spider = spider_name,
                error = %err,
                error_kind = err.kind().as_str(),
                "store.flush failed during teardown"
            );
        } else {
            primary = Some(err);
        }
    }

    primary
}

async fn close_spider_best_effort(spider: &Arc<dyn ErasedSpider>, stats: &CrawlStats) {
    // On successful runs, close() errors are intentionally not propagated --
    // the crawl and store flush completed successfully. On error teardown,
    // close() still runs as best-effort cleanup while preserving the primary error.
    if let Err(e) = spider.close(stats).await {
        tracing::error!(
            target: target::CRAWL,
            event = event::SPIDER_CLOSE_FAILED,
            spider = spider.name(),
            error = %e,
            "spider.close_failed"
        );
    }
}

struct CrawlLoopContext<'a> {
    start: std::time::Instant,
    budgets: &'a CrawlBudgets,
    live_stats_enabled: bool,
    live_stats: &'a Arc<tokio::sync::Mutex<CrawlStats>>,
    observer: &'a crate::hooks::CrawlObserver,
    stream_cancelled: &'a Option<Arc<super::stream::StreamCancellation>>,
    stream_sender: &'a Option<tokio::sync::mpsc::Sender<serde_json::Value>>,
    spider: &'a Arc<dyn ErasedSpider>,
    scheduler: &'a CrawlScheduler,
    store: &'a Arc<dyn ItemStore>,
    durable_output: bool,
    flush_request_output: bool,
    middleware: &'a Arc<Vec<Arc<dyn Middleware>>>,
    pipelines: &'a Arc<Vec<Arc<dyn Pipeline>>>,
    concurrency: usize,
    retry_policy: &'a crate::retry::RetryPolicy,
    robots_cache: &'a Option<Arc<crate::robots::RobotsCache>>,
    client: &'a reqwest::Client,
    fetcher: &'a EngineFetcher,
}

impl CrawlEngine {
    /// Consume the engine, run the spider, and return crawl statistics.
    /// Lease-backed crawls validate their frontier and store before startup.
    pub async fn run<S>(self, spider: S) -> Result<CrawlStats, KumoError>
    where
        S: Spider + 'static,
    {
        let durable_output = self.validate_durable_pairing(false)?;
        let flush_request_output = durable_output && self.store_buffer.is_some();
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
        let stream_sender = self.stream_sender.clone();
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

        let mut stats = CrawlStats::default();

        spider.open().await?;

        // All awaited error exits after `spider.open()` route through single-run
        // teardown below (stopping periodic tasks, flushing scheduler and store
        // independently, and closing the spider while preserving the primary error).
        // Externally dropping the `run()` future cannot execute async cleanup on
        // `Drop`; `PeriodicTask::drop` and `JoinSet::drop` only request task abort.
        let mut metrics_task: Option<PeriodicTask> = None;
        let mut checkpoint_task: Option<PeriodicTask> = None;

        let crawl_result = match seed_crawl(
            &spider,
            &scheduler,
            &observer,
            &stream_cancelled,
            &mut stats,
        )
        .await
        {
            Ok(()) => {
                // Spawn periodic metrics logger and checkpoint writer if configured.
                let live_stats = Arc::new(tokio::sync::Mutex::new(CrawlStats::default()));
                metrics_task = metrics_interval.map(|interval| {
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
                checkpoint_task = stats_checkpoint.clone().map(|config| {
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
                                crate::stats_checkpoint::write_stats_checkpoint(&config, stats)
                                    .await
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

                run_crawl_loop(
                    CrawlLoopContext {
                        start,
                        budgets: &budgets,
                        live_stats_enabled,
                        live_stats: &live_stats,
                        observer: &observer,
                        stream_cancelled: &stream_cancelled,
                        stream_sender: &stream_sender,
                        spider: &spider,
                        scheduler: &scheduler,
                        store: &store,
                        durable_output,
                        flush_request_output,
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
                .await
            }
            Err(err) => Err(err),
        };

        // Stop and join periodic writers before final checkpointing or returning,
        // preserving Stage A ordering guarantees on both normal and error exits.
        shutdown_periodic_tasks(&mut metrics_task, &mut checkpoint_task).await;

        if let Some(cancelled) = &stream_cancelled {
            // Successful channel enqueues remain accepted even if a later
            // hook fails or cancellation aborts a sibling request task.
            stats.items_scraped = cancelled.delivered_items();
        }

        let primary_error =
            flush_scheduler_and_store(&scheduler, &store, spider.name(), crawl_result.err()).await;

        if let Some(buffered) = buffered_store {
            stats.store = buffered.stats();
        }
        stats.duration = start.elapsed();

        if let Some(err) = primary_error {
            close_spider_best_effort(&spider, &stats).await;
            return Err(err);
        }

        if stats.stop_reason.is_none() {
            stats.stop_reason = if stats.interrupted {
                Some(crate::stats::StopReason::Interrupted)
            } else {
                Some(crate::stats::StopReason::FrontierExhausted)
            };
        }

        let checkpoint_result = if let Some(config) = &stats_checkpoint {
            crate::stats_checkpoint::write_stats_checkpoint(config, stats.clone()).await
        } else {
            Ok(())
        };

        close_spider_best_effort(&spider, &stats).await;
        checkpoint_result?;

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

async fn teardown_crawl_loop_on_error(
    scheduler: &CrawlScheduler,
    state: &mut CrawlLoopState,
    spider_name: &str,
) {
    // 1. Stop all outstanding request tasks and wait until every task has
    //    terminated before releasing eligible leases or flushing stores.
    state.join_set.abort_all();

    let mut to_release: Vec<TrackedRequest> = Vec::new();
    let mut to_dead_letter: Vec<TrackedRequest> = Vec::new();

    while let Some(joined) = state.join_set.join_next_with_id().await {
        match joined {
            Ok((task_id, _result)) => {
                let mut tracked = state
                    .task_context
                    .remove(&task_id)
                    .expect("joined request tracked before polling");
                tracked.finish_admission();
                to_release.push(tracked);
            }
            Err(join_err) => {
                let is_panic = join_err.is_panic();
                if let Some(mut tracked) = state.task_context.remove(&join_err.id()) {
                    tracked.finish_admission();
                    if is_panic {
                        error!(
                            target: target::CRAWL,
                            event = event::CRAWL_TASK_PANIC,
                            spider = spider_name,
                            error = %join_err,
                            "crawl.task_panic"
                        );
                    }
                    if is_panic && !tracked.output_started() {
                        to_dead_letter.push(tracked);
                    } else {
                        to_release.push(tracked);
                    }
                } else if is_panic {
                    error!(
                        target: target::CRAWL,
                        event = event::CRAWL_TASK_PANIC,
                        spider = spider_name,
                        error = %join_err,
                        "crawl.task_panic"
                    );
                }
            }
        }
    }

    // Defensive drain for any context entry not observed by join_set.
    for (_, mut tracked) in state.task_context.drain() {
        tracked.finish_admission();
        to_release.push(tracked);
    }

    // Account for any pre-dispatch or current joined request.
    if let Some(mut tracked) = state.current_request.take() {
        tracked.finish_admission();
        match tracked.lease_state {
            LeaseState::ConfirmedUnsettled => to_release.push(tracked),
            LeaseState::ConfirmedSettled | LeaseState::Expired => {}
            LeaseState::UnknownOutcome => {
                tracing::warn!(
                    target: target::CRAWL,
                    event = "crawl.teardown_lease_unknown",
                    spider = spider_name,
                    url = %tracked.queued().request.url(),
                    "skipping lease release after failed settlement with unknown outcome"
                );
            }
        }
    }

    // 2. Settle eligible leases after all tasks have stopped. Cleanup failures
    //    are logged so one failed settlement never skips remaining cleanup or
    //    masks the primary crawl error.
    for mut tracked in to_dead_letter {
        if let Err(err) = tracked
            .dead_letter(scheduler, crate::frontier::DeadLetterReason::Failed)
            .await
        {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.teardown_dead_letter_failed",
                spider = spider_name,
                url = %tracked.queued().request.url(),
                error = %err,
                error_kind = err.kind().as_str(),
                "failed to dead-letter panicked task during teardown"
            );
        }
    }

    for mut tracked in to_release {
        if let Err(err) = tracked.release_if_unsettled(scheduler).await {
            tracing::warn!(
                target: target::CRAWL,
                event = "crawl.teardown_release_failed",
                spider = spider_name,
                url = %tracked.queued().request.url(),
                error = %err,
                error_kind = err.kind().as_str(),
                "failed to release lease during teardown"
            );
        }
    }
}

async fn run_crawl_loop(
    ctx: CrawlLoopContext<'_>,
    stats: &mut CrawlStats,
) -> Result<(), KumoError> {
    let mut state = CrawlLoopState::new();
    let result = run_crawl_loop_body(&ctx, stats, &mut state).await;
    if result.is_err() {
        teardown_crawl_loop_on_error(ctx.scheduler, &mut state, ctx.spider.name()).await;
    }
    result
}

async fn run_crawl_loop_body(
    ctx: &CrawlLoopContext<'_>,
    stats: &mut CrawlStats,
    state: &mut CrawlLoopState,
) -> Result<(), KumoError> {
    let &CrawlLoopContext {
        start,
        budgets,
        live_stats_enabled,
        live_stats,
        observer,
        stream_cancelled,
        stream_sender,
        spider,
        scheduler,
        store,
        durable_output,
        flush_request_output,
        middleware,
        pipelines,
        concurrency,
        retry_policy,
        robots_cache,
        client,
        fetcher,
    } = ctx;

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
            mark_stream_interrupted(&mut shutting_down, stats);
        }

        if !shutting_down && budgets.mark_if_reached(stats, start) {
            shutting_down = true;
        }

        let mut next_scheduler_wait: Option<std::time::Duration> = None;

        if !shutting_down {
            // Fill up to the concurrency limit.
            'dispatch: while state.join_set.len() < concurrency {
                if is_cancelled(stream_cancelled) {
                    mark_stream_interrupted(&mut shutting_down, stats);
                    break 'dispatch;
                }
                let poll = scheduler.poll_ready(fetcher.is_managed()).await?;
                if is_cancelled(stream_cancelled) {
                    if let SchedulerPoll::Ready(admitted) = poll {
                        let mut tracked = TrackedRequest::new(*admitted);
                        tracked.finish_admission();
                        tracked.release_if_unsettled(scheduler).await?;
                    }
                    mark_stream_interrupted(&mut shutting_down, stats);
                    break 'dispatch;
                }
                match poll {
                    SchedulerPoll::Ready(admitted) => {
                        debug_assert!(state.current_request.is_none());
                        let tracked = TrackedRequest::new(*admitted);
                        let queued = tracked.queued().clone();
                        state.current_request = Some(tracked);
                        // Check robots.txt before dispatching.
                        let robots_allowed = if let Some(cache) = robots_cache.as_ref() {
                            let allowed = cache.is_request_allowed(client, queued.request()).await;
                            if is_cancelled(stream_cancelled) {
                                mark_stream_interrupted(&mut shutting_down, stats);
                                release_current_request(state, scheduler).await?;
                                break 'dispatch;
                            }
                            allowed
                        } else {
                            true
                        };
                        if !robots_allowed {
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
                            if is_cancelled(stream_cancelled) {
                                mark_stream_interrupted(&mut shutting_down, stats);
                                release_current_request(state, scheduler).await?;
                                break 'dispatch;
                            }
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
                            if let Some(current) = state.current_request.as_mut() {
                                current.finish_admission();
                                current.ack(scheduler).await?;
                            }
                            state.current_request = None;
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

                        if is_cancelled(stream_cancelled) {
                            mark_stream_interrupted(&mut shutting_down, stats);
                            release_current_request(state, scheduler).await?;
                            break 'dispatch;
                        }

                        let mut tracked = state
                            .current_request
                            .take()
                            .expect("pre-dispatch request tracked before spawn");
                        if !tracked.can_settle() {
                            tracked.finish_admission();
                            continue 'dispatch;
                        }
                        tracked.durable_output_started =
                            durable_output.then(|| Arc::new(AtomicBool::new(false)));
                        let ctx = TaskContext {
                            spider: spider.clone(),
                            spider_index: None,
                            store: store.clone(),
                            durable_output_started: tracked.durable_output_started.clone(),
                            flush_request_output,
                            middleware: middleware.clone(),
                            pipelines: pipelines.clone(),
                            fetcher: fetcher.clone(),
                            managed_admission: tracked.admission.take_managed(),
                            lease_expiry: tracked.scheduled.expires_at(),
                            observer: observer.clone(),
                            stream_cancelled: stream_cancelled.clone(),
                            stream_sender: stream_sender.clone(),
                        };

                        let task_id = state
                            .join_set
                            .spawn(async move { process_request_once(&queued, ctx).await })
                            .id();
                        state.task_context.insert(task_id, tracked);
                    }
                    SchedulerPoll::Pending(wait) => {
                        next_scheduler_wait =
                            Some(next_scheduler_wait.map_or(wait, |current| current.min(wait)));
                        break;
                    }
                    // Frontier currently empty -- tasks may still add URLs.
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

        if state.join_set.is_empty() {
            if shutting_down {
                break;
            }
            let frontier_empty = scheduler.try_is_empty().await?;
            if is_cancelled(stream_cancelled) {
                mark_stream_interrupted(&mut shutting_down, stats);
                continue;
            }
            if frontier_empty {
                break;
            }
            let idle_wait = next_wake.unwrap_or(std::time::Duration::from_millis(10));
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    stats.interrupted = true;
                    stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
                    break;
                }
                _ = wait_for_stream_cancellation(stream_cancelled),
                    if stream_cancelled.is_some() => {
                    mark_stream_interrupted(&mut shutting_down, stats);
                }
                _ = scheduler.managed_wake().notified(), if fetcher.is_managed() => {}
                _ = tokio::time::sleep(idle_wait) => {}
            }
            continue;
        }

        let scheduler_sleep =
            tokio::time::sleep(next_wake.unwrap_or(std::time::Duration::from_secs(24 * 60 * 60)));
        tokio::pin!(scheduler_sleep);

        tokio::select! {
            _ = scheduler.managed_wake().notified(),
                if fetcher.is_managed() && !shutting_down && state.join_set.len() < concurrency => {
                continue;
            }
            _ = &mut scheduler_sleep, if next_wake.is_some() => {
                continue;
            }
            _ = &mut shutdown, if !shutting_down => {
                shutting_down = true;
                stats.interrupted = true;
                stats.stop_reason = Some(crate::stats::StopReason::Interrupted);
            }
            _ = wait_for_stream_cancellation(stream_cancelled),
                if stream_cancelled.is_some() && !shutting_down => {
                mark_stream_interrupted(&mut shutting_down, stats);
            }
            result = state.join_set.join_next_with_id() => {
                match result {
                    Some(Ok((task_id, Ok(output)))) => {
                        let mut release_request = output.cancelled;
                        let follow_count = output.follows.len();
                        let follows = output.follows;
                        let mut tracked = state
                            .task_context
                            .remove(&task_id)
                            .expect("joined request tracked before polling");
                        let queued = tracked.queued().clone();
                        tracked.finish_admission();
                        debug_assert!(state.current_request.is_none());
                        state.current_request = Some(tracked);
                        if !output.cancelled {
                            stats.record_completed(queued.request.stats_domain());
                            stats.pages_crawled += 1;
                        }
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
                        if output.cancelled || is_cancelled(stream_cancelled) {
                            mark_stream_interrupted(&mut shutting_down, stats);
                            release_request |= !follows.is_empty();
                        }
                        update_live_stats(live_stats_enabled, live_stats, stats, start).await;

                        if is_cancelled(stream_cancelled) {
                            mark_stream_interrupted(&mut shutting_down, stats);
                            release_request |= follow_count > 0;
                        }

                        if !shutting_down && budgets.mark_if_reached(stats, start) {
                            shutting_down = true;
                        }

                        if !shutting_down {
                            for (follow_index, (follow_request, follow_depth)) in
                                follows.into_iter().enumerate()
                            {
                                if !state.current_request.as_mut().expect("joined request tracked for follows").can_settle() {
                                    break;
                                }
                                if is_cancelled(stream_cancelled) {
                                    mark_stream_interrupted(&mut shutting_down, stats);
                                    release_request = true;
                                    break;
                                }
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
                                    if is_cancelled(stream_cancelled) {
                                        mark_stream_interrupted(&mut shutting_down, stats);
                                        release_request |= follow_index + 1 < follow_count;
                                        break;
                                    }
                                    #[cfg(feature = "otel")]
                                    crate::otel::record_request_skipped(
                                        spider.name(),
                                        None,
                                        follow_request.stats_domain(),
                                        reason,
                                    );
                                } else {
                                    if is_cancelled(stream_cancelled) {
                                        mark_stream_interrupted(&mut shutting_down, stats);
                                        release_request = true;
                                        break;
                                    }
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
                                    if is_cancelled(stream_cancelled)
                                        && follow_index + 1 < follow_count
                                    {
                                        mark_stream_interrupted(&mut shutting_down, stats);
                                        release_request = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(current) = state.current_request.as_mut() {
                            if release_request {
                                current.release_if_unsettled(scheduler).await?;
                            } else {
                                current.ack(scheduler).await?;
                            }
                        }
                        state.current_request = None;
                    }
                    Some(Ok((task_id, Err(RequestTaskFailure::Skipped(reason))))) => {
                        let mut tracked = state.task_context.remove(&task_id)
                            .expect("joined request tracked before polling");
                        tracked.finish_admission();
                        if reason == crate::events::RequestSkipReason::RobotsTxt {
                            stats.record_robots_blocked(tracked.queued().request.stats_domain());
                        }
                        state.current_request = Some(tracked);
                        update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                        state.current_request.as_mut().expect("joined request tracked").ack(scheduler).await?;
                        state.current_request = None;
                    }
                    Some(Ok((task_id, Err(RequestTaskFailure::Deferred(recovery))))) => {
                        let mut tracked = state.task_context.remove(&task_id)
                            .expect("joined request tracked before polling");
                        tracked.finish_admission();
                        state.current_request = Some(tracked);
                        if is_cancelled(stream_cancelled) {
                            mark_stream_interrupted(&mut shutting_down, stats);
                            release_current_request(state, scheduler).await?;
                        } else {
                            state.current_request.as_mut().expect("joined request tracked").defer(scheduler, recovery).await?;
                            state.current_request = None;
                        }
                    }
                    Some(Ok((task_id, Err(RequestTaskFailure::Error { error: e, retry_hint })))) => {
                        let mut tracked = state.task_context.remove(&task_id)
                            .expect("joined request tracked before polling");
                        let queued = tracked.queued().clone();
                        tracked.finish_admission();
                        let output_started = tracked.output_started();
                        let can_settle = tracked.can_settle();
                        debug_assert!(state.current_request.is_none());
                        state.current_request = Some(tracked);
                        let url = queued.request.url();
                        let domain = queued.request.stats_domain();
                        // Store or completion-barrier errors must leave this original
                        // lease recoverable, even if an earlier item was accepted.
                        if output_started || e.kind() == crate::error::KumoErrorKind::Hook {
                            return Err(e);
                        }
                        if is_cancelled(stream_cancelled) {
                            mark_stream_interrupted(&mut shutting_down, stats);
                        }
                        if !shutting_down && budgets.mark_if_reached(stats, start) {
                            shutting_down = true;
                        }
                        let decision = retry_policy.decide(
                            &e,
                            queued.retry_count,
                            shutting_down || stats.stop_reason.is_some() || !can_settle,
                            || spider.on_error(url, &e),
                        );
                        let retry = match decision {
                            RetryDecision::Automatic => Some((
                                retry_policy.delay_for_with_hint(
                                    queued.retry_count,
                                    retry_delay_for_attempt(middleware, url, &e, retry_hint),
                                ),
                                retry_policy.max_attempts,
                            )),
                            RetryDecision::Spider { max_attempts } => {
                                Some((std::time::Duration::ZERO, max_attempts))
                            }
                            _ => None,
                        };
                        if let Some((delay, max_attempts)) = retry {
                            if is_cancelled(stream_cancelled) {
                                mark_stream_interrupted(&mut shutting_down, stats);
                                release_current_request(state, scheduler).await?;
                                continue;
                            }
                            let current = state.current_request.as_mut()
                                .expect("joined request tracked for retry");
                            if !current.can_settle() {
                                state.current_request = None;
                                continue;
                            }
                            // On a failed health check, a forced enqueue may have
                            // partially committed. Do not replay the original lease.
                            current.lease_state = LeaseState::UnknownOutcome;
                            scheduler.push_request_force(
                                FrontierRequest::new(
                                    queued.request.clone(),
                                    queued.depth,
                                    queued.retry_count + 1,
                                ).scheduled_after(delay),
                            ).await;
                            scheduler.check_health().await?;
                            current.lease_state = LeaseState::ConfirmedUnsettled;
                            current.ack(scheduler).await?;
                            state.current_request = None;
                            stats.record_retry(domain);
                            #[cfg(feature = "otel")]
                            crate::otel::record_retry_scheduled(spider.name(), None, domain);
                            update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                            observer.notify_with(|| crate::events::CrawlEvent::RequestRetried {
                                spider: spider.name().to_string(),
                                spider_index: None,
                                url: url.to_string(),
                                domain: domain.to_string(),
                                depth: queued.depth,
                                attempt: queued.retry_count + 1,
                                max_attempts,
                                delay,
                                error_kind: e.kind(),
                            }).await?;
                            tracing::info!(
                                target: target::REQUEST,
                                event = event::REQUEST_RETRY,
                                spider = spider.name(),
                                url = %url,
                                domain = %domain,
                                depth = queued.depth,
                                attempt = queued.retry_count + 1,
                                max_attempts,
                                retry_in_ms = delay.as_millis(),
                                error = %e,
                                error_kind = e.kind().as_str(),
                                "request.retry"
                            );
                            continue;
                        }
                        if matches!(decision, RetryDecision::Suppressed) {
                            release_current_request(state, scheduler).await?;
                            continue;
                        }

                        let retry_exhausted = matches!(
                            decision, RetryDecision::Terminal { retry_exhausted: true }
                        );
                        for mw in middleware.iter() {
                            mw.on_error(url, &e).await;
                        }
                        if retry_exhausted {
                            stats.record_retry_exhausted(domain);
                            #[cfg(feature = "otel")]
                            crate::otel::record_retry_exhausted(spider.name(), None, domain);
                        }
                        stats.record_error_kind(domain, e.kind());
                        #[cfg(feature = "otel")]
                        crate::otel::record_request_failed(
                            spider.name(), None, domain, e.kind().as_str(),
                        );
                        let notification = observer.notify_with(|| crate::events::CrawlEvent::RequestFailed {
                            spider: spider.name().to_string(),
                            spider_index: None,
                            url: url.to_string(),
                            domain: domain.to_string(),
                            depth: queued.depth,
                            attempt: queued.retry_count,
                            error_kind: e.kind(),
                            retry_exhausted,
                        }).await;
                        if matches!(decision, RetryDecision::Abort) {
                            error!(
                                target: target::CRAWL,
                                event = event::CRAWL_ABORT,
                                spider = spider.name(),
                                url = %url,
                                error = %e,
                                "crawl.abort"
                            );
                            return Err(e);
                        }
                        notification?;
                        update_live_stats(live_stats_enabled, live_stats, stats, start).await;
                        if !shutting_down && budgets.mark_if_reached(stats, start) {
                            shutting_down = true;
                        }
                        tracing::warn!(
                            target: target::REQUEST,
                            event = if retry_exhausted {
                                event::REQUEST_RETRY_EXHAUSTED
                            } else {
                                event::REQUEST_SKIP
                            },
                            spider = spider.name(),
                            url = %url,
                            domain = %domain,
                            depth = queued.depth,
                            attempt = queued.retry_count,
                            error = %e,
                            error_kind = e.kind().as_str(),
                            "request terminated"
                        );
                        if let Some(current) = state.current_request.as_mut() {
                            if retry_exhausted {
                                current.dead_letter(
                                    scheduler,
                                    crate::frontier::DeadLetterReason::RetryExhausted,
                                ).await?;
                            } else {
                                current.ack(scheduler).await?;
                            }
                        }
                        state.current_request = None;
                    }
                    Some(Err(join_err)) => {
                        if let Some(mut tracked) = state.task_context.remove(&join_err.id()) {
                            let queued = tracked.queued().clone();
                            tracked.finish_admission();
                            debug_assert!(state.current_request.is_none());
                            let recover = tracked.output_started() || (durable_output && join_err.is_cancelled());
                            state.current_request = Some(tracked);
                            if recover {
                                return Err(KumoError::store(
                                    "durable crawl request task stopped before settlement",
                                    join_err,
                                ));
                            }
                            if let Some(current) = state.current_request.as_mut() {
                                current
                                    .dead_letter(
                                        scheduler,
                                        crate::frontier::DeadLetterReason::Failed,
                                    )
                                    .await?;
                            }
                            state.current_request = None;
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

                if shutting_down && state.join_set.is_empty() {
                    break;
                }
            }
        }
    }

    Ok(())
}
